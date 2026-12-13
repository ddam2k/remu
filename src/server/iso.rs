use super::{App, Http, bad, conflict, internal, missing};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    routing::get,
};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom},
    os::{
        fd::AsRawFd,
        unix::ffi::OsStrExt,
        unix::fs::{DirBuilderExt, FileExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path as FsPath, PathBuf},
    process::{Command, Stdio},
};

pub(crate) const CHUNK: usize = 1 << 20;
const MAX_ISO: u64 = 16 << 30;

#[derive(Serialize)]
struct Iso {
    name: String,
    path: String,
    size_bytes: u64,
}
#[derive(Serialize)]
struct Progress {
    offset: u64,
}
#[derive(Serialize)]
struct IsoBoot {
    cdrom: String,
    kernel: String,
    initrd: String,
    append: &'static str,
    order: &'static str,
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
            "/v1/node/storage/iso/{name}/boot",
            axum::routing::post(boot),
        )
        .route(
            "/v1/node/storage/iso/{name}/chunks/{offset}",
            axum::routing::put(upload),
        )
        .route(
            "/v1/node/storage/iso/{name}/complete",
            axum::routing::post(complete),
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
    })
}
fn lock(file: &File) -> Http<()> {
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(conflict("ISO is in use"));
    }
    Ok(())
}
pub(super) fn managed_path(app: &App, name: &str) -> Http<PathBuf> {
    let (path, _) = paths(&root(app)?, name)?;
    describe(&path, name.into())?;
    Ok(path)
}
async fn list(State(app): State<App>, headers: HeaderMap) -> Http<Json<Vec<Iso>>> {
    app.auth(&headers)?;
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
}
async fn show(
    State(app): State<App>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Http<Json<Iso>> {
    app.auth(&headers)?;
    let (path, _) = paths(&root(&app)?, &name)?;
    Ok(Json(describe(&path, name)?))
}
async fn upload(
    State(app): State<App>,
    headers: HeaderMap,
    Path((name, offset)): Path<(String, u64)>,
    body: Bytes,
) -> Http<Json<Progress>> {
    app.auth(&headers)?;
    if body.is_empty() || body.len() > CHUNK || offset % CHUNK as u64 != 0 {
        return Err(bad("invalid ISO chunk"));
    }
    let (target, stage) = paths(&root(&app)?, &name)?;
    let next = offset
        .checked_add(body.len() as u64)
        .filter(|n| *n <= MAX_ISO)
        .ok_or_else(|| bad("ISO exceeds 16 GiB"))?;
    tokio::task::spawn_blocking(move || -> Http<()> {
        if target.exists() {
            return Err(conflict("ISO name already exists"));
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(stage)
            .map_err(internal)?;
        lock(&file)?;
        let size = file.metadata().map_err(internal)?.len();
        if size == offset {
            file.write_all_at(&body, offset).map_err(internal)?;
            file.sync_data().map_err(internal)?;
        } else if size >= next {
            let mut old = vec![0; body.len()];
            file.read_exact_at(&mut old, offset).map_err(internal)?;
            if old != body {
                return Err(conflict("retry chunk differs from staged ISO"));
            }
        } else {
            return Err(conflict("ISO chunks must be uploaded in order"));
        }
        Ok(())
    })
    .await
    .map_err(internal)??;
    Ok(Json(Progress { offset: next }))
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
    let root = root(&app)?;
    let (target, stage) = paths(&root, &name)?;
    let directory = root.clone();
    tokio::task::spawn_blocking(move || -> Http<()> {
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
        if file.metadata().map_err(internal)?.len() != body.size_bytes {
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
        fs::rename(stage, target).map_err(internal)?;
        File::open(directory)
            .and_then(|dir| dir.sync_all())
            .map_err(internal)?;
        Ok(())
    })
    .await
    .map_err(internal)??;
    let (path, _) = paths(&root, &name)?;
    Ok((StatusCode::CREATED, Json(describe(&path, name)?)))
}

fn valid_boot_file(path: &FsPath, limit: u64, kernel: bool) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.is_file() || meta.file_type().is_symlink() || meta.len() == 0 || meta.len() > limit {
        return false;
    }
    if !kernel {
        return true;
    }
    let mut header = [0u8; 0x268];
    File::open(path)
        .and_then(|mut file| file.read_exact(&mut header))
        .is_ok()
        && header[0x1fe..0x200] == [0x55, 0xaa]
        && &header[0x202..0x206] == b"HdrS"
        && header[0x236] & 1 != 0
}

fn extract_boot_file(iso: &FsPath, record: &str, destination: &FsPath, limit: u64) -> Http<()> {
    let directory = destination
        .parent()
        .ok_or_else(|| internal("boot directory missing"))?;
    let mut stage = tempfile::NamedTempFile::new_in(directory).map_err(internal)?;
    let mut child = Command::new("isoinfo")
        .arg("-i")
        .arg(iso)
        .arg("-x")
        .arg(record)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| internal(format!("start isoinfo: {error}")))?;
    let copied = io::copy(
        &mut child.stdout.take().unwrap().take(limit + 1),
        stage.as_file_mut(),
    );
    if copied.as_ref().map_or(true, |size| *size > limit) {
        let _ = child.kill();
    }
    let status = child.wait().map_err(internal)?;
    let size = copied.map_err(internal)?;
    if !status.success() || size == 0 || size > limit {
        return Err(conflict(
            "ISO does not contain a supported Ubuntu casper kernel and initrd",
        ));
    }
    stage.as_file().sync_all().map_err(internal)?;
    stage
        .persist(destination)
        .map_err(|error| internal(error.error))?;
    Ok(())
}

async fn boot(
    State(app): State<App>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Http<Json<IsoBoot>> {
    app.auth(&headers)?;
    let root = root(&app)?;
    let (iso, _) = paths(&root, &name)?;
    describe(&iso, name.clone())?;
    let directory = root.join(".boot").join(&name);
    let result = tokio::task::spawn_blocking(move || -> Http<IsoBoot> {
        let iso_file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&iso)
            .map_err(|_| missing("ISO not found"))?;
        if unsafe { libc::flock(iso_file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } != 0 {
            return Err(conflict("ISO is being changed"));
        }
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&directory)
            .map_err(internal)?;
        let meta = fs::symlink_metadata(&directory).map_err(internal)?;
        if !meta.is_dir() || meta.file_type().is_symlink() {
            return Err(conflict("invalid ISO boot directory"));
        }
        let lock_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(directory.join(".lock"))
            .map_err(internal)?;
        lock(&lock_file)?;
        let kernel = directory.join("vmlinuz");
        let initrd = directory.join("initrd");
        if !valid_boot_file(&kernel, 128 << 20, true) || !valid_boot_file(&initrd, 512 << 20, false)
        {
            extract_boot_file(&iso, "/CASPER/VMLINUZ.;1", &kernel, 128 << 20)?;
            extract_boot_file(&iso, "/CASPER/INITRD.;1", &initrd, 512 << 20)?;
            if !valid_boot_file(&kernel, 128 << 20, true)
                || !valid_boot_file(&initrd, 512 << 20, false)
            {
                return Err(conflict("ISO boot files are invalid"));
            }
        }
        Ok(IsoBoot {
            cdrom: iso.to_string_lossy().into_owned(),
            kernel: kernel.to_string_lossy().into_owned(),
            initrd: initrd.to_string_lossy().into_owned(),
            append: "---",
            order: "disk",
        })
    })
    .await
    .map_err(internal)??;
    Ok(Json(result))
}

async fn remove(
    State(app): State<App>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Http<StatusCode> {
    app.auth(&headers)?;
    let root = root(&app)?;
    let (target, stage) = paths(&root, &name)?;
    let boot_directory = root.join(".boot").join(&name);
    tokio::task::spawn_blocking(move || -> Http<()> {
        let path = if target.exists() { target } else { stage };
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
            .map_err(|_| missing("ISO not found"))?;
        lock(&file)?;
        if boot_directory.exists() {
            let meta = fs::symlink_metadata(&boot_directory).map_err(internal)?;
            if !meta.is_dir() || meta.file_type().is_symlink() {
                return Err(conflict("invalid ISO boot directory"));
            }
            fs::remove_dir_all(boot_directory).map_err(internal)?;
        }
        fs::remove_file(path).map_err(internal)?;
        Ok(())
    })
    .await
    .map_err(internal)??;
    Ok(StatusCode::NO_CONTENT)
}
