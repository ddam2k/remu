use super::{App, Http, bad, conflict, internal, missing};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, State},
    http::{HeaderMap, StatusCode},
    routing::get,
};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom},
    os::{
        fd::AsRawFd,
        unix::ffi::OsStrExt,
        unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path as FsPath, PathBuf},
};

pub(crate) const CHUNK_ALIGNMENT: u64 = 1 << 20;
pub(crate) const MAX_CHUNK: usize = 8 << 20;
const MAX_ISO: u64 = 16 << 30;

#[derive(Serialize)]
struct Iso {
    name: String,
    path: String,
    size_bytes: u64,
    supported_architectures: [crate::api::Architecture; 1],
}
#[derive(Serialize)]
struct Progress {
    offset: u64,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Finish {
    size_bytes: u64,
}

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/v1/node/storage/iso", get(list))
        .route("/v1/node/storage/iso/{name}", get(show).delete(remove))
        .route(
            "/v1/node/storage/iso/{name}/chunks/{offset}",
            axum::routing::put(upload).layer(DefaultBodyLimit::max(MAX_CHUNK)),
        )
        .route(
            "/v1/node/storage/iso/{name}/complete",
            axum::routing::post(complete),
        )
        .route(
            "/v1/node/storage/iso/{name}/upload",
            axum::routing::delete(cancel_upload),
        )
}

pub(crate) fn valid_name(name: &str) -> bool {
    (1..=48).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}
fn root(app: &App) -> Http<PathBuf> {
    if let Some(path) = &app.0.iso_root {
        if !ceph_mounted(path).unwrap_or(false) {
            return Err(super::ApiError(
                StatusCode::SERVICE_UNAVAILABLE,
                "shared ISO CephFS mount is unavailable".into(),
            ));
        }
        return Ok(path.clone());
    }
    let root = app.0.store.root.join("iso");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&root)
        .map_err(internal)?;
    Ok(root)
}
pub(super) fn ceph_mounted(path: &FsPath) -> std::io::Result<bool> {
    let name = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    let mut stat = std::mem::MaybeUninit::<libc::statfs>::uninit();
    if unsafe { libc::statfs(name.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(unsafe { stat.assume_init() }.f_type as u64 == 0x00c36400)
}
fn paths(root: &FsPath, name: &str) -> Http<(PathBuf, PathBuf)> {
    if !valid_name(name) {
        return Err(bad("invalid ISO name"));
    }
    Ok((
        root.join(format!("{name}.iso")),
        root.join(format!(".{name}.upload")),
    ))
}
fn describe(path: &FsPath, name: String) -> Http<Iso> {
    let meta = fs::symlink_metadata(path).map_err(|_| missing("ISO not found"))?;
    if !meta.is_file()
        || meta.file_type().is_symlink()
        || !(2048..=MAX_ISO).contains(&meta.len())
        || meta.len() % 2048 != 0
    {
        return Err(conflict("invalid managed ISO"));
    }
    Ok(Iso {
        name,
        path: path.to_string_lossy().into_owned(),
        size_bytes: meta.len(),
        supported_architectures: [crate::api::Architecture::X86_64],
    })
}
fn lock(file: &File) -> Http<()> {
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(conflict("ISO is in use"));
    }
    Ok(())
}
// A disconnected kernel CephFS mount may block indefinitely. Keep storage
// inventory off the async runtime and allow only one outstanding read probe.
async fn read_operation<T: Send + 'static>(
    operation: impl FnOnce() -> Http<T> + Send + 'static,
) -> Http<T> {
    static SLOT: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
    let unavailable = || {
        super::ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "ISO storage is unavailable or busy".into(),
        )
    };
    let permit = SLOT.try_acquire().map_err(|_| unavailable())?;
    let read = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        operation()
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), read)
        .await
        .map_err(|_| unavailable())?
        .map_err(internal)?
}

