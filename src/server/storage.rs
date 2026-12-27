use super::{App, Http, bad, conflict, internal, missing};
use crate::{
    api::{ContainerDiskEnv, ContainerEnv, CreateDockerRaw, CreateOverlay, NodeOverlaySource},
    cephfs::{CephFs, CreateShare},
    disk,
};
use axum::{
    Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    },
    path::{Path as FsPath, PathBuf},
};

mod qcow2;
mod upload;
pub(crate) mod archive;

#[derive(Serialize)]
struct RawImage {
    name: String,
    #[serde(flatten)]
    version: Option<crate::api::ImageVersion>,
    path: String,
    kind: &'static str,
    format: &'static str,
    supported_architectures: Vec<crate::api::Architecture>,
    size_bytes: u64,
    allocated_bytes: u64,
    #[serde(skip_serializing_if = "String::is_empty")]
    overlay_base: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    snapshot_base: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateImage {
    name: String,
    size_gib: u16,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResizeImage {
    size_gib: u16,
}

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/v1/node/storage/raw", get(list).post(create))
        .route("/v1/node/archives/{operation}", post(archive::execute))
        .route("/v1/node/storage/raw-root", get(raw_root))
        .route("/v1/node/storage/vm-root", post(remove_vm_root))
        .route("/v1/node/storage/vm-root/check", post(check_vm_root))
        .route("/v1/node/storage/container-env", post(container_env))
        .route("/v1/node/storage/autostart", post(autostart))
        .route("/v1/node/storage/docker-config", post(docker_config))
        .route(
            "/v1/node/storage/raw/{name}",
            get(show).put(resize).delete(remove),
        )
        .route(
            "/v1/node/storage/raw/{name}/qcow2",
            get(qcow2::export).post(qcow2::import),
        )
        .route("/v1/node/storage/raw/{name}/volumes", get(volume_files))
        .route("/v1/node/storage/raw/{name}/files", get(volume_files))
        .route("/v1/node/storage/raw/{name}/upload/{kind}", axum::routing::put(upload::store))
        .route("/v1/node/storage/boot/{hash}", get(upload::download).put(upload::edit_initrd))
        .route(
            "/v1/node/storage/raw/{name}/file",
            get(volume_files).put(volume_files).delete(volume_files),
        )
        .route("/v1/node/storage/raw/{name}/overlay", post(create_overlay))
        .route("/v1/node/storage/raw/{name}/docker", post(create_docker))
        .route(
            "/v1/node/storage/raw/{name}/operation",
            get(operation_status),
        )
        .route(
            "/v1/node/storage/cephfs",
            get(share_list).post(share_create),
        )
        .route(
            "/v1/node/storage/cephfs/{name}",
            get(share_show).put(share_quota).delete(share_remove),
        )
}

async fn volume_files(
    State(app): State<App>,
    Path(name): Path<String>,
    request: axum::extract::Request,
) -> Http<axum::response::Response> {
    app.auth(request.headers())?;
    let action =
        crate::volume_files::Operation::parse(request.method(), request.uri(), request.headers())
            .map_err(bad)?;
    let directory = root(&app)?;
    let writable = action.writable();
    let (disk, guard) = tokio::task::spawn_blocking(move || -> Http<_> {
        let guard = operation_lock(&directory, &name)?;
        let path = image_path(&directory, &name)?;
        describe(&path, name)?;
        let disk = disk::files::open_raw(&directory, &path, writable)
            .map_err(|e| conflict(&format!("{e:#}")))?;
        Ok((disk, guard))
    })
    .await
    .map_err(internal)??;
    Ok(action.serve(disk, guard, request.into_body()).await)
}

async fn raw_root(State(app): State<App>, headers: HeaderMap) -> Http<Json<serde_json::Value>> {
    app.auth(&headers)?;
    let path = fs::canonicalize(root(&app)?).map_err(internal)?;
    Ok(Json(serde_json::json!({"path":path})))
}

async fn container_env(
    State(app): State<App>,
    headers: HeaderMap,
    Json(body): Json<ContainerDiskEnv>,
) -> Http<Json<Option<ContainerEnv>>> {
    app.auth(&headers)?;
    if body.disk.is_empty() || crate::rbd::is_uri(&body.disk) {
        return Ok(Json(None));
    }
    let volumes = root(&app)?;
    tokio::task::spawn_blocking(move || {
        crate::boot::offline::container_environment(FsPath::new(&body.disk), &volumes)
            .map(Json)
            .map_err(|error| conflict(&format!("{error:#}")))
    })
    .await
    .map_err(internal)?
}

async fn autostart(
    State(app): State<App>,
    headers: HeaderMap,
    Json(body): Json<ContainerDiskEnv>,
) -> Http<Json<Option<crate::api::Autostart>>> {
    app.auth(&headers)?;
    if body.disk.is_empty() || crate::rbd::is_uri(&body.disk) {
        return Ok(Json(None));
    }
    let volumes = root(&app)?;
    tokio::task::spawn_blocking(move || {
        crate::boot::offline::container_autostart(FsPath::new(&body.disk), &volumes)
            .map(Json)
            .map_err(|error| conflict(&format!("{error:#}")))
    })
    .await
    .map_err(internal)?
}

async fn docker_config(
    State(app): State<App>,
    headers: HeaderMap,
    Json(body): Json<crate::api::DockerImageReference>,
) -> Http<Json<crate::api::DockerImageSettings>> {
    app.auth(&headers)?;
    if !CreateDockerRaw::valid_image(&body.image) {
        return Err(bad("invalid Docker image reference"));
    }
    tokio::time::timeout(
        std::time::Duration::from_secs(60),
        disk::container::inspect_image(&body),
    )
    .await
    .map_err(|_| conflict("Docker image metadata request timed out"))?
    .map(Json)
    .map_err(|error| conflict(&format!("read Docker image metadata: {error:#}")))
}

#[derive(Serialize)]
struct Share {
    name: String,
    export: String,
    supported_architectures: [crate::api::Architecture; 1],
    #[serde(skip_serializing_if = "Option::is_none")]
    quota_bytes: Option<u64>,
}

fn share(name: String) -> Share {
    Share {
        export: format!("remu-share/{name}"),
        name,
        supported_architectures: [crate::api::Architecture::X86_64],
        quota_bytes: None,
    }
}

async fn share_list(State(app): State<App>, headers: HeaderMap) -> Http<Json<Vec<Share>>> {
    app.auth(&headers)?;
    let names = tokio::task::spawn_blocking(crate::cephfs::CephFs::list_shares)
        .await
        .map_err(internal)?
        .map_err(internal)?;
    Ok(Json(names.into_iter().map(share).collect()))
}

async fn share_show(
    State(app): State<App>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Http<Json<Share>> {
    app.auth(&headers)?;
    if !crate::cephfs::CephFs::valid_share(&name) {
        return Err(bad("invalid CephFS share name"));
    }
    let names = tokio::task::spawn_blocking(crate::cephfs::CephFs::list_shares)
        .await
        .map_err(internal)?
        .map_err(internal)?;
    if !names.contains(&name) {
        return Err(missing("CephFS share not found"));
    }
    let quota_name = name.clone();
    let quota = tokio::task::spawn_blocking(move || CephFs::share_quota(&quota_name))
        .await
        .map_err(internal)?
        .map_err(internal)?;
    let mut item = share(name);
    item.quota_bytes = quota;
    Ok(Json(item))
}

async fn share_create(
    State(app): State<App>,
    headers: HeaderMap,
    Json(body): Json<CreateShare>,
) -> Http<(StatusCode, Json<Share>)> {
    app.auth(&headers)?;
    let permissions = body.permissions().map_err(bad)?;
    let quota = body.quota_bytes;
    let name = body.name;
    tokio::task::spawn_blocking({
        let name = name.clone();
        move || CephFs::create_share_with_quota(&name, permissions, quota)
    })
    .await
    .map_err(internal)?
    .map_err(|error| conflict(&format!("{error:#}")))?;
    let mut item = share(name);
    item.quota_bytes = quota;
    Ok((StatusCode::CREATED, Json(item)))
}

async fn share_remove(
    State(app): State<App>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Http<StatusCode> {
    app.auth(&headers)?;
    if !crate::cephfs::CephFs::valid_share(&name) {
        return Err(bad("invalid CephFS share name"));
    }
    tokio::task::spawn_blocking(move || crate::cephfs::CephFs::delete_share(&name))
        .await
        .map_err(internal)?
        .map_err(|error| conflict(&error.to_string()))?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct ShareQuota {
    quota_bytes: u64,
}

async fn share_quota(
    State(app): State<App>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Json(body): Json<ShareQuota>,
) -> Http<Json<Share>> {
    app.auth(&headers)?;
    let quota = body.quota_bytes;
    let name_copy = name.clone();
    tokio::task::spawn_blocking(move || CephFs::set_share_quota(&name_copy, quota))
        .await
        .map_err(internal)?
        .map_err(|error| conflict(&error.to_string()))?;
    Ok(Json(share(name)))
}

fn valid_name(name: &str) -> bool {
    (1..=48).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub(super) fn root(app: &App) -> Http<PathBuf> {
    let root = app.0.store.root.join("volumes");
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&root)
        .map_err(internal)?;
    Ok(root)
}

fn image_path(root: &FsPath, name: &str) -> Http<PathBuf> {
    if !valid_name(name) {
        return Err(bad("invalid RAW image name"));
    }
    Ok(root.join(format!("{name}.raw")))
}

fn describe(path: &FsPath, name: String) -> Http<RawImage> {
    let meta = fs::symlink_metadata(path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            missing("RAW image not found")
        } else {
            internal(error)
        }
    })?;
    if meta.is_dir() {
        let overlay = disk::overlay::info(path).map_err(|error| conflict(&format!("{error:#}")))?;
        return Ok(RawImage {
            name,
            version: disk::container::image_version(path).map_err(internal)?,
            kind: "disk",
            format: "RAW overlay",
            path: path.to_string_lossy().into_owned(),
            supported_architectures: vec![crate::api::Architecture::X86_64],
            size_bytes: overlay.size,
            allocated_bytes: overlay.allocated,
            overlay_base: overlay.base,
            snapshot_base: overlay.snapshot_base,
        });
    }
    if !meta.is_file()
        || meta.file_type().is_symlink()
        || !(512..=disk::MAX_DISK).contains(&meta.len())
        || meta.len() % 512 != 0
    {
        return Err(conflict("invalid managed RAW image"));
    }
    let mut supported_architectures = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map(|file| crate::boot::offline::efi_architectures(file, meta.len()))
        .unwrap_or_default();
    if supported_architectures.is_empty() {
        supported_architectures.push(crate::api::Architecture::native());
    }
    Ok(RawImage {
        name,
        version: disk::container::image_version(path).map_err(internal)?,
        kind: "disk",
        format: "RAW",
        path: path.to_string_lossy().into_owned(),
        supported_architectures,
        size_bytes: meta.len(),
        allocated_bytes: meta.blocks().saturating_mul(512),
        overlay_base: String::new(),
        snapshot_base: false,
    })
}

// Use a separate lock from the disk's data lock because creations may not
// yet have published a final file. It also covers cancellation of a handler
// while its blocking worker is still completing the operation.
fn operation_lock(directory: &FsPath, name: &str) -> Http<File> {
    if !valid_name(name) {
        return Err(bad("invalid RAW image name"));
    }
    let locks = directory.join(".operations");
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&locks)
        .map_err(internal)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(locks.join(name))
        .map_err(internal)?;
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(conflict("RAW operation in progress"));
    }
    Ok(file)
}

