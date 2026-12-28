pub(crate) mod artifacts;
#[cfg(target_arch = "aarch64")]
mod arm64;
mod console_ws;
mod forwards;
mod ingress;
mod hotplug;
pub(crate) mod iso;
mod node;
mod overlay;
mod routers;
mod screen_delta;
mod screen_ws;
mod snapshot_admin;
mod snapshots;
pub(crate) mod storage;
mod system_log;
mod transfer;

#[cfg(target_arch = "x86_64")]
use crate::{
    api::Boot,
    disk::{self, Disk},
    kvm::{self, Vm},
    machine::{DEFAULT_MAC, Event, Machine, Seed},
};
use crate::{
    api::{
        self, ConsoleSize, Guest, NetworkStats, Request, Snapshot, SnapshotKind, SnapshotState,
        State,
    },
    boot, net,
};
#[cfg(target_arch = "x86_64")]
use anyhow::Context;
use anyhow::{Result, ensure};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path as UrlPath, Query, State as AxState},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use snapshots::Store;
use std::{
    collections::{HashMap, VecDeque},
    fs::{self, OpenOptions},
    io::{self, Write},
    net::SocketAddr,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;
use tokio::sync::{Notify, watch};
use tokio::runtime::Handle;
#[cfg(target_arch = "x86_64")]
use tokio::sync::Semaphore;

const CONSOLE_CAPACITY: usize = 256 << 10;
#[cfg(target_arch = "x86_64")]
const BOOT_SLOT_TIMEOUT: Duration = Duration::from_secs(4);
#[cfg(target_arch = "x86_64")]
const BOOT_CONSOLE_QUIET: Duration = Duration::from_millis(750);

#[derive(Clone)]
struct App(Arc<Inner>);

#[derive(Clone, Copy, PartialEq, Eq)]
enum NodeMode {
    Hosting,
    Storage,
    NetworkOnly,
}

struct Inner {
    instance: String,
    token: String,
    mode: NodeMode,
    raw_boot_targets: std::collections::BTreeMap<api::Architecture, String>,
    store: Store,
    iso_root: Option<PathBuf>,
    guests: Mutex<HashMap<String, Arc<Entry>>>,
    lans: net::Lans,
    overlays: Mutex<HashMap<(String, String), crate::cluster::NetworkApply>>,
    overlay_removals: Mutex<HashMap<(String, String), i64>>,
    forward_generations: Mutex<forwards::Generations>,
    shutdown: AtomicBool,
    #[cfg(target_arch = "x86_64")]
    boot_slots: Arc<Semaphore>,
    #[cfg(target_arch = "x86_64")]
    boot_vcpu_limit: usize,
}
struct Entry {
    state: Mutex<EntryState>,
    metrics: Mutex<crate::vsock::Metrics>,
    serial_ids: [String; 2],
    serial_changed: [watch::Sender<()>; 2],
    screen_watchers: AtomicUsize,
    changed: Condvar,
    #[cfg(target_arch = "aarch64")]
    worker: std::sync::OnceLock<thread::Thread>,
    #[cfg(target_arch = "x86_64")]
    wake: Arc<crate::wake::Wake>,
    boot_cancel: Notify,
    transfer: Option<Arc<crate::file_transfer::Transfer>>,
    hotplug_lock: tokio::sync::Mutex<()>,
}
struct EntryState {
    info: Guest,
    log: system_log::SystemLog,
    network_monitors: Vec<net::NetworkMonitor>,
    snapshots: HashMap<String, Snapshot>,
    pending: Option<String>,
    media_change: Option<MediaChange>,
    agent_cid: Option<u32>,
    hot_disks: Vec<hotplug::Attachment>,
    hotplug_change: Option<hotplug::Change>,
    reboot_requested: bool,
    serial: [SerialBuffer; 2],
    console_size: Option<ConsoleSize>,
    input: VecDeque<Vec<u8>>,
    input_size: usize,
    frame: Option<Arc<crate::machine::video::Frame>>,
    frame_requested: bool,
    graphic_input: VecDeque<crate::machine::ps2::Input>,
    routed: VecDeque<net::RoutedTcp>,
    cpu: Option<ResourceSample>,
    memory: Option<(crate::virtio::MemoryUsage, Instant)>,
}

#[derive(Default)]
struct SerialBuffer {
    data: VecDeque<u8>,
    offset: u64,
}

impl SerialBuffer {
    fn oldest(&self) -> u64 {
        self.offset - self.data.len() as u64
    }
}

struct MediaChange {
    path: String,
    reply: tokio::sync::oneshot::Sender<std::result::Result<Guest, String>>,
}

#[derive(Clone, Copy)]
struct ResourceSample {
    percent: f64,
    at: Instant,
}

#[cfg(target_arch = "x86_64")]
fn allocated_disk_bytes(board: &Machine) -> Option<u64> {
    let primary = board.disk.as_ref()?;
    std::iter::once(primary)
        .chain(board.extra_disks.iter())
        .try_fold(0u64, |total, disk| {
            Some(total.saturating_add(disk.allocated_bytes().ok()??))
        })
}
impl Entry {
    async fn wait_for_boot_cancel(&self) {
        loop {
            if self.state.lock().unwrap().info.state == State::Stopping {
                return;
            }
            self.boot_cancel.notified().await;
        }
    }

    fn notify(&self) {
        self.changed.notify_one();
        #[cfg(target_arch = "x86_64")]
        self.wake.notify();
        #[cfg(target_arch = "aarch64")]
        if let Some(worker) = self.worker.get() {
            worker.unpark();
        }
    }

    fn output(&self, bytes: &[u8]) {
        self.serial_output(0, bytes);
    }

    fn serial_output(&self, port: usize, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let mut state = self.state.lock().unwrap();
        state.log.serial(port, bytes);
        let buffer = &mut state.serial[port];
        buffer.offset += bytes.len() as u64;
        buffer.data.extend(bytes);
        let extra = buffer.data.len().saturating_sub(CONSOLE_CAPACITY);
        buffer.data.drain(..extra);
        drop(state);
        self.serial_changed[port].send_replace(());
    }

    fn check_serial_port(&self, port: u8) -> Http<usize> {
        match port {
            0 => Ok(0),
            1 if self.state.lock().unwrap().info.serial_log => Ok(1),
            1 => Err(missing("serial log port is disabled")),
            _ => Err(bad("invalid serial port")),
        }
    }

    fn queue_serial_input(&self, data: Bytes) -> Http<()> {
        if data.is_empty() || data.len() > api::CONSOLE_INPUT_LIMIT {
            return Err(bad("serial input requires 1 to 4096 bytes"));
        }
        let mut state = self.state.lock().unwrap();
        if state.info.state != State::Running {
            return Err(conflict("VM is not running"));
        }
        if state.input_size + data.len() > 32 << 10 {
            return Err(ApiError(
                StatusCode::TOO_MANY_REQUESTS,
                "console input queue is full".into(),
            ));
        }
        state.input_size += data.len();
        state.input.push_back(data.to_vec());
        self.notify();
        Ok(())
    }
    fn stopped(&self, error: Option<String>) {
        if let Some(transfer) = &self.transfer {
            transfer.stopped();
        }
        let mut state = self.state.lock().unwrap();
        state.log.stopped(error.as_deref());
        state.info.state = if error.is_some() {
            State::Failed
        } else {
            State::Stopped
        };
        state.info.error = error.unwrap_or_default();
        state.info.can_snapshot = false;
        state.cpu = None;
        state.memory = None;
        state.info.host_memory_resident_bytes = None;
        state.info.cow_ram_private_bytes = None;
        state.info.cow_ram_pss_bytes = None;
        state.fail_pending("VM stopped before capture");
        if let Some(change) = state.media_change.take() {
            let _ = change
                .reply
                .send(Err("VM stopped before media change".into()));
        }
        state.agent_cid = None;
        state.hot_disks.clear();
        if let Some(change) = state.hotplug_change.take() { change.cancel(); }
        state.routed.clear();
        self.changed.notify_all();
        drop(state);
        if let Ok(mut metrics) = self.metrics.try_lock() {
            *metrics = Default::default();
        }
        for changed in &self.serial_changed {
            changed.send_replace(());
        }
    }
}

impl EntryState {
    fn resumed(&mut self) {
        self.info.state = State::Running;
        self.log.record("vm_resumed", "");
    }

    fn guest(&self) -> Guest {
        let mut info = self.info.clone();
        info.cpu_percent = self
            .cpu
            .filter(|sample| sample.at.elapsed() < Duration::from_secs(10))
            .map(|sample| sample.percent);
        let memory = self
            .memory
            .filter(|(_, at)| at.elapsed() < Duration::from_secs(10));
        info.memory_percent = memory.map(|(sample, _)| sample.percent());
        info.memory_used_bytes = memory.map(|(sample, _)| sample.used_bytes);
        info.memory_total_bytes = memory.map(|(sample, _)| sample.total_bytes);
        info.network_stats = NetworkStats::from_interfaces(
            self.network_monitors
                .iter()
                .enumerate()
                .map(|(index, monitor)| monitor.read(index))
                .collect(),
        );
        info
    }

    fn fail_pending(&mut self, message: &str) {
        if let Some(id) = self.pending.take()
            && let Some(job) = self.snapshots.get_mut(&id)
        {
            job.state = SnapshotState::Failed;
            job.error = message.into();
        }
    }
}

pub async fn serve(
    listen: SocketAddr,
    root: PathBuf,
    token: Option<PathBuf>,
    iso_root: Option<PathBuf>,
) -> Result<()> {
    #[cfg(target_arch = "x86_64")]
    kvm::open()?;
    #[cfg(target_arch = "aarch64")]
    arm64::available()?;
    serve_node(listen, root, token, iso_root, NodeMode::Hosting, Default::default()).await
}

pub async fn serve_without_vms(
    listen: SocketAddr,
    root: PathBuf,
    token: Option<PathBuf>,
    iso_root: Option<PathBuf>,
    raw_boot_targets: std::collections::BTreeMap<api::Architecture, String>,
) -> Result<()> {
    serve_node(listen, root, token, iso_root, NodeMode::Storage, raw_boot_targets).await
}

pub async fn serve_network_only(
    listen: SocketAddr,
    root: PathBuf,
    token: Option<PathBuf>,
) -> Result<()> {
    serve_network_only_with_iso(listen, root, token, None).await
}

pub async fn serve_network_only_with_iso(
    listen: SocketAddr,
    root: PathBuf,
    token: Option<PathBuf>,
    iso_root: Option<PathBuf>,
) -> Result<()> {
    serve_node(listen, root, token, iso_root, NodeMode::NetworkOnly, Default::default()).await
}

async fn serve_node(
    listen: SocketAddr,
    root: PathBuf,
    token: Option<PathBuf>,
    iso_root: Option<PathBuf>,
    mode: NodeMode,
    raw_boot_targets: std::collections::BTreeMap<api::Architecture, String>,
) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&root)?;
    let root = fs::canonicalize(root)?;
    let path = token.unwrap_or_else(|| root.join("api.token"));
    let token = token_at(&path)?;
    let listener = tokio::net::TcpListener::bind(listen).await?;
    // Reserve host capacity for already-running vCPUs and device workers
    // while a burst of new Linux guests enters early boot.
    #[cfg(target_arch = "x86_64")]
    let boot_vcpu_limit = thread::available_parallelism().map_or(1, |n| (n.get() / 2).max(1));
    let app = App(Arc::new(Inner {
        instance: api::random_id()?,
        token,
        mode,
        raw_boot_targets,
        store: Store::new(root),
        iso_root,
        guests: Mutex::new(HashMap::new()),
        lans: net::Lans::default(),
        overlays: Mutex::new(HashMap::new()),
        overlay_removals: Mutex::new(HashMap::new()),
        forward_generations: Mutex::default(),
        shutdown: AtomicBool::new(false),
        #[cfg(target_arch = "x86_64")]
        boot_slots: Arc::new(Semaphore::new(boot_vcpu_limit)),
        #[cfg(target_arch = "x86_64")]
        boot_vcpu_limit,
    }));
    let router = Router::new()
        .merge(routers::routes())
        .route("/v1/node/resources", get(node::resources))
        .route("/v1/node/networks/apply", post(overlay::apply))
        .route("/v1/node/networks/remove", post(overlay::remove))
        .route("/v1/node/network-forwards/apply", post(forwards::apply))
        .route("/v1/node/network-forwards/delete", post(forwards::delete));
    let router = if mode != NodeMode::NetworkOnly || app.0.iso_root.is_some() {
        router.merge(iso::routes())
    } else {
        router
    };
    let router = if mode != NodeMode::NetworkOnly {
        router
            .merge(artifacts::routes())
            .merge(storage::routes())
            .merge(snapshot_admin::routes())
            .route("/v1/node/boot-profile", post(node::boot_profile))
    } else {
        router
    };
    let router = if mode != NodeMode::Hosting {
        router
            .route("/v1/vms", get(list).post(vm_disabled))
            .route("/v1/node/inspect", post(vm_disabled))
    } else {
        router.merge(vm_routes())
    }
    .layer(DefaultBodyLimit::max(artifacts::CHUNK + (64 << 10)))
    .with_state(app.clone());
    eprintln!("remud listening at http://{}", listener.local_addr()?);
    let on_shutdown = app.clone();
    axum::serve(listener, router)
        .with_graceful_shutdown(async move {
            let mut term =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                    .expect("register SIGTERM");
            tokio::select! {_ = tokio::signal::ctrl_c()=>{},_ = term.recv()=>{}}
            on_shutdown.0.shutdown.store(true, Ordering::Release);
            for guest in on_shutdown.0.guests.lock().unwrap().values() {
                let mut state = guest.state.lock().unwrap();
                if !state.info.state.finished() && state.info.state != State::Stopping {
                    state.log.stopping("daemon_shutdown");
                    state.info.state = State::Stopping;
                    state.info.can_snapshot = false;
                    guest.boot_cancel.notify_one();
                    guest.notify();
                }
            }
        })
        .await?;
    loop {
        let live = app
            .0
            .guests
            .lock()
            .unwrap()
            .values()
            .any(|entry| !entry.state.lock().unwrap().info.state.finished());
        if !live {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Ok(())
}

fn vm_routes() -> Router<App> {
    Router::new()
        .route("/v1/node/inspect", post(node::inspect))
        .route("/v1/node/vms/{vm}/tcp-probe", post(node::tcp_probe))
        .route("/v1/node/vms/{vm}/tcp/{port}", get(ingress::tunnel))
        .route("/v1/vms", get(list).post(create))
        .route("/v1/vms/{vm}", get(status).delete(delete))
        .route(
            "/v1/vms/{vm}/transfer",
            get(transfer::status).put(transfer::attach),
        )
        .route(
            "/v1/vms/{vm}/transfer/files",
            get(transfer::list).post(transfer::mkdir),
        )
        .route(
            "/v1/vms/{vm}/transfer/file",
            get(transfer::download).put(transfer::upload),
        )
        .route("/v1/vms/{vm}/pause", post(pause))
        .route("/v1/vms/{vm}/resume", post(resume))
        .route("/v1/vms/{vm}/stop", post(stop))
        .route("/v1/vms/{vm}/reboot", post(reboot))
        .route("/v1/vms/{vm}/agent", get(hotplug::agent))
        .route("/v1/vms/{vm}/processes", get(hotplug::processes))
        .route("/v1/vms/{vm}/system-logs", get(system_log::read))
        .route("/v1/vms/{vm}/hotplug", get(hotplug::list).post(hotplug::attach))
        .route("/v1/vms/{vm}/hotplug/{slot}", axum::routing::delete(hotplug::detach))
        .route("/v1/vms/{vm}/development", get(hotplug::development_status).post(hotplug::development_start).delete(hotplug::development_stop))
        .route("/v1/vms/{vm}/console", get(console).post(send))
        .route(
            "/v1/vms/{vm}/console/size",
            get(console_ws::size).put(console_ws::set_size),
        )
        .route("/v1/vms/{vm}/screen", get(screen))
        .route("/v1/vms/{vm}/screen/delta", post(screen_delta_stream))
        .route("/v1/vms/{vm}/screen/ws", get(screen_ws::upgrade))
        .route("/v1/vms/{vm}/console/ws", get(console_ws::upgrade))
        .route("/v1/vms/{vm}/input", post(graphic_input))
        .route("/v1/vms/{vm}/snapshots", post(snapshot))
        .route("/v1/vms/{vm}/snapshots/{id}", get(snapshot_status))
        .route(
            "/v1/vms/{vm}/cdrom",
            axum::routing::put(mount_iso).delete(unmount_iso),
        )
}

async fn vm_disabled(AxState(app): AxState<App>, headers: HeaderMap) -> Http<()> {
    app.auth(&headers)?;
    Err(conflict("VM hosting is disabled on this node"))
}

pub fn token_at(path: &Path) -> Result<String> {
    let candidate = format!("{}{}", api::random_id()?, api::random_id()?);
    if !path.exists() {
        let dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let mut temp = tempfile::NamedTempFile::new_in(dir)?;
        writeln!(temp, "{candidate}")?;
        temp.as_file().sync_all()?;
        if let Err(error) = temp.persist_noclobber(path)
            && error.error.kind() != io::ErrorKind::AlreadyExists
        {
            return Err(error.error.into());
        }
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file()
            && metadata.len() <= 4096
            && (metadata.permissions().mode() & 0o077) == 0,
        "token file must be a private regular file (0600)"
    );
    let token = io::read_to_string(file)?.trim().to_owned();
    ensure!(
        !token.is_empty() && token.bytes().all(|b| b.is_ascii_graphic()),
        "invalid bearer token"
    );
    Ok(token)
}

struct ApiError(StatusCode, String);
impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(serde_json::json!({"error":self.1}))).into_response()
    }
}
type Http<T> = std::result::Result<T, ApiError>;
fn bad(error: impl std::fmt::Display) -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, error.to_string())
}
fn conflict(message: &str) -> ApiError {
    ApiError(StatusCode::CONFLICT, message.into())
}
fn missing(message: &str) -> ApiError {
    ApiError(StatusCode::NOT_FOUND, message.into())
}
fn internal(error: impl std::fmt::Display) -> ApiError {
    ApiError(StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
}

impl App {
    fn auth(&self, headers: &HeaderMap) -> Http<()> {
        if headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "))
            .is_some_and(|token| bool::from(token.as_bytes().ct_eq(self.0.token.as_bytes())))
        {
            return Ok(());
        }
        Err(ApiError(
            StatusCode::UNAUTHORIZED,
            "invalid bearer token".into(),
        ))
    }
    fn guest(&self, headers: &HeaderMap, reference: &str) -> Http<Arc<Entry>> {
        self.auth(headers)?;
        let guests = self.0.guests.lock().unwrap();
        if let Some(entry) = guests.get(reference) {
            return Ok(entry.clone());
        }
        let mut candidates: Vec<_> = guests
            .values()
            .filter_map(|entry| {
                let state = entry.state.lock().unwrap();
                (state.info.name == reference).then(|| (state.info.state.finished(), entry.clone()))
            })
            .collect();
        candidates.sort_by_key(|entry| entry.0);
        match candidates.as_slice() {
            [(_, entry)] => Ok(entry.clone()),
            [(false, entry), (true, _), ..] => Ok(entry.clone()),
            [] => Err(missing("VM not found")),
            _ => Err(conflict("ambiguous VM name; use the VM ID")),
        }
    }
}

async fn list(AxState(app): AxState<App>, headers: HeaderMap) -> Http<Json<Vec<Guest>>> {
    app.auth(&headers)?;
    let mut guests: Vec<_> = app
        .0
        .guests
        .lock()
        .unwrap()
        .values()
        .map(|entry| entry.state.lock().unwrap().guest())
        .collect();
    guests.sort_by(|a, b| (&a.name, &a.id).cmp(&(&b.name, &b.id)));
    Ok(Json(guests))
}
async fn status(
    AxState(app): AxState<App>,
    headers: HeaderMap,
    UrlPath(vm): UrlPath<String>,
) -> Http<Json<Guest>> {
    Ok(Json(
        app.guest(&headers, &vm)?.state.lock().unwrap().guest(),
    ))
}

#[derive(Deserialize)]
struct NodeVmDelete {
    #[serde(default)]
    delete_transfer: bool,
}

async fn delete(
    AxState(app): AxState<App>,
    headers: HeaderMap,
    UrlPath(vm): UrlPath<String>,
    Query(options): Query<NodeVmDelete>,
) -> Http<StatusCode> {
    app.auth(&headers)?;
    if options.delete_transfer {
        if !crate::cluster::valid_vm_id(&vm) {
            return Err(bad("VM ID required for permanent deletion"));
        }
        return tokio::task::spawn_blocking(move || {
            let mut guests = app.0.guests.lock().unwrap();
            let transfer = if let Some(entry) = guests.get(&vm) {
                if !entry.state.lock().unwrap().info.state.finished() {
                    return Err(conflict("stop the VM before deleting it"));
                }
                entry.transfer.clone()
            } else {
                None
            };
            let base = &app.0.store.root;
            // Stopped VMs may be absent from the node inventory after a daemon
            // restart, or have previously disabled their transfer device.
            let removal = match transfer {
                Some(transfer) => transfer.remove(base, &vm),
                None => crate::file_transfer::Transfer::remove_directory(base, &vm),
            };
            removal.map_err(|error| {
                if error.kind() == io::ErrorKind::WouldBlock {
                    conflict(&error.to_string())
                } else {
                    internal(error)
                }
            })?;
            system_log::remove(base, &vm).map_err(internal)?;
            guests.remove(&vm);
            Ok(StatusCode::NO_CONTENT)
        })
        .await
        .map_err(internal)?;
    }
    let entry = app.guest(&headers, &vm)?;
    let mut guests = app.0.guests.lock().unwrap();
    let state = entry.state.lock().unwrap();
    if !state.info.state.finished() {
        return Err(conflict("stop the VM before deleting it"));
    }
    let id = state.info.id.clone();
    drop(state);
    if !guests
        .get(&id)
        .is_some_and(|current| Arc::ptr_eq(current, &entry))
    {
        return Err(missing("VM not found"));
    }
    guests.remove(&id);
    Ok(StatusCode::NO_CONTENT)
}

async fn create(AxState(app): AxState<App>, headers: HeaderMap, body: Bytes) -> Http<Response> {
    app.auth(&headers)?;
    if headers
        .get(crate::cluster::INSTANCE_HEADER)
        .is_some_and(|value| value.as_bytes() != app.0.instance.as_bytes())
    {
        return Err(conflict("node daemon instance changed"));
    }
    let request: Request = serde_json::from_slice(&body).map_err(bad)?;
    let id = headers
        .get(crate::cluster::VM_ID_HEADER)
        .and_then(|value| value.to_str().ok())
        .filter(|id| crate::cluster::valid_vm_id(id))
        .ok_or_else(|| bad("VMs managed by a cluster must be started through the controller"))?;
    if headers
        .get(crate::cluster::INSTANCE_HEADER)
        .is_none_or(|value| value.as_bytes() != app.0.instance.as_bytes())
    {
        return Err(conflict("node daemon instance changed"));
    }
    let boot = request
        .boot
        .as_ref()
        .ok_or_else(|| bad("boot settings required"))?;
    if (request.snapshot_id.is_empty() && (request.restore_clock.is_some() || request.snapshot_memory_clone || request.service_snapshot_clone))
        || !request.snapshot_template_id.is_empty()
    {
        return Err(bad(
            "prepare a snapshot disk template through the controller",
        ));
    }
    if request.name.len() > 128 || request.name.chars().any(char::is_control) {
        return Err(bad("invalid VM name"));
    }
    if !matches!(request.network.as_str(), "" | "lan")
        || !request.hostfwd.is_empty()
        || !request.bridge_interface.is_empty()
        || !request.bridge_link.is_empty()
        || !request.bridge_key.is_empty()
        || !request.bridge_helper.is_empty()
    {
        return Err(bad("network configuration is managed by the cluster"));
    }
    boot::validate(boot).map_err(bad)?;
    validate_host_boot(boot).map_err(|error| conflict(&error.to_string()))?;
    #[cfg(target_arch = "aarch64")]
    arm64::validate_request(&request).map_err(bad)?;
    net::validate(&request, boot.no_network).map_err(bad)?;
    if let Some(entry) = app.0.guests.lock().unwrap().get(id) {
        return Ok((
            StatusCode::ACCEPTED,
            Json(entry.state.lock().unwrap().guest()),
        )
            .into_response());
    }
    let _snapshot_guard = if !request.snapshot_id.is_empty() {
        let guard = app.0.store.management.lock().unwrap();
        let manifest = app
            .0
            .store
            .restore_manifest(&request.snapshot_id, id, &request)
            .map_err(|error| conflict(&format!("{error:#}")))?;
        if !manifest
            .lan_leases()
            .iter()
            .zip(&request.cluster_leases)
            .all(|(saved, lease)| {
                saved.name == lease.name
                    && saved.cidr == lease.cidr
                    && saved.nat == lease.nat
                    && (request.service_snapshot_clone || saved.address == lease.address)
            })
            || manifest.lan_leases().len() != request.cluster_leases.len()
        {
            return Err(conflict("snapshot LAN addresses are unavailable"));
        }
        Some(guard)
    } else {
        None
    };
    let overlays = app.0.overlays.lock().unwrap();
    if request.cluster_leases.iter().any(|lease| {
        !overlays.values().any(|network| {
            network.name == lease.name
                && network.cidr == lease.cidr
                && network.nat_enabled == lease.nat
        })
    }) {
        return Err(conflict("cluster LAN is not applied on this node"));
    }
    let (guest, _) = start_guest(&app, request, id)?;
    drop(overlays);
    Ok((
        StatusCode::ACCEPTED,
        [(header::LOCATION, format!("/v1/vms/{}", guest.id))],
        Json(guest),
    )
        .into_response())
}

fn validate_host_boot(boot: &api::Boot) -> Result<()> {
    let native = api::Architecture::native();
    ensure!(boot.architecture == native, "guest architecture does not match this node");
    Ok(())
}

fn start_guest(app: &App, request: Request, id: &str) -> Http<(Guest, Arc<Entry>)> {
    if app.0.mode != NodeMode::Hosting {
        return Err(conflict("VM hosting is disabled on this node"));
    }
    let id = id.to_owned();
    let config = request.boot.as_ref();
    let requested = if config.is_some_and(|boot| boot.no_network) {
        Vec::new()
    } else {
        net::lan_requests(&request).map_err(bad)?
    };
    let lans = if requested.is_empty() {
        Vec::new()
    } else {
        let saved = request.cluster_leases.as_slice();
        {
            if saved.len() != requested.len()
                || saved.iter().zip(&requested).any(|(lease, entry)| {
                    lease.name != entry.name || lease.cidr != entry.cidr || lease.nat != entry.nat
                })
            {
                return Err(bad(
                    "cluster lease does not match requested LAN attachments",
                ));
            }
        }
        app.0
            .lans
            .attach(&requested, saved)
            .map_err(|error| conflict(&error.to_string()))?
    };
    let guest = Guest {
        id: id.clone(),
        name: request.name.clone(),
        gpu_devices: config.map_or_else(Vec::new, |boot| boot.gpu_devices.clone()),
        dxg_proxy: config.is_some_and(|boot| boot.dxg_proxy),
        dxg_vram_max_mib: config.map_or(0, |boot| boot.dxg_vram_max_mib),
        dxg_vram_fixed_mib: config.map_or(0, |boot| boot.dxg_vram_fixed_mib),
        vm_type: request.vm_type,
        image_version: request.image_version.clone(),
        state: State::Starting,
        can_snapshot: false,
        file_transfer: config.is_some_and(|boot| boot.file_transfer),
        serial_log: config.is_some_and(|boot| boot.serial_log),
        graphics: config.is_some_and(|boot| boot.graphics),
        vram_mib: config
            .filter(|boot| boot.graphics)
            .map(|boot| boot.vram_mib),
        max_width: config
            .filter(|boot| boot.graphics)
            .map(|boot| boot.max_width),
        max_height: config
            .filter(|boot| boot.graphics)
            .map(|boot| boot.max_height),
        cdrom: config.map_or(String::new(), |boot| boot.cdrom.clone()),
        node: None,
        unreachable: false,
        cpus: config.map(|boot| boot.cpus),
        memory_mib: config.map(|boot| boot.memory_mib),
        memory_stats_enabled: config.is_some_and(|boot| boot.memory_stats),
        disk_bytes: None,
        disk_allocated_bytes: None,
        cpu_percent: None,
        memory_percent: None,
        memory_used_bytes: None,
        memory_total_bytes: None,
        host_memory_resident_bytes: None,
        cow_ram_private_bytes: None,
        cow_ram_pss_bytes: None,
        lan: lans.first().map(|port| port.lease.clone()),
        lans: lans.iter().map(|port| port.lease.clone()).collect(),
        network_stats: NetworkStats::default(),
        reported_pages: 0,
        snapshot_base: if request.snapshot_memory_clone { String::new() } else { request.snapshot_id.clone() },
        error: String::new(),
    };
    let entry = Arc::new(Entry {
        metrics: Mutex::default(),
        serial_ids: [
            api::random_id().map_err(internal)?,
            api::random_id().map_err(internal)?,
        ],
        serial_changed: std::array::from_fn(|_| watch::channel(()).0),
        state: Mutex::new(EntryState {
            info: guest.clone(),
            log: system_log::SystemLog::open(&app.0.store.root, &id),
            network_monitors: Vec::new(),
            snapshots: HashMap::new(),
            pending: None,
            media_change: None,
            agent_cid: None,
            hot_disks: Vec::new(),
            hotplug_change: None,
            reboot_requested: false,
            serial: Default::default(),
            console_size: None,
            input: VecDeque::new(),
            input_size: 0,
            frame: None,
            frame_requested: false,
            graphic_input: VecDeque::new(),
            routed: VecDeque::new(),
            cpu: None,
            memory: None,
        }),
        screen_watchers: AtomicUsize::new(0),
        changed: Condvar::new(),
        #[cfg(target_arch = "aarch64")]
        worker: std::sync::OnceLock::new(),
        #[cfg(target_arch = "x86_64")]
        wake: Arc::new(crate::wake::Wake::new().map_err(internal)?),
        boot_cancel: Notify::new(),
        hotplug_lock: tokio::sync::Mutex::new(()),
        transfer: if guest.file_transfer {
            Some(crate::file_transfer::Transfer::new(&app.0.store.root, &id).map_err(internal)?)
        } else {
            None
        },
    });
    let mut guests = app.0.guests.lock().unwrap();
    if let Some(existing) = guests.get(&id) {
        return Ok((existing.state.lock().unwrap().guest(), existing.clone()));
    }
    if app.0.shutdown.load(Ordering::Acquire) {
        return Err(conflict("server is shutting down"));
    }
    if !guest.gpu_devices.is_empty() {
        if !request.snapshot_id.is_empty() {
            return Err(conflict("GPU passthrough does not support memory snapshot restore"));
        }
        let devices = crate::gpu::available(&guest.gpu_devices)
            .map_err(|error| conflict(&format!("{error:#}")))?;
        if guests.values().any(|entry| {
            let other = entry.state.lock().unwrap();
            !other.info.state.finished() && devices.iter().any(|device| {
                device.group_devices.iter().any(|address| other.info.gpu_devices.contains(address))
            })
        }) {
            return Err(conflict("GPU IOMMU group is assigned to another VM"));
        }
    }
    if guest.dxg_proxy {
        if !request.snapshot_id.is_empty() && !crate::dxg::snapshot_available() {
            return Err(conflict("DXG proxy does not support memory snapshot restore"));
        }
        crate::dxg::available().map_err(|error| conflict(&format!("{error:#}")))?;
    }
    if !guest.name.is_empty()
        && guests.values().any(|entry| {
            let other = entry.state.lock().unwrap();
            other.info.name == guest.name && !other.info.state.finished()
        })
    {
        return Err(conflict("VM name already active"));
    }
    entry.state.lock().unwrap().log.start(!request.snapshot_id.is_empty());
    guests.insert(id.clone(), entry.clone());
    let inner = app.0.clone();
    let worker = entry.clone();
    let runtime = Handle::current();
    let poll_memory = guest.memory_stats_enabled && config.is_some_and(|boot| boot.guest_agent);
    if let Err(error) = std::thread::Builder::new()
        .name("remu-vm".into())
        .spawn(move || {
            #[cfg(target_arch = "aarch64")]
            let _ = worker.worker.set(thread::current());
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                #[cfg(target_arch = "x86_64")]
                let result = work(&inner, &worker, request, lans, &runtime);
                #[cfg(target_arch = "aarch64")]
                let result = arm64::work(&inner, &worker, request, lans, &runtime);
                result
            }));
            let error = match result {
                Ok(Ok(())) => None,
                Ok(Err(error)) => Some(format!("{error:#}")),
                Err(_) => Some("VM worker panicked".into()),
            };
            worker.stopped(error);
        })
    {
        entry.stopped(Some(error.to_string()));
        guests.remove(&id);
        return Err(internal(error));
    }
    if poll_memory {
        tokio::spawn(hotplug::sample_memory(Arc::downgrade(&entry)));
    }
    Ok((guest, entry))
}