pub(super) async fn managed_path(app: &App, name: &str) -> Http<PathBuf> {
    let app = app.clone();
    let name = name.to_owned();
    read_operation(move || {
        let (path, _) = paths(&root(&app)?, &name)?;
        describe(&path, name)?;
        Ok(path)
    })
    .await
}
async fn list(State(app): State<App>, headers: HeaderMap) -> Http<Json<Vec<Iso>>> {
    app.auth(&headers)?;
    read_operation(move || {
        let mut out = Vec::new();
        for entry in fs::read_dir(root(&app)?).map_err(internal)? {
            let entry = entry.map_err(internal)?;
            let filename = entry.file_name().to_string_lossy().into_owned();
            if let Some(name) = filename
                .strip_suffix(".iso")
                .filter(|name| valid_name(name))
                && let Ok(image) = describe(&entry.path(), name.into())
            {
                out.push(image);
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(Json(out))
    })
    .await
}
async fn show(
    State(app): State<App>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Http<Json<Iso>> {
    app.auth(&headers)?;
    read_operation(move || {
        let (path, _) = paths(&root(&app)?, &name)?;
        Ok(Json(describe(&path, name)?))
    })
    .await
}
async fn upload(
    State(app): State<App>,
    headers: HeaderMap,
    Path((name, offset)): Path<(String, u64)>,
    body: Bytes,
) -> Http<Json<Progress>> {
    app.auth(&headers)?;
    if body.is_empty() || body.len() > MAX_CHUNK || offset % CHUNK_ALIGNMENT != 0 {
        return Err(bad("invalid ISO chunk"));
    }
    let next = offset
        .checked_add(body.len() as u64)
        .filter(|n| *n <= MAX_ISO)
        .ok_or_else(|| bad("ISO exceeds 16 GiB"))?;
    tokio::task::spawn_blocking(move || -> Http<()> {
        let (target, stage) = paths(&root(&app)?, &name)?;
        if target.exists() {
            return Err(conflict("ISO name already exists"));
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(offset == 0)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(stage)
            .map_err(|error| {
                if error.kind() == std::io::ErrorKind::NotFound && offset != 0 {
                    conflict("ISO chunks must be uploaded in order")
                } else {
                    internal(error)
                }
            })?;
        lock(&file)?;
        write_chunk(&file, offset, &body)
    })
    .await
    .map_err(internal)??;
    Ok(Json(Progress { offset: next }))
}

fn write_chunk(file: &File, offset: u64, body: &[u8]) -> Http<()> {
    let metadata = file.metadata().map_err(internal)?;
    if metadata.nlink() == 0 {
        return Err(conflict("ISO upload was cancelled"));
    }
    let size = metadata.len();
    if offset > size {
        return Err(conflict("ISO chunks must be uploaded in order"));
    }
    let overlap = (size - offset).min(body.len() as u64) as usize;
    if overlap != 0 {
        let mut old = vec![0; overlap];
        file.read_exact_at(&mut old, offset).map_err(internal)?;
        if old != body[..overlap] {
            return Err(conflict("retry chunk differs from staged ISO"));
        }
    }
    if overlap < body.len() {
        file.write_all_at(&body[overlap..], offset + overlap as u64)
            .map_err(internal)?;
    }
    file.sync_data().map_err(internal)
}
async fn complete(
    State(app): State<App>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Json(body): Json<Finish>,
) -> Http<(StatusCode, Json<Iso>)> {
    app.auth(&headers)?;
    if !(34816..=MAX_ISO).contains(&body.size_bytes) || body.size_bytes % 2048 != 0 {
        return Err(bad("invalid ISO size"));
    }
    tokio::task::spawn_blocking(move || -> Http<(StatusCode, Json<Iso>)> {
        let directory = root(&app)?;
        let (target, stage) = paths(&directory, &name)?;
        if target.exists() {
            return Err(conflict("ISO name already exists"));
        }
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&stage)
            .map_err(|_| missing("ISO upload not found"))?;
        lock(&file)?;
        let metadata = file.metadata().map_err(internal)?;
        if metadata.nlink() == 0 {
            return Err(conflict("ISO upload was cancelled"));
        }
        if metadata.len() != body.size_bytes {
            return Err(conflict("ISO upload size mismatch"));
        }
        file.seek(SeekFrom::Start(32769)).map_err(internal)?;
        let mut magic = [0u8; 5];
        file.read_exact(&mut magic).map_err(internal)?;
        if &magic != b"CD001" {
            return Err(conflict("file is not an ISO 9660 image"));
        }
        file.set_permissions(fs::Permissions::from_mode(0o400))
            .map_err(internal)?;
        file.sync_all().map_err(internal)?;
        fs::rename(stage, &target).map_err(internal)?;
        File::open(directory)
            .and_then(|dir| dir.sync_all())
            .map_err(internal)?;
        Ok((StatusCode::CREATED, Json(describe(&target, name)?)))
    })
    .await
    .map_err(internal)?
}
async fn cancel_upload(
    State(app): State<App>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Http<StatusCode> {
    app.auth(&headers)?;
    tokio::task::spawn_blocking(move || {
        let (_, stage) = paths(&root(&app)?, &name)?;
        cancel_stage(&stage)
    })
    .await
    .map_err(internal)??;
    Ok(StatusCode::NO_CONTENT)
}

fn cancel_stage(stage: &FsPath) -> Http<()> {
    use std::io::ErrorKind::NotFound;

    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(stage)
    {
        Ok(file) => file,
        Err(error) if error.kind() == NotFound => return Ok(()),
        Err(error) => return Err(internal(error)),
    };
    lock(&file)?;
    let opened = file.metadata().map_err(internal)?;
    let current = match fs::symlink_metadata(stage) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == NotFound => return Ok(()),
        Err(error) => return Err(internal(error)),
    };
    if (opened.dev(), opened.ino()) != (current.dev(), current.ino()) {
        return Err(conflict("ISO upload changed"));
    }
    fs::remove_file(stage).map_err(internal)
}

async fn remove(
    State(app): State<App>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Http<StatusCode> {
    app.auth(&headers)?;
    tokio::task::spawn_blocking(move || -> Http<()> {
        let (target, stage) = paths(&root(&app)?, &name)?;
        let path = if target.exists() { target } else { stage };
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
            .map_err(|_| missing("ISO not found"))?;
        lock(&file)?;
        fs::remove_file(path).map_err(internal)?;
        Ok(())
    })
    .await
    .map_err(internal)??;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn stalled_iso_read_does_not_block_runtime_or_start_duplicate_probe() {
        let (started, ready) = tokio::sync::oneshot::channel();
        let (finish, wait) = std::sync::mpsc::channel();
        let first = tokio::spawn(read_operation(move || {
            started.send(()).unwrap();
            wait.recv().unwrap();
            Ok(())
        }));
        ready.await.unwrap();
        assert_eq!(
            read_operation(|| Ok(())).await.err().unwrap().0,
            StatusCode::SERVICE_UNAVAILABLE
        );
        finish.send(()).unwrap();
        assert!(first.await.unwrap().is_ok());
    }

    #[test]
    fn cancel_removes_only_the_staged_image_and_rejects_stale_writes() {
        let root = tempfile::tempdir().unwrap();
        let (published, stage) = paths(root.path(), "installer").ok().unwrap();
        fs::write(&published, b"registered image").unwrap();
        fs::write(&stage, b"staged data").unwrap();
        let writer = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&stage)
            .unwrap();
        lock(&writer).ok().unwrap();
        assert_eq!(cancel_stage(&stage).err().unwrap().0, StatusCode::CONFLICT);
        assert!(stage.exists());
        drop(writer);

        let stale = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&stage)
            .unwrap();
        assert!(cancel_stage(&stage).is_ok());
        assert!(cancel_stage(&stage).is_ok());
        assert!(!stage.exists());
        assert_eq!(fs::read(published).unwrap(), b"registered image");
        assert_eq!(
            write_chunk(&stale, 0, b"staged data").err().unwrap().0,
            StatusCode::CONFLICT
        );
    }

    #[test]
    fn large_chunk_resumes_an_upload_written_with_smaller_chunks() {
        let temp = tempfile::NamedTempFile::new().unwrap();
        let file = temp.as_file();
        let legacy = vec![42; CHUNK_ALIGNMENT as usize];
        assert!(write_chunk(file, 0, &legacy).is_ok());
        let mut batch = legacy;
        batch.resize(MAX_CHUNK, 23);
        assert!(write_chunk(file, MAX_CHUNK as u64, &batch).is_err());

        batch[0] ^= 1;
        assert!(write_chunk(file, 0, &batch).is_err());
        assert_eq!(file.metadata().unwrap().len(), CHUNK_ALIGNMENT);
        batch[0] ^= 1;

        assert!(write_chunk(file, 0, &batch).is_ok());
        assert!(write_chunk(file, 0, &batch).is_ok());
        let mut saved = Vec::new();
        let mut reader = file;
        reader.read_to_end(&mut saved).unwrap();
        assert_eq!(saved, batch);
    }
}
