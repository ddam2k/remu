use super::*;
use axum::body::Body;
use serde::Serialize;
use std::{
    ffi::CString,
    fs::File,
    io,
    os::fd::{AsRawFd, FromRawFd},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
};
use tokio::io::AsyncWriteExt;
use tokio_util::io::ReaderStream;

#[derive(Deserialize)]
pub(super) struct Attach {
    attached: bool,
}
#[derive(Deserialize)]
pub(super) struct FilePath {
    #[serde(default)]
    path: String,
}
#[derive(Serialize)]
pub(super) struct TransferStatus {
    available: bool,
    requested: bool,
    mounted: bool,
    mount_path: &'static str,
}
#[derive(Serialize)]
pub(super) struct Item {
    name: String,
    directory: bool,
    regular: bool,
    size_bytes: u64,
    mode: String,
    uid: u32,
    gid: u32,
    modified_unix: i64,
}

fn transfer(
    app: &App,
    headers: &HeaderMap,
    vm: &str,
) -> Http<(
    Arc<crate::file_transfer::Transfer>,
    tokio::sync::OwnedRwLockReadGuard<bool>,
)> {
    let entry = app.guest(headers, vm)?;
    let transfer = entry
        .transfer
        .clone()
        .ok_or_else(|| conflict("file transfer device is not enabled for this VM"))?;
    let operation = transfer.begin().map_err(io_error)?;
    Ok((transfer, operation))
}

fn status_response(available: bool, state: crate::file_transfer::Status) -> Json<TransferStatus> {
    Json(TransferStatus {
        available,
        requested: state.requested,
        mounted: state.mounted,
        mount_path: crate::file_transfer::MOUNT_PATH,
    })
}
pub(super) async fn status(
    AxState(app): AxState<App>,
    headers: HeaderMap,
    UrlPath(vm): UrlPath<String>,
) -> Http<Json<TransferStatus>> {
    let entry = app.guest(&headers, &vm)?;
    Ok(status_response(
        entry.transfer.is_some(),
        entry
            .transfer
            .as_ref()
            .map(|t| t.status())
            .unwrap_or_default(),
    ))
}
pub(super) async fn attach(
    AxState(app): AxState<App>,
    headers: HeaderMap,
    UrlPath(vm): UrlPath<String>,
    Json(body): Json<Attach>,
) -> Http<Json<TransferStatus>> {
    let entry = app.guest(&headers, &vm)?;
    if entry.state.lock().unwrap().info.state != State::Running {
        return Err(conflict("VM is not running"));
    }
    let transfer = entry
        .transfer
        .as_ref()
        .ok_or_else(|| conflict("file transfer device is not enabled for this VM"))?;
    Ok(status_response(
        true,
        transfer.request(body.attached).map_err(internal)?,
    ))
}

fn components(path: &str) -> Http<Vec<&str>> {
    if path.len() > 4096 || path.starts_with('/') || path.contains('\0') {
        return Err(bad("invalid transfer path"));
    }
    if path.is_empty() {
        return Ok(vec![]);
    }
    let components: Vec<_> = path.split('/').collect();
    if components.iter().any(|p| {
        p.is_empty() || *p == "." || *p == ".." || p.len() > 255 || p.starts_with(".remu-transfer-")
    }) {
        return Err(bad("invalid transfer path"));
    }
    Ok(components)
}
fn io_error(e: io::Error) -> ApiError {
    match e.kind() {
        io::ErrorKind::NotFound => missing("file or folder not found"),
        io::ErrorKind::AlreadyExists => conflict("file or folder already exists"),
        io::ErrorKind::PermissionDenied => conflict("file permission denied"),
        _ => conflict(&format!("file transfer: {e}")),
    }
}
fn open_child(dir: &File, name: &str, flags: libc::c_int) -> Http<File> {
    let name = CString::new(name).map_err(bad)?;
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    if fd < 0 {
        return Err(io_error(io::Error::last_os_error()));
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}
fn directory(root: &Path, parts: &[&str]) -> Http<File> {
    let mut dir = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(root)
        .map_err(io_error)?;
    for part in parts {
        dir = open_child(&dir, part, libc::O_RDONLY | libc::O_DIRECTORY)?;
    }
    Ok(dir)
}
fn fd_path(dir: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()))
}