async fn pause(
    AxState(app): AxState<App>,
    headers: HeaderMap,
    UrlPath(vm): UrlPath<String>,
) -> Http<Response> {
    action(
        app.guest(&headers, &vm)?,
        State::Running,
        State::Pausing,
        State::Paused,
    )
}
async fn resume(
    AxState(app): AxState<App>,
    headers: HeaderMap,
    UrlPath(vm): UrlPath<String>,
) -> Http<Response> {
    action(
        app.guest(&headers, &vm)?,
        State::Paused,
        State::Resuming,
        State::Running,
    )
}
fn action(entry: Arc<Entry>, from: State, transition: State, done: State) -> Http<Response> {
    let mut state = entry.state.lock().unwrap();
    if state.pending.is_some() {
        return Err(conflict("snapshot in progress"));
    }
    if state.info.state == done {
        return Ok(Json(state.guest()).into_response());
    }
    if state.info.state == from {
        state.info.state = transition;
        entry.notify();
    }
    if state.info.state != transition {
        return Err(conflict("VM state does not allow this action"));
    }
    Ok((StatusCode::ACCEPTED, Json(state.guest())).into_response())
}
async fn stop(
    AxState(app): AxState<App>,
    headers: HeaderMap,
    UrlPath(vm): UrlPath<String>,
) -> Http<Response> {
    let entry = app.guest(&headers, &vm)?;
    if headers
        .get(crate::cluster::INSTANCE_HEADER)
        .is_some_and(|value| value.as_bytes() != app.0.instance.as_bytes())
    {
        return Err(conflict("node daemon instance changed"));
    }
    let guest = stop_guest(&entry);
    let status = if guest.state.finished() {
        StatusCode::OK
    } else {
        StatusCode::ACCEPTED
    };
    Ok((status, Json(guest)).into_response())
}