async fn operation_status(
    State(app): State<App>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Http<Json<RawImage>> {
    app.auth(&headers)?;
    let directory = root(&app)?;
    let _operation = operation_lock(&directory, &name)?;
    Ok(Json(describe(&image_path(&directory, &name)?, name)?))
}

fn locked(path: &FsPath) -> Http<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|_| missing("RAW image not found"))?;
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(conflict("RAW image is in use"));
    }
    Ok(file)
}

async fn list(State(app): State<App>, headers: HeaderMap) -> Http<Json<Vec<RawImage>>> {
    app.auth(&headers)?;
    let root = root(&app)?;
    let mut out = Vec::new();
    for entry in fs::read_dir(root).map_err(internal)? {
        let entry = entry.map_err(internal)?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(name) = name.strip_suffix(".raw").filter(|name| valid_name(name)) {
            if let Ok(image) = describe(&entry.path(), name.to_owned()) {
                out.push(image);
            }
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(Json(out))
}

async fn show(
    State(app): State<App>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Http<Json<RawImage>> {
    app.auth(&headers)?;
    Ok(Json(describe(&image_path(&root(&app)?, &name)?, name)?))
}

async fn create(
    State(app): State<App>,
    headers: HeaderMap,
    Json(body): Json<CreateImage>,
) -> Http<(StatusCode, Json<RawImage>)> {
    app.auth(&headers)?;
    let directory = root(&app)?;
    let _operation = operation_lock(&directory, &body.name)?;
    let path = image_path(&directory, &body.name)?;
    disk::create(&path, body.size_gib)
        .map_err(|error| conflict(&format!("create RAW image: {error:#}")))?;
    Ok((StatusCode::CREATED, Json(describe(&path, body.name)?)))
}

async fn create_overlay(
    State(app): State<App>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Json(body): Json<CreateOverlay<NodeOverlaySource>>,
) -> Http<(StatusCode, Json<RawImage>)> {
    app.auth(&headers)?;
    let directory = root(&app)?;
    let operation = operation_lock(&directory, &name)?;
    let path = image_path(&directory, &name)?;
    tokio::task::spawn_blocking(move || {
        let _operation = operation;
        let result = match body.source {
            NodeOverlaySource::Raw { name } => {
                disk::overlay::create_from_raw(&directory, &path, &name, body.size_bytes)
            }
            NodeOverlaySource::Snapshot { id, sha256 } => {
                let artifact = super::artifacts::stored_artifact(&app, &sha256)?;
                disk::overlay::create_from_snapshot(
                    &directory,
                    &path,
                    &artifact,
                    &id,
                    body.size_bytes,
                    None,
                )
            }
        };
        result.map_err(|error| conflict(&format!("create RAW overlay: {error:#}")))?;
        Ok((StatusCode::CREATED, Json(describe(&path, name)?)))
    })
    .await
    .map_err(internal)?
}

async fn create_docker(
    State(app): State<App>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Json(body): Json<CreateDockerRaw>,
) -> Http<(StatusCode, Json<RawImage>)> {
    app.auth(&headers)?;
    if !body.valid() || disk::container::is_base(&name) {
        return Err(bad(
            "invalid Docker image reference, disk size, name or environment",
        ));
    }
    let directory = root(&app)?;
    let operation = operation_lock(&directory, &name)?;
    let path = image_path(&directory, &name)?;
    tokio::task::spawn_blocking(move || {
        let _operation = operation;
        disk::container::import(&directory, &path, body)
            .map_err(|error| conflict(&format!("create Docker RAW image: {error:#}")))?;
        Ok((StatusCode::CREATED, Json(describe(&path, name)?)))
    })
    .await
    .map_err(internal)?
}

async fn resize(
    State(app): State<App>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Json(body): Json<ResizeImage>,
) -> Http<Json<RawImage>> {
    app.auth(&headers)?;
    if !(1..=128).contains(&body.size_gib) {
        return Err(bad("size_gib must be 1–128"));
    }
    let directory = root(&app)?;
    let operation = operation_lock(&directory, &name)?;
    let path = image_path(&directory, &name)?;
    let next = u64::from(body.size_gib) << 30;
    if disk::overlay::is_overlay(&directory, &path) {
        return tokio::task::spawn_blocking(move || {
            let _operation = operation;
            disk::overlay::resize(&directory, &path, next)
                .map_err(|error| conflict(&format!("{error:#}")))?;
            Ok(Json(describe(&path, name)?))
        })
        .await
        .map_err(internal)?;
    }
    let file = locked(&path)?;
    disk::overlay::ensure_unreferenced(&directory, &file)
        .map_err(|error| conflict(&format!("{error:#}")))?;
    let old = describe(&path, name.clone())?;
    if next < old.size_bytes {
        return Err(conflict("shrinking RAW images is unsupported"));
    }
    file.set_len(next)
        .and_then(|_| file.sync_all())
        .map_err(internal)?;
    Ok(Json(describe(&path, name)?))
}

async fn remove(
    State(app): State<App>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Http<StatusCode> {
    app.auth(&headers)?;
    let directory = root(&app)?;
    let _operation = operation_lock(&directory, &name)?;
    let path = image_path(&directory, &name)?;
    remove_image(&directory, &path, name)
}

#[derive(Deserialize)]
struct VmRoot {
    path: PathBuf,
}

async fn remove_vm_root(
    State(app): State<App>,
    headers: HeaderMap,
    Json(body): Json<VmRoot>,
) -> Http<StatusCode> {
    app.auth(&headers)?;
    vm_root_action(&app, body, true)
}

async fn check_vm_root(
    State(app): State<App>,
    headers: HeaderMap,
    Json(body): Json<VmRoot>,
) -> Http<StatusCode> {
    app.auth(&headers)?;
    vm_root_action(&app, body, false)
}

fn vm_root_action(app: &App, body: VmRoot, delete: bool) -> Http<StatusCode> {
    let directory = root(app)?;
    let name = body
        .path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_suffix(".raw"))
        .filter(|name| valid_name(name))
        .ok_or_else(|| conflict("only managed RAW root volumes can be deleted"))?;
    let path = image_path(&directory, name)?;
    let _operation = operation_lock(&directory, name)?;
    if path != body.path {
        return Err(conflict("only managed RAW root volumes can be deleted"));
    }
    match fs::symlink_metadata(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(StatusCode::NO_CONTENT),
        Err(error) => Err(internal(error)),
        Ok(_) if delete => remove_image(&directory, &path, name.to_owned()),
        Ok(_) => {
            if disk::overlay::is_overlay(&directory, &path) {
                disk::overlay::check_removable(&directory, &path)
                    .map_err(|error| conflict(&format!("{error:#}")))?;
            } else {
                let file = locked(&path)?;
                disk::overlay::ensure_unreferenced(&directory, &file)
                    .map_err(|error| conflict(&format!("{error:#}")))?;
                describe(&path, name.to_owned())?;
            }
            Ok(StatusCode::NO_CONTENT)
        }
    }
}

fn remove_image(directory: &FsPath, path: &FsPath, name: String) -> Http<StatusCode> {
    if disk::overlay::is_overlay(directory, path) {
        disk::overlay::remove(directory, path).map_err(|error| conflict(&format!("{error:#}")))?;
        return Ok(StatusCode::NO_CONTENT);
    }
    let file = locked(path)?;
    disk::overlay::ensure_unreferenced(directory, &file)
        .map_err(|error| conflict(&format!("{error:#}")))?;
    describe(path, name)?;
    fs::remove_file(path).map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn names_cannot_escape_managed_directory() {
        for name in ["", "../x", "a/b", ".", "a.raw", "a b"] {
            assert!(!valid_name(name));
        }
        assert!(valid_name("vm_01"));
    }

    #[test]
    fn managed_raw_is_sparse_and_locked_while_in_use() {
        let root = tempfile::tempdir().unwrap();
        let path = image_path(root.path(), "vm_01").ok().unwrap();
        disk::create(&path, 1).unwrap();
        let image = describe(&path, "vm_01".into()).ok().unwrap();
        assert_eq!(image.size_bytes, 1 << 30);
        assert_eq!(
            image.supported_architectures,
            vec![crate::api::Architecture::native()]
        );
        assert!(image.allocated_bytes < image.size_bytes);
        let file = locked(&path).ok().unwrap();
        assert!(locked(&path).is_err());
        file.set_len(2 << 30).unwrap();
        assert_eq!(
            describe(&path, "vm_01".into()).ok().unwrap().size_bytes,
            2 << 30
        );
        drop(file);
        fs::remove_file(path).unwrap();
    }
}
