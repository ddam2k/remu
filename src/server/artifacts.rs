use super::{App, Http, bad, conflict, internal, missing};
use crate::{
    api::Boot,
    disk::{self, MAX_DISK},
};
use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path as UrlPath, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom},
    os::{
        fd::AsRawFd,
        unix::fs::{FileExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
};

pub(crate) const CHUNK: usize = 1 << 20;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Artifact {
    pub sha256: String,
    pub size: u64,
    pub path: String,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct ContainerRuntime {
    pub kernel: Artifact,
    pub initrd: Artifact,
    pub args: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct SnapshotTemplate {
    pub boot: Boot,
    pub disk: Artifact,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SnapshotPart {
    pub id: String,
    pub files: BTreeMap<String, Artifact>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SnapshotChain {
    pub parts: Vec<SnapshotPart>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub(crate) struct SnapshotDemand {
    pub cpus: u8,
    pub memory_mib: u32,
    pub disk_bytes: u64,
    #[serde(default)]
    pub cuda_memory_clone_available: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SnapshotSource {
    snapshot_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Import {
    path: String,
    #[serde(default)]
    expected_size: Option<u64>,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct DiskCopy {
    pub vm: String,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_id: Option<String>,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct WritableDisk {
    pub path: PathBuf,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Size {
    pub size: u64,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Skip {
    pub offset: u64,
    pub size: u64,
}

#[derive(Serialize)]
struct Progress {
    offset: u64,
}

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/v1/node/artifacts/import", post(import))
        .route("/v1/node/artifacts/{hash}/arm64-runtime", post(arm64_runtime))
        .route("/v1/node/artifacts/disk-copy", post(copy_disk))
        .route(
            "/v1/node/artifacts/snapshot-template",
            post(snapshot_template),
        )
        .route(
            "/v1/node/artifacts/snapshot-template/{id}/info",
            get(snapshot_info),
        )
        .route(
            "/v1/node/artifacts/snapshot-state",
            post(export_snapshot_state),
        )
        .route(
            "/v1/node/artifacts/snapshot-state/import",
            post(import_snapshot_state),
        )
        .route("/v1/node/artifacts/{hash}/status", get(status))
        .route("/v1/node/artifacts/{hash}/verify", post(verify))
        .route("/v1/node/artifacts/{hash}/ranges", get(ranges))
        .route("/v1/node/artifacts/{hash}/skip", post(skip))
        .route(
            "/v1/node/artifacts/{hash}/chunks/{offset}",
            get(chunk).post(upload),
        )
        .route("/v1/node/artifacts/{hash}/finalize", post(finalize))
}

fn valid_hash(hash: &str) -> bool {
    hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub(crate) fn disk_artifact(path: &str) -> Option<&str> {
    let path = Path::new(path);
    let hash = path.file_name()?.to_str()?;
    (path.is_absolute() && path.parent()?.file_name()? == "artifacts" && valid_hash(hash))
        .then_some(hash)
}

pub(super) fn root(app: &App) -> Result<PathBuf> {
    let root = app.0.store.root.join("artifacts");
    fs::create_dir_all(&root)?;
    Ok(root)
}

fn artifact(root: &Path, hash: &str) -> Result<PathBuf> {
    ensure!(valid_hash(hash), "invalid artifact digest");
    Ok(root.join(hash))
}

pub(super) fn stored_artifact(app: &App, hash: &str) -> Http<PathBuf> {
    artifact(&root(app).map_err(internal)?, hash).map_err(bad)
}

fn describe(path: &Path, hash: &str) -> Result<Artifact> {
    let metadata = fs::metadata(path)?;
    ensure!(
        metadata.is_file() && metadata.len() <= MAX_DISK,
        "invalid artifact file"
    );
    Ok(Artifact {
        sha256: hash.to_owned(),
        size: metadata.len(),
        path: path.to_string_lossy().into_owned(),
    })
}

fn sparse_ranges(file: &File) -> Result<Vec<[u64; 2]>> {
    let size = file.metadata()?.len();
    let mut offset = 0;
    let mut ranges: Vec<[u64; 2]> = Vec::new();
    while offset < size {
        let data = unsafe { libc::lseek(file.as_raw_fd(), offset as i64, libc::SEEK_DATA) };
        if data < 0 {
            let error = std::io::Error::last_os_error();
            match error.raw_os_error() {
                Some(libc::ENXIO) => break,
                Some(libc::EINVAL) => return Ok(vec![[0, size]]),
                _ => return Err(error.into()),
            }
        }
        let hole = unsafe { libc::lseek(file.as_raw_fd(), data, libc::SEEK_HOLE) };
        if hole <= data {
            return Err(std::io::Error::last_os_error().into());
        }
        let start = (data as u64 / CHUNK as u64) * CHUNK as u64;
        let end = ((hole as u64).div_ceil(CHUNK as u64) * CHUNK as u64).min(size);
        if let Some(last) = ranges.last_mut()
            && last[1] >= start
        {
            last[1] = last[1].max(end);
        } else {
            ranges.push([start, end]);
        }
        offset = hole as u64;
    }
    Ok(ranges)
}

fn hex_digest(digest: impl AsRef<[u8]>) -> String {
    let mut result = String::with_capacity(64);
    for byte in digest.as_ref() {
        use std::fmt::Write;
        write!(result, "{byte:02x}").unwrap();
    }
    result
}

fn lock(file: &File, mode: i32) -> Result<()> {
    if unsafe { libc::flock(file.as_raw_fd(), mode | libc::LOCK_NB) } != 0 {
        return Err(std::io::Error::last_os_error()).context("lock artifact source or stage");
    }
    Ok(())
}

async fn copy_disk(
    State(app): State<App>,
    headers: HeaderMap,
    Json(request): Json<DiskCopy>,
) -> Http<Json<WritableDisk>> {
    app.auth(&headers)?;
    if !crate::cluster::valid_vm_id(&request.vm) {
        return Err(bad("invalid VM ID for disk copy"));
    }
    if request
        .snapshot_id
        .as_deref()
        .is_some_and(|id| !crate::api::valid_snapshot_id(id))
    {
        return Err(bad("invalid snapshot ID"));
    }
    let hash = disk_artifact(&request.source).ok_or_else(|| bad("invalid disk artifact"))?;
    let source = root(&app).map_err(internal)?.join(hash);
    if source != Path::new(&request.source) {
        return Err(bad("disk artifact is outside node storage"));
    }
    let volumes = super::storage::root(&app)?;
    let target = volumes.join(format!("{}-{}.raw", request.vm, &hash[..12]));
    tokio::task::spawn_blocking(move || {
        if let Some(snapshot_id) = &request.snapshot_id {
            let overlay = volumes.join(format!("{}.raw", request.vm));
            match disk::overlay::create_from_snapshot(
                &volumes,
                &overlay,
                &source,
                snapshot_id,
                None,
                Some(&request.vm),
            ) {
                Ok(()) => return Ok(WritableDisk { path: overlay }),
                Err(error)
                    if error
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|error| error.raw_os_error() == Some(libc::EXDEV)) => {}
                Err(error) => return Err(error),
            }
        }
        materialize_disk(&source, &target)?;
        Ok::<_, anyhow::Error>(WritableDisk { path: target })
    })
    .await
    .map_err(internal)?
    .map(Json)
    .map_err(|error| conflict(&format!("prepare boot disk: {error:#}")))
}

fn materialize_disk(source: &Path, target: &Path) -> Result<()> {
    let source = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(source)?;
    lock(&source, libc::LOCK_SH)?;
    let info = source.metadata()?;
    let size = info.len();
    ensure!(
        info.is_file()
            && info.permissions().readonly()
            && (512..=MAX_DISK).contains(&size)
            && size % 512 == 0,
        "invalid immutable RAW image"
    );
    let parent = target.parent().context("RAW image has no parent")?;
    if !target.try_exists()? {
        let temp = tempfile::Builder::new()
            .prefix(".copying-disk-")
            .tempfile_in(parent)?;
        disk::sparse_copy(&source, temp.as_file())?;
        temp.as_file().sync_all()?;
        if let Err(error) = temp.persist_noclobber(target)
            && error.error.kind() != std::io::ErrorKind::AlreadyExists
        {
            return Err(error.error.into());
        }
    }
    let metadata = target.symlink_metadata()?;
    ensure!(
        metadata.is_file() && !metadata.permissions().readonly() && metadata.len() == size,
        "existing VM disk copy is invalid"
    );
    File::open(parent)?.sync_all()?;
    Ok(())
}

fn import_file(root: &Path, source: &str, expected_size: Option<u64>) -> Result<Artifact> {
    let source = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(source)?;
    import_open_file(root, source, expected_size)
}

fn import_boot_image(
    root: &Path,
    volumes: &Path,
    source: &str,
    expected_size: Option<u64>,
) -> Result<Artifact> {
    let path = Path::new(source);
    if !disk::overlay::is_overlay(volumes, path) {
        return import_file(root, source, expected_size);
    }
    // Hold the entire chain read-only during hashing. The target only needs the
    // resolved disk, even when the source is a multi-layer container overlay.
    let image = disk::overlay::open_read_only(volumes, path)?;
    import_contents(root, image.len, expected_size, |offset, buffer| {
        image.read(offset, buffer)?;
        Ok(buffer.len())
    })
}

pub(super) fn import_open_file(root: &Path, source: File, expected_size: Option<u64>) -> Result<Artifact> {
    let original = source.metadata()?;
    ensure!(original.is_file(), "invalid artifact source");
    lock(&source, libc::LOCK_SH)?;
    import_contents(root, original.len(), expected_size, |offset, buffer| {
        let len = source.read_at(buffer, offset)?;
        if offset + len as u64 == original.len() {
            ensure!(
                source.metadata()?.len() == original.len(),
                "artifact source changed during import"
            );
        }
        Ok(len)
    })
}

fn import_contents(
    root: &Path,
    size: u64,
    expected_size: Option<u64>,
    mut read_at: impl FnMut(u64, &mut [u8]) -> Result<usize>,
) -> Result<Artifact> {
    ensure!(size <= MAX_DISK, "invalid artifact source");
    ensure!(
        expected_size.is_none_or(|expected| expected == size),
        "artifact size differs from reservation"
    );
    let temp = tempfile::NamedTempFile::new_in(root)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; CHUNK];
    let mut offset = 0u64;
    while offset < size {
        let count = (size - offset).min(CHUNK as u64) as usize;
        let len = read_at(offset, &mut buffer[..count])?;
        ensure!(len != 0, "artifact source changed during import");
        let bytes = &buffer[..len];
        hasher.update(bytes);
        if bytes.iter().any(|byte| *byte != 0) {
            temp.as_file().write_all_at(bytes, offset)?;
        }
        offset += len as u64;
    }
    temp.as_file().set_len(offset)?;
    temp.as_file()
        .set_permissions(fs::Permissions::from_mode(0o400))?;
    temp.as_file().sync_all()?;
    let hash = hex_digest(hasher.finalize());
    let path = artifact(root, &hash)?;
    if path.exists() {
        return describe(&path, &hash);
    }
    if let Err(error) = temp.persist_noclobber(&path)
        && error.error.kind() != std::io::ErrorKind::AlreadyExists
    {
        return Err(error.error).context("publish artifact");
    }
    File::open(root)?.sync_all()?;
    describe(&path, &hash)
}

fn state_files(kind: crate::api::SnapshotKind) -> [&'static str; 4] {
    match kind {
        crate::api::SnapshotKind::Full => ["manifest.json", "catalog.json", "ram.raw", "disk.raw"],
        crate::api::SnapshotKind::Incremental => {
            ["manifest.json", "catalog.json", "ram.delta", "disk.delta"]
        }
    }
}

async fn export_snapshot_state(
    State(app): State<App>,
    headers: HeaderMap,
    Json(source): Json<SnapshotSource>,
) -> Http<Json<SnapshotChain>> {
    app.auth(&headers)?;
    tokio::task::spawn_blocking(move || -> Result<SnapshotChain> {
        let store = &app.0.store;
        let _guard = store.management.lock().unwrap();
        let directory = root(&app)?;
        let mut id = source.snapshot_id;
        let mut visited = HashSet::new();
        let mut parts = Vec::new();
        while !id.is_empty() {
            ensure!(
                visited.insert(id.clone()) && visited.len() <= 1024,
                "invalid snapshot chain"
            );
            let saved = store.saved(&id)?;
            let manifest = store.manifest(&id)?;
            ensure!(
                saved.state == crate::api::SnapshotState::Complete
                    && !saved.vm_id.is_empty()
                    && manifest.boot.architecture == crate::api::Architecture::Aarch64
                    && saved.parent == manifest.parent,
                "invalid or unsupported ARM64 snapshot"
            );
            let mut files = BTreeMap::new();
            for name in state_files(saved.kind) {
                let path = store.root.join(&id).join(name);
                let artifact =
                    import_file(&directory, path.to_str().context("snapshot path")?, None)?;
                files.insert(name.to_owned(), artifact);
            }
            parts.push(SnapshotPart { id, files });
            id = saved.parent;
        }
        parts.reverse();
        ensure!(!parts.is_empty(), "empty snapshot chain");
        Ok(SnapshotChain { parts })
    })
    .await
    .map_err(internal)?
    .map(Json)
    .map_err(|error| conflict(&format!("export snapshot state: {error:#}")))
}

async fn import_snapshot_state(
    State(app): State<App>,
    headers: HeaderMap,
    Json(chain): Json<SnapshotChain>,
) -> Http<Json<crate::api::Snapshot>> {
    app.auth(&headers)?;
    tokio::task::spawn_blocking(move || -> Result<crate::api::Snapshot> {
        use crate::api::{Architecture, SnapshotKind, SnapshotState, valid_snapshot_id};
        ensure!(
            Architecture::native() == Architecture::Aarch64,
            "ARM64 snapshot requires an ARM64 node"
        );
        ensure!(
            !chain.parts.is_empty() && chain.parts.len() <= 1024,
            "invalid snapshot chain length"
        );
        let store = &app.0.store;
        let _guard = store.management.lock().unwrap();
        let directory = root(&app)?;
        let stage = tempfile::tempdir_in(&store.root)?;
        let staged = super::snapshots::Store::new(stage.path().to_owned());
        let mut parent = String::new();
        let mut owner = None;
        let mut visited = HashSet::new();
        for part in &chain.parts {
            ensure!(
                valid_snapshot_id(&part.id) && visited.insert(part.id.clone()),
                "invalid snapshot ID"
            );
            let path = stage.path().join(&part.id);
            fs::create_dir(&path)?;
            ensure!(
                part.files.len() == 4
                    && part.files.contains_key("manifest.json")
                    && part.files.contains_key("catalog.json"),
                "invalid snapshot file count"
            );
            for (name, descriptor) in &part.files {
                ensure!(
                    [
                        "manifest.json",
                        "catalog.json",
                        "ram.raw",
                        "disk.raw",
                        "ram.delta",
                        "disk.delta"
                    ]
                    .contains(&name.as_str()),
                    "invalid snapshot filename"
                );
                let source = artifact(&directory, &descriptor.sha256)?;
                let file = OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(source)?;
                ensure!(
                    file.metadata()?.is_file()
                        && file.metadata()?.len() == descriptor.size
                        && descriptor.size <= MAX_DISK,
                    "snapshot artifact size mismatch"
                );
                let target = File::create(path.join(name))?;
                disk::sparse_copy(&file, &target)?;
                target.sync_all()?;
            }
            let saved = staged.saved(&part.id)?;
            let manifest = staged.manifest(&part.id)?;
            ensure!(
                saved.state == SnapshotState::Complete
                    && !saved.vm_id.is_empty()
                    && saved.parent == parent
                    && saved.kind
                        == (if parent.is_empty() {
                            SnapshotKind::Full
                        } else {
                            SnapshotKind::Incremental
                        })
                    && manifest.parent == parent
                    && manifest.boot.architecture == Architecture::Aarch64
                    && state_files(saved.kind)
                        .iter()
                        .all(|name| part.files.contains_key(*name)),
                "invalid snapshot chain metadata"
            );
            if let Some(owner) = &owner {
                ensure!(*owner == saved.vm_id, "snapshot owner mismatch");
            } else {
                owner = Some(saved.vm_id);
            }
            parent = part.id.clone();
            File::open(path)?.sync_all()?;
        }
        staged.images(&parent, &staged.manifest(&parent)?)?;
        for part in &chain.parts {
            let target = store.root.join(&part.id);
            if target.exists() {
                ensure!(
                    target.symlink_metadata()?.file_type().is_dir(),
                    "invalid existing snapshot directory"
                );
                for (name, descriptor) in &part.files {
                    let path = target.join(name);
                    let actual = import_file(
                        &directory,
                        path.to_str().context("snapshot path")?,
                        Some(descriptor.size),
                    )?;
                    ensure!(
                        actual.sha256 == descriptor.sha256,
                        "existing snapshot differs from transferred state"
                    );
                }
            }
        }
        for part in &chain.parts {
            let target = store.root.join(&part.id);
            if !target.exists() {
                fs::rename(stage.path().join(&part.id), &target)?;
                File::open(&store.root)?.sync_all()?;
            }
        }
        store.saved(&parent)
    })
    .await
    .map_err(internal)?
    .map(Json)
    .map_err(|error| conflict(&format!("import snapshot state: {error:#}")))
}

async fn snapshot_template(
    State(app): State<App>,
    headers: HeaderMap,
    Json(source): Json<SnapshotSource>,
) -> Http<Json<SnapshotTemplate>> {
    app.auth(&headers)?;
    let directory = root(&app).map_err(internal)?;
    let result = tokio::task::spawn_blocking(move || -> Result<SnapshotTemplate> {
        let manifest = app.0.store.manifest(&source.snapshot_id)?;
        let disk = snapshot_disk(&directory, &source.snapshot_id, || {
            app.0
                .store
                .images(&source.snapshot_id, &manifest)?
                .disk
                .try_clone()
                .map_err(Into::into)
        })?;
        let mut boot = manifest.boot;
        boot.disk = disk.path.clone();
        boot.overlay_base.clear();
        boot.overlay_size_bytes = None;
        boot.create_disk_gib = 0;
        boot.fast_boot = false;
        Ok(SnapshotTemplate { boot, disk })
    })
    .await
    .map_err(internal)?
    .map_err(|error| conflict(&format!("{error:#}")))?;
    Ok(Json(result))
}

async fn snapshot_info(
    State(app): State<App>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
) -> Http<Json<SnapshotDemand>> {
    app.auth(&headers)?;
    let demand = tokio::task::spawn_blocking(move || -> Result<SnapshotDemand> {
        let manifest = app.0.store.manifest(&id)?;
        let disk_bytes = app.0.store.template_disk_size(&id, &manifest)?;
        Ok(SnapshotDemand {
            cpus: manifest.boot.cpus,
            memory_mib: manifest.boot.memory_mib,
            disk_bytes,
            cuda_memory_clone_available: app.0.store.saved(&id)?.cuda_memory_clone_available,
        })
    })
    .await
    .map_err(internal)?
    .map_err(|error| conflict(&error.to_string()))?;
    Ok(Json(demand))
}

fn snapshot_disk(root: &Path, id: &str, image: impl FnOnce() -> Result<File>) -> Result<Artifact> {
    ensure!(crate::api::valid_snapshot_id(id), "invalid snapshot ID");
    // A batch of clones can request the same multi-GiB image concurrently.
    // Serialize the first materialization and let later callers reuse it.
    let guard = OpenOptions::new().write(true).create(true).truncate(false).mode(0o600)
        .custom_flags(libc::O_NOFOLLOW).open(root.join(format!("{id}.template.lock")))?;
    loop {
        if unsafe { libc::flock(guard.as_raw_fd(), libc::LOCK_EX) } == 0 { break; }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted { return Err(error.into()); }
    }
    let reference = root.join(format!("{id}.template"));
    if let Ok(hash) = fs::read_to_string(&reference)
        && let Ok(path) = artifact(root, &hash)
        && let Ok(disk) = describe(&path, &hash)
    {
        return Ok(disk);
    }
    let disk = import_open_file(root, image()?, None)?;
    let temp = tempfile::NamedTempFile::new_in(root)?;
    temp.as_file().write_all_at(disk.sha256.as_bytes(), 0)?;
    temp.as_file().sync_all()?;
    temp.persist(reference)?;
    File::open(root)?.sync_all()?;
    Ok(disk)
}

async fn import(
    State(app): State<App>,
    headers: HeaderMap,
    Json(request): Json<Import>,
) -> Http<Json<Artifact>> {
    app.auth(&headers)?;
    if request.path.is_empty() {
        return Err(bad("artifact source path is empty"));
    }
    let directory = root(&app).map_err(internal)?;
    let volumes = app.0.store.root.join("volumes");
    let result = tokio::task::spawn_blocking(move || {
        import_boot_image(&directory, &volumes, &request.path, request.expected_size)
    })
    .await
    .map_err(internal)?
    .map_err(|error| conflict(&format!("{error:#}")))?;
    Ok(Json(result))
}

async fn arm64_runtime(
    State(app): State<App>,
    headers: HeaderMap,
    UrlPath(hash): UrlPath<String>,
) -> Http<Json<Option<ContainerRuntime>>> {
    app.auth(&headers)?;
    let directory = root(&app).map_err(internal)?;
    let path = artifact(&directory, &hash).map_err(bad)?;
    tokio::task::spawn_blocking(move || -> Result<Option<ContainerRuntime>> {
        let disk = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(path)?;
        lock(&disk, libc::LOCK_SH)?;
        let Some(runtime) = disk::container::arm64_runtime(&disk)? else {
            return Ok(None);
        };
        let store = |bytes: &[u8]| {
            import_contents(&directory, bytes.len() as u64, None, |offset, buffer| {
                let start = offset as usize;
                buffer.copy_from_slice(&bytes[start..start + buffer.len()]);
                Ok(buffer.len())
            })
        };
        Ok(Some(ContainerRuntime {
            kernel: store(&runtime.kernel)?,
            initrd: store(&runtime.initrd)?,
            args: runtime.args,
        }))
    })
    .await
    .map_err(internal)?
    .map(Json)
    .map_err(|error| conflict(&format!("read ARM64 container runtime: {error:#}")))
}

async fn status(
    State(app): State<App>,
    headers: HeaderMap,
    UrlPath(hash): UrlPath<String>,
) -> Http<Json<Artifact>> {
    app.auth(&headers)?;
    let directory = root(&app).map_err(internal)?;
    let path = artifact(&directory, &hash).map_err(bad)?;
    if !path.is_file() {
        return Err(missing("artifact not found"));
    }
    Ok(Json(describe(&path, &hash).map_err(internal)?))
}

async fn verify(
    State(app): State<App>,
    headers: HeaderMap,
    UrlPath(hash): UrlPath<String>,
) -> Http<StatusCode> {
    app.auth(&headers)?;
    let path = stored_artifact(&app, &hash)?;
    tokio::task::spawn_blocking(move || -> Result<()> {
        let mut file = OpenOptions::new().read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path)?;
        lock(&file, libc::LOCK_SH)?;
        let metadata = file.metadata()?;
        ensure!(metadata.is_file() && metadata.len() <= MAX_DISK && metadata.permissions().readonly(),
            "invalid boot artifact");
        let mut hasher = Sha256::new();
        let mut buffer = vec![0; CHUNK];
        loop {
            let len = file.read(&mut buffer)?;
            if len == 0 { break; }
            hasher.update(&buffer[..len]);
        }
        ensure!(hex_digest(hasher.finalize()) == hash, "boot artifact digest mismatch");
        Ok(())
    }).await.map_err(internal)?.map_err(|error| conflict(&error.to_string()))?;
    Ok(StatusCode::NO_CONTENT)
}

async fn ranges(
    State(app): State<App>,
    headers: HeaderMap,
    UrlPath(hash): UrlPath<String>,
) -> Http<Json<Vec<[u64; 2]>>> {
    app.auth(&headers)?;
    let directory = root(&app).map_err(internal)?;
    let path = artifact(&directory, &hash).map_err(bad)?;
    let data = tokio::task::spawn_blocking(move || -> Result<Vec<[u64; 2]>> {
        let file = File::open(path)?;
        ensure!(
            file.metadata()?.len() <= MAX_DISK,
            "artifact exceeds maximum disk size"
        );
        sparse_ranges(&file)
    })
    .await
    .map_err(internal)?
    .map_err(internal)?;
    Ok(Json(data))
}

async fn skip(
    State(app): State<App>,
    headers: HeaderMap,
    UrlPath(hash): UrlPath<String>,
    Json(request): Json<Skip>,
) -> Http<Json<Progress>> {
    app.auth(&headers)?;
    if request.offset >= request.size
        || request.offset % CHUNK as u64 != 0
        || request.size > MAX_DISK
    {
        return Err(bad("invalid sparse artifact range"));
    }
    let directory = root(&app).map_err(internal)?;
    let path = artifact(&directory, &hash).map_err(bad)?;
    let size = tokio::task::spawn_blocking(move || -> Result<u64> {
        if path.exists() {
            return Ok(request.size);
        }
        let stage = directory.join(format!("{hash}.part"));
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(stage)?;
        lock(&file, libc::LOCK_EX)?;
        let current = file.metadata()?.len();
        if current == request.offset {
            file.set_len(request.size)?;
            file.sync_data()?;
        } else {
            ensure!(
                current >= request.size,
                "sparse range does not follow staged data"
            );
        }
        Ok(request.size)
    })
    .await
    .map_err(internal)?
    .map_err(|error| conflict(&error.to_string()))?;
    Ok(Json(Progress { offset: size }))
}

async fn chunk(
    State(app): State<App>,
    headers: HeaderMap,
    UrlPath((hash, offset)): UrlPath<(String, u64)>,
) -> Http<Bytes> {
    app.auth(&headers)?;
    let directory = root(&app).map_err(internal)?;
    let path = artifact(&directory, &hash).map_err(bad)?;
    let data = tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
        let mut file = File::open(path)?;
        let size = file.metadata()?.len();
        ensure!(
            offset < size && offset % CHUNK as u64 == 0,
            "invalid chunk offset"
        );
        file.seek(SeekFrom::Start(offset))?;
        let mut data = vec![0u8; (size - offset).min(CHUNK as u64) as usize];
        file.read_exact(&mut data)?;
        Ok(data)
    })
    .await
    .map_err(internal)?
    .map_err(|error| bad(error.to_string()))?;
    Ok(Bytes::from(data))
}

async fn upload(
    State(app): State<App>,
    headers: HeaderMap,
    UrlPath((hash, offset)): UrlPath<(String, u64)>,
    body: Bytes,
) -> Http<Json<Progress>> {
    app.auth(&headers)?;
    if body.is_empty() || body.len() > CHUNK || offset % CHUNK as u64 != 0 {
        return Err(bad("invalid artifact chunk"));
    }
    let directory = root(&app).map_err(internal)?;
    let path = artifact(&directory, &hash).map_err(bad)?;
    let next = tokio::task::spawn_blocking(move || -> Result<u64> {
        let next = offset
            .checked_add(body.len() as u64)
            .context("chunk offset overflow")?;
        ensure!(next <= MAX_DISK, "artifact exceeds maximum disk size");
        if path.exists() {
            return Ok(next);
        }
        let stage = directory.join(format!("{hash}.part"));
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(stage)?;
        lock(&file, libc::LOCK_EX)?;
        let size = file.metadata()?.len();
        if size == offset {
            if body.iter().any(|byte| *byte != 0) {
                file.write_all_at(&body, offset)?;
            }
            file.set_len(next)?;
            file.sync_data()?;
        } else if size >= next {
            let mut old = vec![0u8; body.len()];
            file.read_exact_at(&mut old, offset)?;
            ensure!(old == body, "artifact retry chunk differs");
        } else {
            anyhow::bail!("artifact chunk offset does not follow staged data");
        }
        Ok(next)
    })
    .await
    .map_err(internal)?
    .map_err(|error| conflict(&error.to_string()))?;
    Ok(Json(Progress { offset: next }))
}

async fn finalize(
    State(app): State<App>,
    headers: HeaderMap,
    UrlPath(hash): UrlPath<String>,
    Json(expected): Json<Size>,
) -> Http<Json<Artifact>> {
    app.auth(&headers)?;
    let directory = root(&app).map_err(internal)?;
    let path = artifact(&directory, &hash).map_err(bad)?;
    let result = tokio::task::spawn_blocking(move || -> Result<Artifact> {
        if path.exists() {
            return describe(&path, &hash);
        }
        let stage = directory.join(format!("{hash}.part"));
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(expected.size == 0)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&stage)?;
        lock(&file, libc::LOCK_EX)?;
        ensure!(
            file.metadata()?.len() == expected.size,
            "artifact size mismatch"
        );
        file.seek(SeekFrom::Start(0))?;
        let mut hasher = Sha256::new();
        let mut buffer = vec![0u8; CHUNK];
        loop {
            let len = file.read(&mut buffer)?;
            if len == 0 {
                break;
            }
            hasher.update(&buffer[..len]);
        }
        ensure!(
            hex_digest(hasher.finalize()) == hash,
            "artifact digest mismatch"
        );
        file.set_permissions(fs::Permissions::from_mode(0o400))?;
        file.sync_all()?;
        fs::rename(&stage, &path)?;
        File::open(&directory)?.sync_all()?;
        describe(&path, &hash)
    })
    .await
    .map_err(internal)?
    .map_err(|error| conflict(&format!("{error:#}")))?;
    Ok(Json(result))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_template_reuses_its_artifact_and_rebuilds_it_if_missing() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("disk.raw");
        fs::write(&source, [0x2a; 512])?;
        let id = "snap-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let load = || Ok(File::open(&source)?);
        let first = snapshot_disk(dir.path(), id, load)?;
        let cached = snapshot_disk(dir.path(), id, || panic!("snapshot disk was rebuilt"))?;
        assert_eq!(cached.path, first.path);
        fs::remove_file(&first.path)?;
        let rebuilt = snapshot_disk(dir.path(), id, load)?;
        assert_eq!(rebuilt.path, first.path);
        assert_eq!(fs::read(&rebuilt.path)?, [0x2a; 512]);
        Ok(())
    }

    #[test]
    fn disk_copy_retries_keep_guest_writes_and_the_immutable_artifact() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("artifact");
        let vm_disk = dir.path().join("vm.raw");
        fs::write(&source, [0x5a; 512])?;
        fs::set_permissions(&source, fs::Permissions::from_mode(0o400))?;

        materialize_disk(&source, &vm_disk)?;
        assert_eq!(fs::read(&vm_disk)?, [0x5a; 512]);
        let disk = disk::Disk::open(&vm_disk, 0)?;
        disk.flush()?;
        drop(disk);
        fs::write(&vm_disk, [0xa5; 512])?;
        materialize_disk(&source, &vm_disk)?;
        assert_eq!(fs::read(&vm_disk)?, [0xa5; 512]);
        assert_eq!(fs::read(&source)?, [0x5a; 512]);
        assert!(fs::metadata(source)?.permissions().readonly());
        Ok(())
    }

    #[test]
    fn remote_boot_flattens_the_overlay_and_keeps_the_source_unchanged() -> Result<()> {
        let state = tempfile::tempdir()?;
        let volumes = state.path().join("volumes");
        let artifacts = state.path().join("artifacts");
        fs::create_dir(&volumes)?;
        fs::create_dir(&artifacts)?;
        let base = volumes.join("container-base.raw");
        let image = volumes.join("image.raw");
        let mut bytes = vec![0x41; CHUNK + 512];
        fs::write(&base, &bytes)?;
        disk::overlay::create_from_raw(&volumes, &image, "container-base", None)?;
        let mut writable = disk::overlay::open(&volumes, &image, "", None, "")?;
        writable.write(0, &[0; 512])?;
        writable.write(CHUNK as u64, &[0x42; 512])?;
        writable.flush()?;
        let source = image.to_str().unwrap();
        assert!(import_boot_image(&artifacts, &volumes, source, None).is_err());
        drop(writable);
        assert!(import_boot_image(&artifacts, &volumes, source, Some(512)).is_err());
        let artifact = import_boot_image(&artifacts, &volumes, source, None)?;
        bytes[..512].fill(0);
        bytes[CHUNK..].fill(0x42);
        assert_eq!(fs::read(&artifact.path)?, bytes);
        assert_eq!(artifact.sha256, hex_digest(Sha256::digest(&bytes)));
        let copy = state.path().join("vm.raw");
        materialize_disk(Path::new(&artifact.path), &copy)?;
        fs::write(&copy, [0x23; 512])?;
        let again = import_boot_image(&artifacts, &volumes, source, None)?;
        assert_eq!(again.path, artifact.path);
        assert_eq!(fs::read(&again.path)?, bytes);
        Ok(())
    }
}