async fn reboot(
    AxState(app): AxState<App>,
    headers: HeaderMap,
    UrlPath(vm): UrlPath<String>,
) -> Http<(StatusCode, Json<Guest>)> {
    let entry = app.guest(&headers, &vm)?;
    let mut state = entry.state.lock().unwrap();
    if state.pending.is_some() || state.media_change.is_some() || state.hotplug_change.is_some() {
        return Err(conflict("snapshot or media change in progress"));
    }
    if !matches!(state.info.state, State::Running | State::Paused) {
        return Err(conflict("VM must be running or paused to reboot"));
    }
    state.reboot_requested = true;
    state.info.state = State::Starting;
    state.info.can_snapshot = false;
    state.info.host_memory_resident_bytes = None;
    state.info.cow_ram_private_bytes = None;
    state.info.cow_ram_pss_bytes = None;
    state.cpu = None;
    state.memory = None;
    state.input.clear();
    state.input_size = 0;
    state.graphic_input.clear();
    entry.notify();
    Ok((StatusCode::ACCEPTED, Json(state.guest())))
}

fn stop_guest(entry: &Entry) -> Guest {
    let mut state = entry.state.lock().unwrap();
    if !state.info.state.finished() && state.info.state != State::Stopping {
        state.log.stopping("user_stop");
        state.info.state = State::Stopping;
        state.info.can_snapshot = false;
        entry.boot_cancel.notify_one();
        entry.notify();
    }
    state.guest()
}

