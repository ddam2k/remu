use super::*;
use crate::disk::Disk;
use serde::Serialize;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Kind {
    Raw,
    Rbd,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Volume {
    kind: Kind,
    name: String,
}

#[derive(Clone, Debug, Serialize)]
pub(super) struct Attachment {
    pub slot: u8,
    pub serial: String,
    pub volume: Volume,
    pub size_bytes: u64,
    pub guest_ready: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub guest_removed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

type Reply = tokio::sync::oneshot::Sender<std::result::Result<Attachment, String>>;
pub(super) enum Change {
    Attach {
        disk: Disk,
        volume: Volume,
        serial: String,
        reply: Reply,
    },
    Detach {
        slot: u8,
        serial: String,
        reply: Reply,
    },
}

impl Change {
    pub fn cancel(self) {
        let reply = match self {
            Self::Attach { reply, .. } | Self::Detach { reply, .. } => reply,
        };
        let _ = reply.send(Err("VM stopped before disk change".into()));
    }
}

#[cfg(target_arch = "x86_64")]
pub(super) fn apply(board: &mut Machine, state: &mut EntryState, change: Change) {
    let (reply, result, event) = match change {
        Change::Attach {
            disk,
            volume,
            serial,
            reply,
        } => {
            let size_bytes = disk.len;
            let serial_bytes: [u8; 20] = serial
                .as_bytes()
                .try_into()
                .expect("generated serial is fixed length");
            let result = board.attach_hot_disk(disk, serial_bytes).map(|slot| {
                let attachment = Attachment {
                    slot,
                    serial,
                    volume,
                    size_bytes,
                    guest_ready: false,
                    guest_removed: false,
                    error: None,
                };
                state.hot_disks.push(attachment.clone());
                attachment
            });
            (reply, result, "disk_attached")
        }
        Change::Detach {
            slot,
            serial,
            reply,
        } => {
            let serial_bytes: [u8; 20] = serial
                .as_bytes()
                .try_into()
                .expect("generated serial is fixed length");
            let result = board.detach_hot_disk(slot, &serial_bytes).and_then(|()| {
                let index = state
                    .hot_disks
                    .iter()
                    .position(|disk| disk.slot == slot && disk.serial == serial)
                    .context("attachment record was lost")?;
                Ok(state.hot_disks.remove(index))
            });
            (reply, result, "disk_detached")
        }
    };
    if result.is_ok() {
        state.log.record(event, "");
        state.info.disk_bytes = Some(
            board
                .disk
                .as_ref()
                .map_or(0, |disk| disk.len)
                .saturating_add(board.extra_disks.iter().map(|disk| disk.len).sum::<u64>())
                .saturating_add(board.hot_disk_capacity()),
        );
        state.info.disk_allocated_bytes = if state.hot_disks.is_empty() {
            allocated_disk_bytes(board)
        } else {
            None
        };
    }
    let _ = reply.send(result.map_err(|error| format!("{error:#}")));
}

fn ready(entry: &Entry) -> Http<u32> {
    let state = entry.state.lock().unwrap();
    if state.info.state != State::Running {
        return Err(conflict("VM must be running"));
    }
    state
        .agent_cid
        .ok_or_else(|| conflict("guest agent device is not enabled"))
}

fn verify_instance(app: &App, headers: &HeaderMap) -> Http<()> {
    if headers
        .get(crate::cluster::INSTANCE_HEADER)
        .is_some_and(|value| value.as_bytes() != app.0.instance.as_bytes())
    {
        return Err(conflict("node daemon instance changed"));
    }
    Ok(())
}

async fn command(cid: u32, request: serde_json::Value) -> Http<serde_json::Value> {
    tokio::task::spawn_blocking(move || crate::vsock::request(cid, request))
        .await
        .map_err(internal)?
        .map_err(|error| conflict(&format!("{error:#}")))
}

async fn metrics(entry: &Arc<Entry>, cid: u32, kind: crate::vsock::Metric) -> Http<serde_json::Value> {
    let entry = entry.clone();
    tokio::task::spawn_blocking(move || {
        let mut client = entry.metrics.lock().unwrap();
        if ready(&entry)? != cid {
            return Err(conflict("VM restarted before metrics collection"));
        }
        let result = client.request(cid, kind).map_err(|error| conflict(&format!("{error:#}")))?;
        if ready(&entry).ok() != Some(cid) {
            *client = Default::default();
            return Err(conflict("VM stopped or restarted during metrics collection"));
        }
        Ok(result)
    })
    .await
    .map_err(internal)?
}

async fn boot_id(cid: u32) -> Http<String> {
    let hello = command(cid, serde_json::json!({"type":"hello"})).await?;
    if hello["protocol"] != 1 {
        return Err(conflict("unsupported guest agent protocol"));
    }
    hello["boot_id"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| conflict("guest agent did not provide boot ID"))
}

pub(super) async fn agent(
    AxState(app): AxState<App>,
    headers: HeaderMap,
    UrlPath(vm): UrlPath<String>,
) -> Http<Json<serde_json::Value>> {
    let entry = app.guest(&headers, &vm)?;
    Ok(Json(
        command(ready(&entry)?, serde_json::json!({"type":"hello"})).await?,
    ))
}

#[derive(Deserialize, Serialize)]
struct Process {
    pid: u32,
    name: String,
    state: char,
    cpu_percent: Option<f64>,
    rss_bytes: u64,
}

#[derive(Deserialize, Serialize)]
pub(super) struct ProcessReport {
    memory: crate::virtio::MemoryUsage,
    total: usize,
    processes: Vec<Process>,
}

fn valid_memory(sample: crate::virtio::MemoryUsage) -> bool {
    sample.total_bytes > 0 && sample.used_bytes <= sample.total_bytes
}

pub(super) async fn processes(
    AxState(app): AxState<App>,
    headers: HeaderMap,
    UrlPath(vm): UrlPath<String>,
) -> Http<Json<ProcessReport>> {
    verify_instance(&app, &headers)?;
    let entry = app.guest(&headers, &vm)?;
    let cid = ready(&entry)?;
    let reply = metrics(&entry, cid, crate::vsock::Metric::Processes).await?;
    let report: ProcessReport = serde_json::from_value(reply)
        .map_err(|_| conflict("invalid guest process report"))?;
    if !valid_memory(report.memory)
        || report.processes.len() > 4096
        || report.total < report.processes.len()
        || report.processes.iter().any(|p| {
            p.name.len() > 64 || p.cpu_percent.is_some_and(|cpu| cpu < 0.0 || !cpu.is_finite())
        })
    {
        return Err(conflict("invalid guest process report"));
    }
    if ready(&entry)? != cid {
        return Err(conflict("VM restarted during process collection"));
    }
    Ok(Json(report))
}

// ARM64 has no balloon statistics device. On x86, prefer fresh balloon
// samples and use the agent only when the guest driver has not reported.
pub(super) async fn sample_memory(entry: std::sync::Weak<Entry>) {
    let mut timer = tokio::time::interval(Duration::from_secs(3));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        timer.tick().await;
        let Some(entry) = entry.upgrade() else { return };
        let cid = {
            let state = entry.state.lock().unwrap();
            if state.info.state.finished() { return }
            if state.info.state != State::Running
                || (cfg!(target_arch = "x86_64") && state.memory.is_some_and(|(_, at)| at.elapsed() < Duration::from_secs(5)))
            {
                continue;
            }
            let Some(cid) = state.agent_cid else { continue };
            cid
        };
        let Ok(reply) = metrics(&entry, cid, crate::vsock::Metric::Memory).await else { continue };
        let Ok(sample) = serde_json::from_value(reply) else { continue };
        let mut state = entry.state.lock().unwrap();
        if state.info.state == State::Running && state.agent_cid == Some(cid) && valid_memory(sample) {
            state.memory = Some((sample, Instant::now()));
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DevelopmentStart {
    slot: u8,
    user: String,
    port: u16,
}

pub(super) async fn development_status(
    AxState(app): AxState<App>,
    headers: HeaderMap,
    UrlPath(vm): UrlPath<String>,
) -> Http<Json<serde_json::Value>> {
    verify_instance(&app, &headers)?;
    let entry = app.guest(&headers, &vm)?;
    Ok(Json(
        command(
            ready(&entry)?,
            serde_json::json!({"type":"development_status"}),
        )
        .await?,
    ))
}

pub(super) async fn development_start(
    AxState(app): AxState<App>,
    headers: HeaderMap,
    UrlPath(vm): UrlPath<String>,
    Json(body): Json<DevelopmentStart>,
) -> Http<Json<serde_json::Value>> {
    verify_instance(&app, &headers)?;
    let entry = app.guest(&headers, &vm)?;
    let _operation = entry.hotplug_lock.lock().await;
    let cid = ready(&entry)?;
    let disk = entry
        .state
        .lock()
        .unwrap()
        .hot_disks
        .iter()
        .find(|disk| disk.slot == body.slot && disk.guest_ready && !disk.guest_removed)
        .cloned()
        .ok_or_else(|| conflict("development disk is not attached and ready"))?;
    let boot = boot_id(cid).await?;
    Ok(Json(command(cid,serde_json::json!({"type":"development_start","slot":disk.slot,"serial":disk.serial,"user":body.user,"port":body.port,"boot_id":boot})).await?))
}

pub(super) async fn development_stop(
    AxState(app): AxState<App>,
    headers: HeaderMap,
    UrlPath(vm): UrlPath<String>,
) -> Http<Json<serde_json::Value>> {
    verify_instance(&app, &headers)?;
    let entry = app.guest(&headers, &vm)?;
    let _operation = entry.hotplug_lock.lock().await;
    let cid = ready(&entry)?;
    let status = command(cid, serde_json::json!({"type":"development_status"})).await?;
    let Some(slot) = status["slot"].as_u64() else {
        return Ok(Json(status));
    };
    let disk = entry
        .state
        .lock()
        .unwrap()
        .hot_disks
        .iter()
        .find(|disk| u64::from(disk.slot) == slot && status["serial"] == disk.serial)
        .cloned()
        .ok_or_else(|| conflict("development disk reservation changed"))?;
    let boot = boot_id(cid).await?;
    Ok(Json(command(cid,serde_json::json!({"type":"development_stop","slot":disk.slot,"serial":disk.serial,"boot_id":boot})).await?))
}

pub(super) async fn list(
    AxState(app): AxState<App>,
    headers: HeaderMap,
    UrlPath(vm): UrlPath<String>,
) -> Http<Json<Vec<Attachment>>> {
    verify_instance(&app, &headers)?;
    let entry = app.guest(&headers, &vm)?;
    let _operation = entry.hotplug_lock.lock().await;
    let state = entry.state.lock().unwrap();
    if state.hotplug_change.is_some() {
        return Err(conflict("disk operation pending"));
    }
    let disks = state.hot_disks.clone();
    Ok(Json(disks))
}

fn validate(volume: &Volume) -> Http<()> {
    if !(1..=48).contains(&volume.name.len())
        || !volume
            .name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(bad("invalid managed disk name"));
    }
    Ok(())
}

async fn open_disk(app: &App, vm: &str, volume: Volume) -> Http<Disk> {
    let root = storage::root(app)?;
    let vm = vm.to_owned();
    tokio::task::spawn_blocking(move || -> Result<Disk> {
        match volume.kind {
            Kind::Raw => {
                let path = root.join(format!("{}.raw", volume.name));
                let metadata = fs::symlink_metadata(&path)?;
                if metadata.is_dir() && crate::disk::overlay::is_overlay(&root, &path) {
                    crate::disk::overlay::open(&root, &path, "", None, &vm)
                } else {
                    ensure!(
                        metadata.is_file(),
                        "RAW volume must be a managed regular file"
                    );
                    let disk = Disk::open(&path, 0)?;
                    disk.protect_writable_base(&root)?;
                    Ok(disk)
                }
            }
            Kind::Rbd => Disk::open_rbd(&format!("rbd:remu-vm/{}", volume.name)),
        }
    })
    .await
    .map_err(internal)?
    .map_err(|error| conflict(&format!("{error:#}")))
}

async fn enqueue(
    entry: &Arc<Entry>,
    cid: u32,
    change: Change,
    receiver: tokio::sync::oneshot::Receiver<std::result::Result<Attachment, String>>,
) -> Http<Attachment> {
    {
        let mut state = entry.state.lock().unwrap();
        if state.info.state != State::Running
            || state.agent_cid != Some(cid)
            || state.hotplug_change.is_some()
        {
            return Err(conflict("VM changed before disk operation"));
        }
        state.hotplug_change = Some(change);
    }
    entry.notify();
    receiver
        .await
        .map_err(|_| conflict("VM stopped before disk operation"))?
        .map_err(|error| conflict(&error))
}

pub(super) async fn attach(
    AxState(app): AxState<App>,
    headers: HeaderMap,
    UrlPath(vm): UrlPath<String>,
    Json(volume): Json<Volume>,
) -> Http<Json<Attachment>> {
    verify_instance(&app, &headers)?;
    if cfg!(target_arch = "aarch64") {
        return Err(conflict("ARM64 disk hotplug requires a hotpluggable device bus"));
    }
    validate(&volume)?;
    let entry = app.guest(&headers, &vm)?;
    let _operation = entry.hotplug_lock.lock().await;
    let cid = ready(&entry)?;
    let boot = boot_id(cid).await?;
    let existing = entry
        .state
        .lock()
        .unwrap()
        .hot_disks
        .iter()
        .find(|disk| disk.volume.kind == volume.kind && disk.volume.name == volume.name)
        .cloned();
    let mut attachment = if let Some(existing) = existing {
        existing
    } else {
        let disk = open_disk(&app, &vm, volume.clone()).await?;
        let serial = format!("remu-{}", &api::random_id().map_err(internal)?[..15]);
        let (reply, receiver) = tokio::sync::oneshot::channel();
        enqueue(
            &entry,
            cid,
            Change::Attach {
                disk,
                volume,
                serial,
                reply,
            },
            receiver,
        )
        .await?
    };
    if attachment.guest_removed {
        return Err(conflict("disk removal is pending; retry detach"));
    }
    let result = command(cid, serde_json::json!({"type":"rescan","slot":attachment.slot,"serial":attachment.serial,"boot_id":boot})).await;
    attachment.guest_ready = result.is_ok();
    attachment.error = result.err().map(|error| error.1);
    let mut state = entry.state.lock().unwrap();
    if state.agent_cid != Some(cid) {
        return Err(conflict("VM restarted during disk attachment"));
    }
    let record = state
        .hot_disks
        .iter_mut()
        .find(|disk| disk.serial == attachment.serial)
        .ok_or_else(|| conflict("disk no longer attached"))?;
    *record = attachment.clone();
    Ok(Json(attachment))
}

pub(super) async fn detach(
    AxState(app): AxState<App>,
    headers: HeaderMap,
    UrlPath((vm, slot)): UrlPath<(String, u8)>,
) -> Http<Json<Attachment>> {
    verify_instance(&app, &headers)?;
    if cfg!(target_arch = "aarch64") {
        return Err(conflict("ARM64 disk hotplug requires a hotpluggable device bus"));
    }
    let entry = app.guest(&headers, &vm)?;
    let _operation = entry.hotplug_lock.lock().await;
    let cid = ready(&entry)?;
    let attachment = entry
        .state
        .lock()
        .unwrap()
        .hot_disks
        .iter()
        .find(|disk| disk.slot == slot)
        .cloned()
        .ok_or_else(|| missing("hotplug disk not found"))?;
    if !attachment.guest_removed {
        let boot = boot_id(cid).await?;
        // Re-discover the same device on retry if an earlier removal response was lost.
        command(cid, serde_json::json!({"type":"rescan","slot":slot,"serial":attachment.serial,"boot_id":boot})).await?;
        command(cid, serde_json::json!({"type":"remove","slot":slot,"serial":attachment.serial,"boot_id":boot})).await?;
        let mut state = entry.state.lock().unwrap();
        if state.agent_cid != Some(cid) {
            return Err(conflict("VM restarted during disk removal"));
        }
        let record = state
            .hot_disks
            .iter_mut()
            .find(|disk| disk.serial == attachment.serial)
            .ok_or_else(|| conflict("disk no longer attached"))?;
        record.guest_ready = false;
        record.guest_removed = true;
    }
    let (reply, receiver) = tokio::sync::oneshot::channel();
    Ok(Json(
        enqueue(
            &entry,
            cid,
            Change::Detach {
                slot,
                serial: attachment.serial,
                reply,
            },
            receiver,
        )
        .await?,
    ))
}