pub(super) async fn list(
    AxState(app): AxState<App>,
    headers: HeaderMap,
    UrlPath(vm): UrlPath<String>,
    Query(query): Query<FilePath>,
) -> Http<Json<Vec<Item>>> {
    let (transfer, operation) = transfer(&app, &headers, &vm)?;
    tokio::task::spawn_blocking(move || {
        let _operation = operation;
        let dir = directory(&transfer.root, &components(&query.path)?)?;
        let mut items = Vec::new();
        for entry in fs::read_dir(fd_path(&dir)).map_err(io_error)? {
            let entry = entry.map_err(io_error)?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if name.starts_with(".remu-transfer-") {
                continue;
            }
            let metadata = fs::symlink_metadata(entry.path()).map_err(io_error)?;
            items.push(Item {
                name,
                directory: metadata.is_dir(),
                regular: metadata.is_file(),
                size_bytes: metadata.len(),
                mode: format!("{:04o}", metadata.mode() & 0o7777),
                uid: metadata.uid(),
                gid: metadata.gid(),
                modified_unix: metadata.mtime(),
            });
            if items.len() > 5000 {
                return Err(conflict("directory contains more than 5000 entries"));
            }
        }
        items.sort_by(|a, b| {
            b.directory
                .cmp(&a.directory)
                .then_with(|| a.name.cmp(&b.name))
        });
        Ok(Json(items))
    })
    .await
    .map_err(internal)?
}

pub(super) async fn mkdir(
    AxState(app): AxState<App>,
    headers: HeaderMap,
    UrlPath(vm): UrlPath<String>,
    Json(query): Json<FilePath>,
) -> Http<StatusCode> {
    let (transfer, _operation) = transfer(&app, &headers, &vm)?;
    let parts = components(&query.path)?;
    let (name, parents) = parts
        .split_last()
        .ok_or_else(|| bad("folder name required"))?;
    let dir = directory(&transfer.root, parents)?;
    let name = CString::new(*name).map_err(bad)?;
    if unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), 0o755) } != 0 {
        return Err(io_error(io::Error::last_os_error()));
    }
    Ok(StatusCode::CREATED)
}

pub(super) async fn upload(
    AxState(app): AxState<App>,
    headers: HeaderMap,
    UrlPath(vm): UrlPath<String>,
    Query(query): Query<FilePath>,
    body: Body,
) -> Http<StatusCode> {
    use futures_util::StreamExt;
    let (transfer, _operation) = transfer(&app, &headers, &vm)?;
    let expected = headers
        .get("x-remu-upload-length")
        .or_else(|| headers.get(header::CONTENT_LENGTH))
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|n| *n <= crate::disk::MAX_DISK)
        .ok_or_else(|| bad("valid file content length required"))?;
    let parts = components(&query.path)?;
    let (name, parents) = parts
        .split_last()
        .ok_or_else(|| bad("file name required"))?;
    let dir = directory(&transfer.root, parents)?;
    let target = fd_path(&dir).join(name);
    let temp = tempfile::NamedTempFile::new_in(&transfer.staging).map_err(io_error)?;
    let mut out = tokio::fs::File::from_std(temp.reopen().map_err(io_error)?);
    let mut stream = body.into_data_stream();
    let mut size = 0u64;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(internal)?;
        size = size
            .checked_add(chunk.len() as u64)
            .ok_or_else(|| bad("file too large"))?;
        if size > expected {
            return Err(ApiError(
                StatusCode::PAYLOAD_TOO_LARGE,
                "upload exceeds declared size".into(),
            ));
        }
        out.write_all(&chunk).await.map_err(io_error)?;
    }
    if size != expected {
        return Err(bad("incomplete file upload"));
    }
    out.set_permissions(fs::Permissions::from_mode(0o644))
        .await
        .map_err(io_error)?;
    out.sync_all().await.map_err(io_error)?;
    drop(out);
    temp.persist_noclobber(target)
        .map_err(|e| io_error(e.error))?;
    Ok(StatusCode::CREATED)
}

pub(super) async fn download(
    AxState(app): AxState<App>,
    headers: HeaderMap,
    UrlPath(vm): UrlPath<String>,
    Query(query): Query<FilePath>,
) -> Http<Response> {
    use futures_util::StreamExt;
    let (transfer, operation) = transfer(&app, &headers, &vm)?;
    let parts = components(&query.path)?;
    let (name, parents) = parts
        .split_last()
        .ok_or_else(|| bad("file name required"))?;
    let dir = directory(&transfer.root, parents)?;
    let file = open_child(&dir, name, libc::O_RDONLY | libc::O_NONBLOCK)?;
    let meta = file.metadata().map_err(io_error)?;
    if !meta.is_file() {
        return Err(bad("only regular files can be downloaded"));
    }
    let escaped: String = name
        .as_bytes()
        .iter()
        .map(|b| format!("%{b:02X}"))
        .collect();
    let stream = ReaderStream::new(tokio::fs::File::from_std(file)).map(move |chunk| {
        let _operation = &operation;
        chunk
    });
    let mut response = Response::new(Body::from_stream(stream));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/octet-stream"),
    );
    response.headers_mut().insert(
        header::CONTENT_LENGTH,
        meta.len().to_string().parse().map_err(internal)?,
    );
    response.headers_mut().insert(
        header::CONTENT_DISPOSITION,
        format!("attachment; filename*=UTF-8''{escaped}")
            .parse()
            .map_err(internal)?,
    );
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    Ok(response)
}