async fn console(
    AxState(app): AxState<App>,
    headers: HeaderMap,
    UrlPath(vm): UrlPath<String>,
    Query(query): Query<api::ConsoleRead>,
) -> Http<Response> {
    let entry = app.guest(&headers, &vm)?;
    let port = entry.check_serial_port(query.port)?;
    let state = entry.state.lock().unwrap();
    let buffer = &state.serial[port];
    let start = buffer.oldest();
    let skip = query.offset.clamp(start, buffer.offset) - start;
    let data: Vec<u8> = buffer.data.iter().skip(skip as usize).copied().collect();
    let offset = buffer.offset.to_string();
    Ok((
        [
            (api::CONSOLE_OFFSET, offset.clone()),
            ("X-Lemu-Console-Offset", offset),
            ("content-type", "text/plain; charset=utf-8".into()),
        ],
        data,
    )
        .into_response())
}
async fn send(
    AxState(app): AxState<App>,
    headers: HeaderMap,
    UrlPath(vm): UrlPath<String>,
    uri: axum::http::Uri,
    data: Bytes,
) -> Http<StatusCode> {
    let entry = app.guest(&headers, &vm)?;
    if uri.query().is_some() {
        return Err(bad("console input requires the default serial port"));
    }
    entry.queue_serial_input(data)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn screen(
    AxState(app): AxState<App>,
    headers: HeaderMap,
    UrlPath(vm): UrlPath<String>,
) -> Http<Response> {
    let entry = app.guest(&headers, &vm)?;
    let frame = {
        let mut state = entry.state.lock().unwrap();
        if !state.info.graphics {
            return Err(missing("VM has no graphical display"));
        }
        state.frame_requested = true;
        let frame = state.frame.clone();
        entry.notify();
        frame
    };
    let Some(frame) = frame else {
        return Ok(StatusCode::NO_CONTENT.into_response());
    };
    let bytes = tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        let mut encoder = png::Encoder::new(&mut bytes, frame.width, frame.height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        let mut writer = encoder.write_header()?;
        writer.write_image_data(&frame.rgba)?;
        writer.finish()?;
        Ok(bytes)
    })
    .await
    .map_err(internal)?
    .map_err(internal)?;
    Ok((
        [
            (header::CONTENT_TYPE, "image/png"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        bytes,
    )
        .into_response())
}

async fn screen_delta_stream(
    AxState(app): AxState<App>,
    headers: HeaderMap,
    UrlPath(vm): UrlPath<String>,
    data: Bytes,
) -> Http<Response> {
    let previous = screen_delta::parse_request(&data).map_err(bad)?;
    let entry = app.guest(&headers, &vm)?;
    let frame = {
        let mut state = entry.state.lock().unwrap();
        if !state.info.graphics {
            return Err(missing("VM has no graphical display"));
        }
        state.frame_requested = true;
        let frame = state.frame.clone();
        entry.notify();
        frame
    };
    let Some(frame) = frame else {
        return Ok(StatusCode::NO_CONTENT.into_response());
    };
    let bytes = tokio::task::spawn_blocking(move || screen_delta::render(&frame, &previous))
        .await
        .map_err(internal)?
        .map_err(internal)?;
    let Some(bytes) = bytes else {
        return Ok(StatusCode::NO_CONTENT.into_response());
    };
    Ok((
        [
            (header::CONTENT_TYPE, "application/octet-stream"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        bytes,
    )
        .into_response())
}

async fn graphic_input(
    AxState(app): AxState<App>,
    headers: HeaderMap,
    UrlPath(vm): UrlPath<String>,
    data: Bytes,
) -> Http<StatusCode> {
    let entry = app.guest(&headers, &vm)?;
    if data.is_empty() || data.len() > 256 {
        return Err(bad("invalid graphical input size"));
    }
    let input: crate::machine::ps2::Input = serde_json::from_slice(&data).map_err(bad)?;
    match &input {
        crate::machine::ps2::Input::Key { code, .. } if code.len() > 24 => {
            return Err(bad("invalid key code"));
        }
        crate::machine::ps2::Input::Mouse { dx, dy, buttons }
            if dx.unsigned_abs() > 1024 || dy.unsigned_abs() > 1024 || *buttons > 7 =>
        {
            return Err(bad("invalid mouse input"));
        }
        _ => {}
    }
    let mut state = entry.state.lock().unwrap();
    if !state.info.graphics {
        return Err(missing("VM has no graphical input"));
    }
    if state.info.state != State::Running {
        return Err(conflict("VM is not running"));
    }
    if state.graphic_input.len() >= 256 {
        return Err(ApiError(
            StatusCode::TOO_MANY_REQUESTS,
            "graphical input queue is full".into(),
        ));
    }
    state.graphic_input.push_back(input);
    entry.notify();
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct SnapshotRequest {
    #[serde(rename = "type")]
    kind: SnapshotKind,
    id: Option<String>,
}
async fn snapshot(
    AxState(app): AxState<App>,
    headers: HeaderMap,
    UrlPath(vm): UrlPath<String>,
    body: Bytes,
) -> Http<Response> {
    let entry = app.guest(&headers, &vm)?;
    let request: SnapshotRequest = if body.is_empty() {
        SnapshotRequest::default()
    } else {
        serde_json::from_slice(&body).map_err(bad)?
    };
    let job = queue_snapshot_with_id(&app.0.store, &entry, request.kind, request.id)?;
    let id = &entry.state.lock().unwrap().info.id;
    Ok((
        StatusCode::ACCEPTED,
        [(
            header::LOCATION,
            format!("/v1/vms/{id}/snapshots/{}", job.id),
        )],
        Json(job),
    )
        .into_response())
}

fn queue_snapshot_with_id(
    store: &Store,
    entry: &Entry,
    kind: SnapshotKind,
    id: Option<String>,
) -> Http<Snapshot> {
    let _management = store.management.lock().unwrap();
    let mut state = entry.state.lock().unwrap();
    let id = id.unwrap_or(format!("snap-{}", api::random_id().map_err(internal)?));
    if !api::valid_snapshot_id(&id) {
        return Err(bad("invalid snapshot ID"));
    }
    if let Some(existing) = state
        .snapshots
        .get(&id)
        .cloned()
        .or_else(|| store.saved(&id).ok())
    {
        if existing.vm_id != state.info.id || existing.kind != kind {
            return Err(conflict("snapshot request key conflicts"));
        }
        return Ok(existing);
    }
    if !state.info.can_snapshot
        || state.pending.is_some()
        || state.media_change.is_some()
        || !matches!(state.info.state, State::Running | State::Paused)
    {
        return Err(conflict("VM is busy or does not support snapshots"));
    }
    let parent = if kind == SnapshotKind::Incremental {
        if state.info.dxg_proxy {
            return Err(conflict("CUDA requires a full VM snapshot"));
        }
        if state.info.snapshot_base.is_empty() {
            return Err(conflict("take a full snapshot first"));
        }
        state.info.snapshot_base.clone()
    } else {
        String::new()
    };
    let job = Snapshot {
        id,
        state: SnapshotState::Saving,
        parent,
        kind,
        error: String::new(),
        pause_ms: 0,
        delta: None,
        vm_id: state.info.id.clone(),
        vm_name: state.info.name.clone(),
        node: String::new(),
        created_at_unix_ms: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(internal)?
            .as_millis() as u64,
        stored_bytes: 0,
        cuda_memory_clone_available: false,
        system_managed: false,
    };
    state.snapshots.insert(job.id.clone(), job.clone());
    state.log.record("snapshot_started", &job.id);
    state.pending = Some(job.id.clone());
    entry.notify();
    Ok(job)
}
async fn snapshot_status(
    AxState(app): AxState<App>,
    headers: HeaderMap,
    UrlPath((vm, id)): UrlPath<(String, String)>,
) -> Http<Json<Snapshot>> {
    app.auth(&headers)?;
    if !api::valid_snapshot_id(&id) {
        return Err(bad("invalid snapshot ID"));
    }
    let entry = app.guest(&headers, &vm).ok();
    if let Some(entry) = &entry
        && let Some(job) = entry.state.lock().unwrap().snapshots.get(&id)
    {
        return Ok(Json(job.clone()));
    }
    let snapshot = app
        .0
        .store
        .saved(&id)
        .map_err(|_| missing("snapshot request not found"))?;
    let owner = entry
        .as_ref()
        .map(|entry| entry.state.lock().unwrap().info.id.clone())
        .unwrap_or(vm);
    if snapshot.vm_id != owner {
        return Err(missing("snapshot request not found"));
    }
    Ok(Json(snapshot))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MountIso {
    name: String,
}

async fn mount_iso(
    AxState(app): AxState<App>,
    headers: HeaderMap,
    UrlPath(vm): UrlPath<String>,
    Json(body): Json<MountIso>,
) -> Http<Json<Guest>> {
    let entry = app.guest(&headers, &vm)?;
    let path = iso::managed_path(&app, &body.name).await?;
    change_media(entry, path.to_string_lossy().into_owned()).await
}

async fn unmount_iso(
    AxState(app): AxState<App>,
    headers: HeaderMap,
    UrlPath(vm): UrlPath<String>,
) -> Http<Json<Guest>> {
    change_media(app.guest(&headers, &vm)?, String::new()).await
}

async fn change_media(entry: Arc<Entry>, path: String) -> Http<Json<Guest>> {
    if cfg!(target_arch = "aarch64") {
        return Err(conflict("ARM64 backend does not support CD-ROM media changes"));
    }
    let (reply, receive) = tokio::sync::oneshot::channel();
    {
        let mut state = entry.state.lock().unwrap();
        if !matches!(state.info.state, State::Running | State::Paused)
            || state.pending.is_some()
            || state.media_change.is_some()
        {
            return Err(conflict("VM is not ready for a CD-ROM change"));
        }
        state.media_change = Some(MediaChange { path, reply });
    }
    entry.notify();
    let result = tokio::time::timeout(Duration::from_secs(15), receive)
        .await
        .map_err(|_| conflict("CD-ROM change timed out"))?
        .map_err(|_| conflict("VM stopped before CD-ROM change"))?
        .map_err(|message| conflict(&message))?;
    Ok(Json(result))
}

#[cfg(target_arch = "x86_64")]
fn reserve_boot(
    inner: &Inner,
    entry: &Entry,
    cpus: u8,
    runtime: &Handle,
) -> Option<watch::Sender<()>> {
    let weight = usize::from(cpus).min(inner.boot_vcpu_limit) as u32;
    let permit = runtime.block_on(async {
        tokio::select! {
            biased;
            _ = entry.wait_for_boot_cancel() => None,
            permit = inner.boot_slots.clone().acquire_many_owned(weight) => permit.ok(),
        }
    })?;
    let (output, mut activity) = watch::channel(());
    runtime.spawn(async move {
        // Serial activity keeps the slot through the early userspace burst.
        // Bound the lease for silent or continuously writing guests.
        let _ = tokio::time::timeout(BOOT_SLOT_TIMEOUT, async {
            if activity.changed().await.is_ok() {
                while let Ok(Ok(())) =
                    tokio::time::timeout(BOOT_CONSOLE_QUIET, activity.changed()).await
                {
                }
            }
        })
        .await;
        drop(permit);
    });
    Some(output)
}

#[cfg(target_arch = "x86_64")]
fn work(
    inner: &Inner,
    entry: &Entry,
    request: Request,
    lans: Vec<Arc<net::LanPort>>,
    runtime: &Handle,
) -> Result<()> {
    let network = net::mode(&request);
    let volumes = inner.store.root.join("volumes");
    let vm_id = entry.state.lock().unwrap().info.id.clone();
    let mut disk = None;
    let mac = lans.first().map_or(DEFAULT_MAC, |port| port.mac());
    let mut reboot_clear_base = false;
    let original = request.boot.clone().context("missing boot config")?;
    let mut restore = if request.snapshot_id.is_empty() {
        None
    } else {
        Some(
            inner
                .store
                .restore_manifest(&request.snapshot_id, &vm_id, &request)?,
        )
    };
    let mut active = if let Some(manifest) = &restore {
        manifest.boot.clone()
    } else if original.fast_boot {
        match boot::profile(&original) {
            Ok(config) => config,
            Err(error) => fallback(entry, &original, &error),
        }
    } else {
        original.clone()
    };
    loop {
        let restoring = restore.is_some();
        if let Some(transfer) = &entry.transfer {
            transfer.stopped();
        }
        let mut boot_slot = if !restoring && !active.kernel.is_empty() {
            let Some(slot) = reserve_boot(inner, entry, active.cpus, runtime) else {
                return Ok(());
            };
            Some(slot)
        } else {
            None
        };
        if entry.state.lock().unwrap().info.state == State::Stopping {
            return Ok(());
        }
        let mut uki_share = false;
        let mut start = || -> Result<(Vm, bool)> {
            let manifest = restore.take();
            let images = manifest
                .as_ref()
                .map(|manifest| inner.store.images(&request.snapshot_id, manifest))
                .transpose()?;
            let (replacement, restored_disk) = if let Some(images) = &images {
                if request.service_snapshot_clone {
                    (None, Some(Disk::private_in(images.disk.try_clone()?, &inner.store.root)?))
                } else {
                let (replacement, disk) =
                    disk::RestoreDisk::prepare(&volumes, Path::new(&original.disk), &images.disk)?;
                (Some(replacement), Some(disk))
                }
            } else {
                (None, None)
            };
            let disk = match disk.take() {
                Some(disk) => Some(disk),
                None if restored_disk.is_some() => restored_disk,
                None if active.disk.is_empty() => None,
                None if crate::rbd::is_uri(&active.disk) => Some(Disk::open_rbd(&active.disk)?),
                None if !active.overlay_base.is_empty()
                    || disk::overlay::is_overlay(&volumes, Path::new(&active.disk)) =>
                {
                    ensure!(
                        !request.template_disk && active.create_disk_gib == 0,
                        "persistent overlays require a regular VM and use the overlay size field"
                    );
                    Some(disk::overlay::open(
                        &volumes,
                        Path::new(&active.disk),
                        &active.overlay_base,
                        active.overlay_size_bytes,
                        &vm_id,
                    )?)
                }
                None if request.template_disk => Some(Disk::open_private(Path::new(&active.disk))?),
                None => {
                    let disk = Disk::open(Path::new(&active.disk), active.create_disk_gib)?;
                    disk.protect_writable_base(&volumes)?;
                    Some(disk)
                }
            };
            let (disk, runtime_uki) = match disk {
                Some(disk)
                    if !restoring
                        && original.kernel.is_empty()
                        && !disk.is_rbd()
                        && (!active.shared_mount_path.is_empty()
                            || (active.order == "disk"
                                && active.disk_controller == "virtio-blk")) =>
                {
                    let (disk, uki) = boot::offline::runtime_uki(disk, &active)?;
                    (Some(disk), uki)
                }
                disk => (disk, None),
            };
            uki_share = runtime_uki.is_some() && !active.shared_mount_path.is_empty();
            if runtime_uki
                .as_ref()
                .is_some_and(|uki| !uki.config.kernel.is_empty())
                && boot_slot.is_none()
            {
                boot_slot = Some(
                    reserve_boot(inner, entry, active.cpus, runtime)
                        .context("VM stopped while waiting for its direct boot slot")?,
                );
            }
            let active = runtime_uki.as_ref().map_or(&active, |uki| &uki.config);
            let rom = boot::rom(active)?;
            let memory = kvm::ram(active, &rom, images.as_ref().map(|images| &images.ram))?;
            let mut ports = lans.iter();
            let network = if active.no_network {
                None
            } else if network == "lan" {
                let port = ports.next().context("missing primary LAN attachment")?;
                let mut network = net::Network::lan(port.clone())?;
                if request.service_snapshot_clone {
                    let saved = manifest.as_ref().context("missing service snapshot")?.lan_leases().first().context("missing service snapshot LAN")?;
                    network.use_clone_address(saved.address);
                }
                Some(network)
            } else {
                anyhow::bail!("network configuration is managed by the cluster")
            };
            let extra_networks = ports
                .map(|port| Ok((net::Network::lan(port.clone())?, port.mac())))
                .collect::<Result<Vec<_>>>()?;
            let (devices, saved_cpu, saved_seed) = match manifest {
                Some(manifest) => (Some(manifest.devices.context("missing x86 device state")?), Some(manifest.kvm.context("missing x86 KVM state")?), manifest.seed),
                None => (None, None, None),
            };
            let seed = if let Some(seed) = &saved_seed {
                Seed::Snapshot(&seed.image)
            } else if uki_share || runtime_uki.as_ref().is_some_and(|uki| uki.agent_injected) {
                Seed::Uki(&vm_id)
            } else {
                Seed::Boot(&vm_id)
            };
            let mut board = Machine::with_networks(
                active.clone(),
                memory,
                disk,
                network,
                mac,
                extra_networks,
                devices,
                seed,
                entry.transfer.clone(),
            )?;
            if let Some(seed) = saved_seed {
                board.restore_optical(seed.optical);
            }
            if let Some(video) = images.as_ref().and_then(|images| images.video.as_ref()) {
                board.load_video(video)?;
            }
            if restoring && active.dxg_proxy {
                board.restore_cuda(&inner.store.root.join(&request.snapshot_id).join("cuda.raw"))?;
            }
            board.monitor_network(&mut entry.state.lock().unwrap().network_monitors);
            let vm = Vm::new(
                board,
                active,
                rom.len(),
                saved_cpu,
                request.restore_clock.unwrap_or_default(),
            )?;
            if let Some(replacement) = replacement {
                let state = entry.state.lock().unwrap();
                ensure!(
                    state.info.state != State::Stopping,
                    "VM stopped before restoring snapshot"
                );
                replacement.commit()?;
            }
            Ok((vm, active.serial_log))
        };
        let (mut vm, serial_log) = match start() {
            Ok(started) => started,
            Err(_) if entry.state.lock().unwrap().info.state == State::Stopping => return Ok(()),
            Err(error) if !restoring && active.fast_boot => {
                active = fallback(entry, &original, &error);
                continue;
            }
            Err(error) => return Err(error),
        };
        active.serial_log = serial_log;
        {
            let board = vm.board.get_mut().unwrap();
            let mut state = entry.state.lock().unwrap();
            if state.info.state == State::Stopping {
                return board.flush();
            }
            state.info.state = State::Running;
            state.log.record("vm_running", "");
            state.agent_cid = board.guest_agent_cid();
            state.hot_disks.clear();
            if let Some(change) = state.hotplug_change.take() { change.cancel(); }
            state.info.serial_log = serial_log;
            state.info.can_snapshot = !request.service_snapshot_clone && boot::can_snapshot(&active);
            state.info.disk_bytes = board.disk.as_ref().map(|disk| {
                board
                    .extra_disks
                    .iter()
                    .fold(disk.len, |total, disk| total.saturating_add(disk.len))
            });
            state.info.disk_allocated_bytes = allocated_disk_bytes(board);
            state.cpu = None;
            state.memory = None;
            if reboot_clear_base {
                state.info.snapshot_base.clear();
                state.fail_pending("guest restarted before capture");
            }
        }
        let mut failure = false;
        let mut share_failed = false;
        let mut line = Vec::new();
        let mut pause_start = None;
        let mut next_host_sample = Instant::now();
        let mut commanded_reset = false;
        let transition = loop {
            let mut state = entry.state.lock().unwrap();
            if state.info.state == State::Stopping {
                break Ok(None);
            }
            if std::mem::take(&mut state.reboot_requested) {
                commanded_reset = true;
                break Ok(Some(Event::Reset));
            }
            if let Some(change) = state.media_change.take() {
                drop(state);
                let result = vm.board.get_mut().unwrap().set_cdrom(&change.path);
                let mut state = entry.state.lock().unwrap();
                let response = match result {
                    Ok(()) => {
                        active.cdrom = change.path;
                        let reason = if active.cdrom.is_empty() { "ejected" } else { "mounted" };
                        state.log.record("media_changed", reason);
                        state.info.cdrom = active.cdrom.clone();
                        state.info.can_snapshot = !request.service_snapshot_clone && boot::can_snapshot(&active);
                        Ok(state.guest())
                    }
                    Err(error) => Err(format!("{error:#}")),
                };
                drop(state);
                let _ = change.reply.send(response);
                continue;
            }
            if let Some(change) = state.hotplug_change.take() {
                hotplug::apply(vm.board.get_mut().unwrap(), &mut state, change);
                continue;
            }
            if let Some(id) = &state.pending {
                let job = state.snapshots[id].clone();
                drop(state);
                let start = pause_start.take().unwrap_or_else(Instant::now);
                let result = inner.store.save(&job, &active, network, &mut vm);
                let mut state = entry.state.lock().unwrap();
                state.pending = None;
                let job = state.snapshots.get_mut(&job.id).unwrap();
                job.pause_ms = start.elapsed().as_millis() as u64;
                match result {
                    Ok((delta, stored_bytes)) => {
                        job.state = SnapshotState::Complete;
                        job.delta = delta;
                        job.stored_bytes = stored_bytes;
                        job.cuda_memory_clone_available = active.dxg_proxy && active.no_network
                            && job.kind == SnapshotKind::Full && crate::dxg::snapshot_available();
                    }
                    Err(error) => {
                        job.state = SnapshotState::Failed;
                        job.error = format!("{error:#}");
                    }
                }
                let snapshot_id = job.id.clone();
                let completed = (job.state == SnapshotState::Complete).then(|| job.clone());
                if let Some(completed) = &completed {
                    state.info.snapshot_base = completed.id.clone();
                    state.log.record("snapshot_complete", &completed.id);
                } else {
                    state.log.record("snapshot_failed", &snapshot_id);
                }
                drop(state);
                if let Some(completed) = completed
                    && let Err(error) = inner.store.update_catalog(&completed)
                {
                    eprintln!("persist snapshot catalog: {error:#}");
                }
                continue;
            }
            if state.info.state == State::Paused {
                drop(entry.changed.wait(state).unwrap());
                continue;
            }
            drop(state);
            let mut previous_video_mode = None;
            let mut dirty_log_failed = false;
            let outcome = vm.run_with_wake(true, &entry.wake, |board, vm_fd, cpu| {
                let [data, logs] = board.ready_serial_output();
                if !data.is_empty()
                    && boot_slot
                        .as_ref()
                        .is_some_and(|slot| slot.send(()).is_err())
                {
                    boot_slot = None;
                }
                if uki_share || (active.fast_boot) {
                    for &byte in &data {
                        if byte == b'\n' {
                            let message = String::from_utf8_lossy(&line);
                            if uki_share && message.starts_with("REMU_SHARE_MOUNT_FAILED: ") {
                                share_failed = true;
                            } else if active.fast_boot
                                && !uki_share
                                && boot::fast_boot_failure(&message)
                            {
                                failure = true;
                            }
                            line.clear();
                        } else if line.len() < 1024 {
                            line.push(byte);
                        }
                    }
                }
                entry.output(&data);
                entry.serial_output(1, &logs);
                let mut state = entry.state.lock().unwrap();
                let watchers = entry.screen_watchers.load(Ordering::Acquire);
                if watchers > 0 && !board.video_dirty_logging_enabled() && !dirty_log_failed {
                    if board.set_video_dirty_logging(vm_fd, true) {
                        previous_video_mode = None;
                    } else {
                        dirty_log_failed = true;
                    }
                } else if watchers == 0 && board.video_dirty_logging_enabled() {
                    if !board.set_video_dirty_logging(vm_fd, false) {
                        previous_video_mode = None;
                    }
                }
                if std::mem::take(&mut state.frame_requested) {
                    let capture = if dirty_log_failed || watchers == 0 {
                        true
                    } else {
                        match board.video_needs_capture(vm_fd, &mut previous_video_mode) {
                            Ok(capture) => capture,
                            Err(error) => {
                                eprintln!("video dirty log failed; using full capture: {error:#}");
                                dirty_log_failed = true;
                                board.set_video_dirty_logging(vm_fd, false);
                                true
                            }
                        }
                    };
                    if capture {
                        state.frame = board.frame().map(Arc::new);
                    }
                }
                if state.info.state != State::Running
                    || state.pending.is_some()
                    || state.media_change.is_some()
                    || state.hotplug_change.is_some()
                    || failure
                    || share_failed
                {
                    if state.pending.is_some() {
                        pause_start = Some(Instant::now());
                    }
                    return Ok(true);
                }
                state.info.reported_pages = board.devices.reported_pages();
                if Instant::now() >= next_host_sample {
                    state.info.host_memory_resident_bytes = board.memory.resident_bytes().ok();
                    if request.service_snapshot_clone {
                        let usage = board.memory.cow_usage();
                        state.info.cow_ram_private_bytes = usage.map(|usage| usage.0);
                        state.info.cow_ram_pss_bytes = usage.map(|usage| usage.1);
                    }
                    state.info.disk_allocated_bytes = if state.hot_disks.is_empty() { allocated_disk_bytes(board) } else { None };
                    next_host_sample = Instant::now() + Duration::from_secs(10);
                }
                if let Some(percent) = cpu {
                    state.cpu = Some(ResourceSample {
                        percent,
                        at: Instant::now(),
                    });
                }
                if let Some(sample) = board.take_memory_sample() {
                    state.memory = Some((sample, Instant::now()));
                }
                if let Some(size) = &state.console_size {
                    board.set_console_size(size.rows, size.cols);
                }
                for route in state.routed.drain(..) {
                    if let Some(network) = &mut board.network {
                        network.route_tcp(route);
                    }
                }
                let queued = state.input_size;
                while let Some(data) = state.input.front() {
                    if !board.input(data) {
                        break;
                    }
                    state.input_size -= data.len();
                    state.input.pop_front();
                }
                if queued != state.input_size {
                    entry.serial_changed[0].send_replace(());
                }
                while let Some(input) = state.graphic_input.pop_front() {
                    board.graphic_input(&input);
                }
                Ok(false)
            });
            drop(boot_slot.take());
            let board = vm.board.get_mut().unwrap();
            entry.output(&board.take_output());
            entry.serial_output(1, &board.take_log_output());
            let mut state = entry.state.lock().unwrap();
            if state.info.state == State::Stopping {
                break Ok(None);
            }
            if std::mem::take(&mut state.reboot_requested) {
                commanded_reset = true;
                break Ok(Some(Event::Reset));
            }
            if outcome.as_ref().is_ok_and(|event| event.is_none())
                && !failure
                && state.info.state == State::Pausing
            {
                state.info.state = State::Paused;
                state.log.record("vm_paused", "");
            }
            if failure
                || share_failed
                || outcome.as_ref().is_err()
                || outcome.as_ref().is_ok_and(Option::is_some)
            {
                break outcome;
            }
            if state.info.state == State::Resuming {
                state.resumed();
            }
            if state.info.state == State::Paused {
                while state.info.state == State::Paused && state.pending.is_none() {
                    state = entry.changed.wait(state).unwrap();
                }
                if state.info.state == State::Resuming {
                    state.resumed();
                }
            }
        };
        let board = vm.board.get_mut().unwrap();
        board.flush()?;
        let stopped = entry.state.lock().unwrap().info.state == State::Stopping;
        if stopped {
            return Ok(());
        }
        ensure!(
            !share_failed,
            "guest could not mount CephFS at {}",
            active.shared_mount_path
        );
        match transition {
            Ok(Some(Event::Reset)) if commanded_reset || !request.exit_on_reboot => {
                let reason = if commanded_reset { "user_reboot" } else { "guest_reboot" };
                entry.state.lock().unwrap().log.reboot(reason);
                disk = board.disk.take();
                reboot_clear_base = true;
                if restoring {
                    active = if original.fast_boot {
                        boot::profile(&original)
                            .unwrap_or_else(|error| fallback(entry, &original, &error))
                    } else {
                        original.clone()
                    };
                }
            }
            Ok(Some(Event::Reset)) if !failure => {
                entry.state.lock().unwrap().log.stopping("exit_on_reboot");
                return Ok(());
            }
            Ok(_) if !failure => return Ok(()),
            result if !restoring && active.fast_boot => {
                disk = board.disk.take();
                reboot_clear_base = true;
                let error = result.err().unwrap_or_else(|| {
                    anyhow::anyhow!("guest reported a kernel or initramfs failure")
                });
                active = fallback(entry, &original, &error);
            }
            Err(error) => return Err(error),
            Ok(_) => anyhow::bail!("guest boot failed"),
        }
    }
}

#[cfg(target_arch = "x86_64")]
fn fallback(entry: &Entry, config: &Boot, error: &anyhow::Error) -> Boot {
    entry.state.lock().unwrap().log.record("boot_fallback", &error.to_string());
    entry.output(
        format!(
            "remu: fast boot failed ({error:#}); retrying with {}\r\n",
            config.firmware
        )
        .as_bytes(),
    );
    let mut config = config.clone();
    config.fast_boot = false;
    config.kernel.clear();
    config.initrd.clear();
    config.append.clear();
    config
}
