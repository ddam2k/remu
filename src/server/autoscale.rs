use super::{
    App, Entry, Http, bad, conflict, internal, missing, queue_snapshot, restore_lans, start_guest,
    stop_guest,
};
use crate::{
    api::{
        self, AutoscaleConfig, AutoscaleInstance, AutoscaleStatus, Request, SnapshotKind,
        SnapshotState, State,
    },
    boot,
    net::{Delivery, ProxyStream, Receipt, RoutedTcp},
};
use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, State as AxState},
    http::{HeaderMap, StatusCode},
    routing::get,
};
use std::{
    collections::VecDeque,
    net::SocketAddr,
    sync::{Arc, Mutex, atomic::Ordering},
    time::{Duration, Instant},
};
use tokio::{
    net::TcpListener,
    sync::{Notify, mpsc, watch},
};

const TICK: Duration = Duration::from_millis(25);
const RETRY: Duration = Duration::from_secs(1);
const ROUTE_RETRY: Duration = Duration::from_millis(100);
const MAX_ROUTES_PER_VM: usize = 128;
const MAX_HANDSHAKES_PER_VM: usize = 4;
const RESOURCE_WARMUP: Duration = Duration::from_secs(3);
const RESOURCE_SAMPLE_MAX_AGE: Duration = Duration::from_secs(4);

pub(super) struct Group {
    status: Mutex<AutoscaleStatus>,
    stop: Notify,
    done: watch::Receiver<bool>,
}

impl Group {
    pub(super) fn view(&self) -> AutoscaleStatus {
        self.status.lock().unwrap().clone()
    }

    pub(super) async fn stop(&self) {
        self.stop.notify_one();
        let _ = self.done.clone().wait_for(|done| *done).await;
    }
}

enum Ingress {
    Host(TcpListener),
    Lan {
        clients: mpsc::Receiver<ProxyStream>,
    },
}

impl Ingress {
    async fn accept(&mut self) -> std::io::Result<Option<ProxyStream>> {
        match self {
            Self::Host(listener) => {
                let (stream, _) = listener.accept().await?;
                Ok(Some(ProxyStream::Tcp(stream.into_std()?)))
            }
            Self::Lan { clients, .. } => Ok(clients.recv().await),
        }
    }
}

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route(api::AUTOSCALE_PATH, get(list).post(create))
        .route("/v1/autoscale/{group}", get(status).delete(delete))
}

async fn list(AxState(app): AxState<App>, headers: HeaderMap) -> Http<Json<Vec<AutoscaleStatus>>> {
    app.auth(&headers)?;
    let mut statuses: Vec<_> = app
        .0
        .autoscale
        .lock()
        .unwrap()
        .values()
        .map(|group| group.status.lock().unwrap().clone())
        .collect();
    statuses.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(Json(statuses))
}

fn find(app: &App, name: &str) -> Http<Arc<Group>> {
    app.0
        .autoscale
        .lock()
        .unwrap()
        .get(name)
        .cloned()
        .ok_or_else(|| missing("autoscale group not found"))
}

async fn status(
    AxState(app): AxState<App>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Http<Json<AutoscaleStatus>> {
    app.auth(&headers)?;
    Ok(Json(find(&app, &name)?.status.lock().unwrap().clone()))
}

async fn create(
    AxState(app): AxState<App>,
    headers: HeaderMap,
    body: Bytes,
) -> Http<(StatusCode, Json<AutoscaleStatus>)> {
    app.auth(&headers)?;
    let config: AutoscaleConfig = serde_json::from_slice(&body).map_err(bad)?;
    let inner = app.0.clone();
    let config = tokio::task::spawn_blocking(move || validate(&inner, config))
        .await
        .map_err(internal)?
        .map_err(bad)?;
    let listener = TcpListener::bind(config.listen)
        .await
        .with_context(|| format!("bind TCP {}", config.listen))
        .map_err(bad)?;
    let listen = listener.local_addr().map_err(internal)?;
    let id = api::random_id().map_err(internal)?;
    let (group, info, done) = new_group(&config, listen);
    let mut groups = app.0.autoscale.lock().unwrap();
    if app.0.shutdown.load(Ordering::Acquire) {
        return Err(conflict("server is shutting down"));
    }
    if groups.contains_key(&config.name) {
        return Err(conflict("autoscale group already exists"));
    }
    groups.insert(config.name.clone(), group.clone());
    drop(groups);
    tokio::spawn(run(app, group, config, id, Ingress::Host(listener), done));
    Ok((StatusCode::CREATED, Json(info)))
}

fn new_group(
    config: &AutoscaleConfig,
    listen: SocketAddr,
) -> (Arc<Group>, AutoscaleStatus, watch::Sender<bool>) {
    let info = AutoscaleStatus {
        name: config.name.clone(),
        listen,
        guest_port: config.guest_port,
        min: config.min,
        max: config.max,
        idle_timeout_secs: config.idle_timeout_secs,
        scale_in_delay_secs: config.scale_in_delay_secs,
        connections_per_second: config.connections_per_second,
        connections_last_second: 0,
        connections_total: 0,
        connection_demand: 0,
        cpu_target_percent: config.cpu_target_percent,
        memory_target_percent: config.memory_target_percent,
        cpu_percent: None,
        memory_percent: None,
        resource_metrics_ready: false,
        queued: 0,
        active: 0,
        snapshot_id: config.snapshot_id.clone(),
        instances: Vec::new(),
        error: String::new(),
    };
    let (done, completion) = watch::channel(false);
    let group = Arc::new(Group {
        status: Mutex::new(info.clone()),
        stop: Notify::new(),
        done: completion,
    });
    (group, info, done)
}

pub(super) fn start_lan_service(
    app: App,
    config: AutoscaleConfig,
    id: String,
    clients: mpsc::Receiver<ProxyStream>,
) -> Arc<Group> {
    let (group, _, done) = new_group(&config, config.listen);
    tokio::spawn(run(
        app,
        group.clone(),
        config,
        id,
        Ingress::Lan { clients },
        done,
    ));
    group
}

async fn delete(
    AxState(app): AxState<App>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Http<StatusCode> {
    app.auth(&headers)?;
    let group = find(&app, &name)?;
    group.stop().await;
    let mut groups = app.0.autoscale.lock().unwrap();
    if groups
        .get(&name)
        .is_some_and(|current| Arc::ptr_eq(current, &group))
    {
        groups.remove(&name);
    }
    Ok(StatusCode::NO_CONTENT)
}

fn validate(inner: &super::Inner, mut config: AutoscaleConfig) -> Result<AutoscaleConfig> {
    ensure!(
        !config.name.is_empty()
            && config.name.len() <= 48
            && config
                .name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
        "group name must contain 1–48 ASCII letters, digits, hyphens or underscores"
    );
    ensure!(config.guest_port != 0, "guest_port is required");
    for (name, target) in [
        ("cpu_target_percent", config.cpu_target_percent),
        ("memory_target_percent", config.memory_target_percent),
    ] {
        ensure!(
            target.is_none_or(|target| (1..=100).contains(&target)),
            "{name} must be 1–100"
        );
    }
    ensure!(
        config.max != 0 && config.min <= config.max,
        "require 0 <= min <= max and max >= 1"
    );
    ensure!(
        config.connections_per_second > 0,
        "connections_per_second must be positive"
    );
    ensure!(
        config.scale_in_delay_secs > 0,
        "scale_in_delay_secs must be positive"
    );
    ensure!(
        config.request_timeout_secs > 0 && config.max_pending > 0,
        "request_timeout_secs and max_pending must be positive"
    );
    ensure!(
        config.boot.is_some() == config.snapshot_id.is_empty(),
        "provide exactly one of boot or snapshot_id"
    );
    if let Some(template) = &mut config.boot {
        template.memory_stats |= config.memory_target_percent.is_some();
        boot::validate(template)?;
        if template.fast_boot {
            *template = boot::profile(template)?;
            template.fast_boot = false;
        }
        boot::validate(template)?;
        ensure!(
            !template.no_network && boot::can_snapshot(template) && template.create_disk_gib == 0,
            "autoscale boot needs an existing disk, direct Linux boot, VirtIO block and VirtIO network"
        );
    } else {
        let manifest = inner.store.manifest(&config.snapshot_id)?;
        ensure!(
            !manifest.boot.no_network
                && manifest.network == "lan"
                && manifest.lan_leases().len() == 1
                && manifest.lan_leases()[0].nat,
            "autoscale requires a snapshot with NAT enabled on one LAN"
        );
        ensure!(
            config.memory_target_percent.is_none() || manifest.boot.memory_stats,
            "memory autoscaling requires a snapshot taken with memory_stats enabled"
        );
    }
    Ok(config)
}

struct Waiting {
    client: ProxyStream,
    since: Instant,
    assignment: Option<(String, Receipt)>,
}

struct Active {
    since: Instant,
    receipt: Receipt,
}

struct Member {
    entry: Arc<Entry>,
    id: String,
    state: State,
    ready: bool,
    draining: bool,
    next_route: Instant,
    last_route: Instant,
    connecting: usize,
    active: Vec<Active>,
    running_since: Instant,
    cpu_percent: Option<f64>,
    memory_percent: Option<f64>,
}

impl Member {
    fn stop(&mut self) {
        self.state = stop_guest(&self.entry).state;
    }

    fn load(&self) -> usize {
        self.connecting + self.active.len()
    }

    fn submit(&mut self, waiting: &mut Waiting, port: u16, now: Instant) {
        let mut state = self.entry.state.lock().unwrap();
        if state.info.state != State::Running || state.pending.is_some() {
            self.next_route = now + ROUTE_RETRY;
            return;
        }
        let Ok(stream) = waiting.client.try_clone() else {
            self.next_route = now + ROUTE_RETRY;
            return;
        };
        let (route, receipt) = RoutedTcp::new(stream, port);
        state.routed.push_back(route);
        self.entry.notify();
        waiting.assignment = Some((self.id.clone(), receipt));
        self.last_route = now;
        self.connecting += 1;
    }
}

struct Rate {
    epoch: Instant,
    buckets: [(u64, u64); 10],
}

impl Rate {
    fn slot(&self, now: Instant) -> u64 {
        (now.duration_since(self.epoch).as_millis() / 100) as u64
    }

    fn record(&mut self, now: Instant) {
        let slot = self.slot(now);
        let bucket = &mut self.buckets[slot as usize % self.buckets.len()];
        if bucket.0 != slot {
            *bucket = (slot, 0);
        }
        bucket.1 = bucket.1.saturating_add(1);
    }

    fn window_start(&self, now: Instant) -> u64 {
        self.slot(now).saturating_sub(self.buckets.len() as u64 - 1)
    }

    fn count(&self, window_start: u64) -> u64 {
        self.buckets
            .iter()
            .filter(|(bucket, _)| *bucket >= window_start)
            .fold(0u64, |count, (_, n)| count.saturating_add(*n))
    }
}

#[derive(Default)]
struct Load {
    sum: f64,
    samples: usize,
}

impl Load {
    fn add(&mut self, sample: Option<f64>) {
        if let Some(sample) = sample {
            self.sum += sample;
            self.samples += 1;
        }
    }

    fn average(&self) -> Option<f64> {
        (self.samples != 0).then(|| self.sum / self.samples as f64)
    }

    fn required(&self, target: Option<u8>) -> usize {
        target.map_or(0, |target| (self.sum / f64::from(target)).ceil() as usize)
    }
}

struct Demand {
    connections: u64,
    resource_vms: usize,
    metrics_ready: bool,
}

struct Controller {
    app: App,
    config: AutoscaleConfig,
    id: String,
    next_member: u64,
    members: Vec<Member>,
    waiting: VecDeque<Waiting>,
    rate: Rate,
    connections_total: u64,
    last_connection: Instant,
    low_demand_since: Option<Instant>,
    next_launch: Instant,
    next_capture: Instant,
    capture: Option<(Arc<Entry>, String)>,
    snapshot_id: String,
    error: String,
}

impl Controller {
    fn accept(&mut self, client: ProxyStream) {
        let now = Instant::now();
        self.last_connection = now;
        self.rate.record(now);
        self.connections_total = self.connections_total.saturating_add(1);
        if self.waiting.len() < self.config.max_pending {
            self.waiting.push_back(Waiting {
                client,
                since: now,
                assignment: None,
            });
        }
    }

    fn connection_counts(&self, now: Instant) -> (u64, u64) {
        let window_start = self.rate.window_start(now);
        let recent = self.rate.count(window_start);
        // Connections already counted at arrival only add demand again once
        // that bucket leaves the window and the connection is still open.
        let older = self
            .waiting
            .iter()
            .map(|waiting| waiting.since)
            .chain(
                self.members
                    .iter()
                    .flat_map(|member| member.active.iter().map(|active| active.since)),
            )
            .filter(|since| self.rate.slot(*since) < window_start)
            .count();
        (recent, recent.saturating_add(older as u64))
    }

    fn refresh(&mut self, group: &Group, now: Instant) -> Demand {
        let mut cpu = Load::default();
        let mut memory = Load::default();
        for member in &mut self.members {
            let state = member.entry.state.lock().unwrap();
            if member.state != State::Running && state.info.state == State::Running {
                member.running_since = now;
            }
            member.state = state.info.state;
            if self.snapshot_id.is_empty() && !state.info.snapshot_base.is_empty() {
                self.snapshot_id.clone_from(&state.info.snapshot_base);
            }
            if member.state == State::Failed {
                self.error.clone_from(&state.info.error);
                self.next_launch = now + RETRY;
            }
            let warmed = member.state == State::Running
                && now.duration_since(member.running_since) >= RESOURCE_WARMUP;
            let fresh = |sample: &super::ResourceSample| {
                warmed && now.saturating_duration_since(sample.at) <= RESOURCE_SAMPLE_MAX_AGE
            };
            member.cpu_percent = state.cpu.filter(fresh).map(|sample| sample.percent);
            member.memory_percent = state
                .memory
                .filter(|(_, at)| {
                    warmed && now.saturating_duration_since(*at) <= RESOURCE_SAMPLE_MAX_AGE
                })
                .map(|(sample, _)| sample.percent());
            cpu.add(member.cpu_percent);
            memory.add(member.memory_percent);
        }
        self.members.retain(|member| {
            if member.state.finished() {
                self.app.0.guests.lock().unwrap().remove(&member.id);
                false
            } else {
                true
            }
        });
        let (recent, connections) = self.connection_counts(now);
        let monitored = self
            .members
            .iter()
            .filter(|member| member.state != State::Stopping)
            .count();
        let metrics_ready = (self.config.cpu_target_percent.is_none() || cpu.samples == monitored)
            && (self.config.memory_target_percent.is_none() || memory.samples == monitored);
        let mut view = group.status.lock().unwrap();
        view.instances = self
            .members
            .iter()
            .map(|member| AutoscaleInstance {
                id: member.id.clone(),
                state: member.state,
                ready: member.ready && member.state == State::Running,
                draining: member.draining,
                active: member.active.len(),
                cpu_percent: member.cpu_percent,
                memory_percent: member.memory_percent,
            })
            .collect();
        view.queued = self.waiting.len();
        view.active = self.members.iter().map(|member| member.active.len()).sum();
        view.connections_last_second = recent;
        view.connections_total = self.connections_total;
        view.connection_demand = connections;
        view.cpu_percent = cpu.average();
        view.memory_percent = memory.average();
        view.resource_metrics_ready = metrics_ready;
        view.snapshot_id.clone_from(&self.snapshot_id);
        view.error.clone_from(&self.error);
        Demand {
            connections,
            resource_vms: cpu
                .required(self.config.cpu_target_percent)
                .max(memory.required(self.config.memory_target_percent)),
            metrics_ready,
        }
    }

    fn collect_routes(&mut self, now: Instant) {
        for member in &mut self.members {
            member.connecting = 0;
            member
                .active
                .retain(|active| active.receipt.state() == Delivery::Connected);
        }
        let timeout = Duration::from_secs(self.config.request_timeout_secs);
        self.waiting.retain_mut(|waiting| {
            let expired = now.duration_since(waiting.since) >= timeout;
            let Some((id, receipt)) = waiting.assignment.take() else {
                return !expired;
            };
            let state = if expired {
                receipt.cancel_pending()
            } else {
                receipt.state()
            };
            let member = self.members.iter_mut().find(|member| member.id == id);
            match state {
                Delivery::Connecting => {
                    if let Some(member) = member {
                        member.connecting += 1;
                    }
                    waiting.assignment = Some((id, receipt));
                    true
                }
                Delivery::Connected | Delivery::Closed => {
                    if let Some(member) = member {
                        member.ready = true;
                        if state == Delivery::Connected {
                            member.active.push(Active {
                                since: waiting.since,
                                receipt,
                            });
                        }
                    }
                    false
                }
                Delivery::Retry => {
                    if let Some(member) = member {
                        member.next_route = now + ROUTE_RETRY;
                    }
                    !expired
                }
                Delivery::Cancelled => false,
            }
        });
    }

    fn serving(&self) -> usize {
        self.members
            .iter()
            .filter(|member| !member.draining && member.state != State::Stopping)
            .count()
    }

    fn launch(&mut self, limit: usize, now: Instant) {
        let growing = limit
            .saturating_sub(self.serving())
            .min(usize::from(self.config.max) - self.members.len());
        if now < self.next_launch {
            return;
        }
        for _ in 0..growing {
            self.next_member += 1;
            let boot = if self.snapshot_id.is_empty() {
                self.config.boot.clone()
            } else {
                None
            };
            let mut request = Request {
                name: format!(
                    "{}-{}-{}",
                    self.config.name,
                    &self.id[..12],
                    self.next_member
                ),
                boot,
                snapshot_id: self.snapshot_id.clone(),
                network: "lan".into(),
                exit_on_reboot: true,
                ..Request::default()
            };
            let result = if !self.snapshot_id.is_empty() {
                self.app
                    .0
                    .store
                    .manifest(&request.snapshot_id)
                    .map_err(bad)
                    .and_then(|manifest| {
                        request.network.clone_from(&manifest.network);
                        restore_lans(&mut request, manifest.lan_leases()).map_err(bad)?;
                        start_guest(
                            &self.app,
                            request,
                            Some(manifest),
                            true,
                            Some(&self.id),
                            None,
                        )
                    })
            } else {
                start_guest(&self.app, request, None, true, None, None)
            };
            match result {
                Ok((guest, entry)) => self.members.push(Member {
                    entry,
                    id: guest.id,
                    state: State::Starting,
                    ready: false,
                    draining: false,
                    next_route: now,
                    last_route: now,
                    connecting: 0,
                    active: Vec::new(),
                    running_since: now,
                    cpu_percent: None,
                    memory_percent: None,
                }),
                Err(error) => {
                    self.error = error.1;
                    self.next_launch = now + RETRY;
                    break;
                }
            }
        }
    }

    fn capture_result(&mut self, now: Instant) {
        let Some((entry, id)) = &self.capture else {
            return;
        };
        let job = entry.state.lock().unwrap().snapshots[id].clone();
        match job.state {
            SnapshotState::Saving => return,
            SnapshotState::Complete => {
                self.snapshot_id = job.id;
                self.error.clear();
            }
            SnapshotState::Failed => {
                self.error = job.error;
                self.next_capture = now + RETRY;
            }
        }
        self.capture = None;
    }

    fn scale_to_zero(&mut self, now: Instant) {
        if self.snapshot_id.is_empty() {
            if self.capture.is_some() {
                return;
            }
            if let Some(member) = self
                .members
                .iter()
                .find(|member| member.state == State::Running && member.ready)
            {
                if now >= self.next_capture {
                    match queue_snapshot(&self.app.0.store, &member.entry, SnapshotKind::Full) {
                        Ok(job) => self.capture = Some((member.entry.clone(), job.id)),
                        Err(error) => {
                            self.error = error.1;
                            self.next_capture = now + RETRY;
                        }
                    }
                }
                return;
            }
            if self
                .members
                .iter()
                .any(|member| member.state != State::Stopping)
            {
                // A timed-out cold start is not a reusable service image.
                self.error = "guest TCP service never became ready; no snapshot was saved".into();
            }
        }
        for member in &mut self.members {
            if member.state != State::Stopping {
                member.stop();
            }
        }
    }

    fn finish_or_cancel_drain(&mut self, target: usize) {
        let need_capacity = target > self.serving();
        if let Some(member) = self
            .members
            .iter_mut()
            .find(|member| member.draining && member.state != State::Stopping)
        {
            if need_capacity {
                member.draining = false;
            } else if member.load() == 0 {
                member.stop();
            }
        }
    }

    fn scale_in(&mut self, target: usize, now: Instant) {
        let reducible = self.members.len() > target.max(1)
            && self
                .members
                .iter()
                .all(|member| member.state == State::Running && !member.draining)
            && self
                .waiting
                .iter()
                .all(|waiting| waiting.assignment.is_some());
        if !reducible {
            self.low_demand_since = None;
            return;
        }
        let since = *self.low_demand_since.get_or_insert(now);
        if now.duration_since(since) < Duration::from_secs(self.config.scale_in_delay_secs) {
            return;
        }
        if let Some(member) = self
            .members
            .iter_mut()
            .min_by_key(|member| (member.ready, member.load(), member.last_route))
        {
            member.draining = true;
            if member.load() == 0 {
                member.stop();
            }
        }
        self.low_demand_since = None;
    }

    fn step(&mut self, group: &Group, now: Instant) {
        self.capture_result(now);
        self.collect_routes(now);
        let demand = self.refresh(group, now);
        let minimum = usize::from(self.config.min);
        let idle = self.waiting.is_empty()
            && self.members.iter().all(|member| member.load() == 0)
            && now.duration_since(self.last_connection)
                >= Duration::from_secs(self.config.idle_timeout_secs);
        if minimum == 0 && idle && demand.metrics_ready && demand.resource_vms <= 1 {
            self.low_demand_since = None;
            self.scale_to_zero(now);
            return;
        }
        let tcp_vms = demand
            .connections
            .div_ceil(u64::from(self.config.connections_per_second))
            .min(u64::from(self.config.max)) as usize;
        let target = minimum
            .max(tcp_vms)
            .max(demand.resource_vms)
            .min(usize::from(self.config.max));
        self.finish_or_cancel_drain(target);
        self.launch(target, now);
        for waiting in self
            .waiting
            .iter_mut()
            .filter(|waiting| waiting.assignment.is_none())
        {
            if let Some(member) = self
                .members
                .iter_mut()
                .filter(|member| {
                    member.state == State::Running
                        && !member.draining
                        && member.next_route <= now
                        && member.load() < MAX_ROUTES_PER_VM
                        && member.connecting < MAX_HANDSHAKES_PER_VM
                        && (member.ready || member.connecting == 0)
                })
                .min_by_key(|member| (member.load(), !member.ready, member.last_route))
            {
                member.submit(waiting, self.config.guest_port, now);
            } else {
                break;
            }
        }
        if demand.metrics_ready {
            self.scale_in(target, now);
        } else {
            self.low_demand_since = None;
        }
    }
}

async fn run(
    app: App,
    group: Arc<Group>,
    config: AutoscaleConfig,
    id: String,
    mut ingress: Ingress,
    done: watch::Sender<bool>,
) {
    let now = Instant::now();
    let mut controller = Controller {
        app,
        snapshot_id: config.snapshot_id.clone(),
        config,
        id,
        next_member: 0,
        members: Vec::new(),
        waiting: VecDeque::new(),
        rate: Rate {
            epoch: now,
            buckets: [(0, 0); 10],
        },
        connections_total: 0,
        last_connection: now,
        low_demand_since: None,
        next_launch: now,
        next_capture: now,
        capture: None,
        error: String::new(),
    };
    let mut interval = tokio::time::interval(TICK);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    while !controller.app.0.shutdown.load(Ordering::Acquire) {
        tokio::select! {
            _ = group.stop.notified() => break,
            _ = interval.tick() => controller.step(&group, Instant::now()),
            result = ingress.accept() => match result {
                Ok(Some(stream)) => controller.accept(stream),
                Ok(None) => break,
                Err(error) => {
                    controller.error = error.to_string();
                    tokio::time::sleep(ROUTE_RETRY).await;
                }
            }
        }
    }
    drop(ingress);
    controller.waiting.clear();
    for member in &mut controller.members {
        member.stop();
    }
    while !controller.members.is_empty() {
        controller.refresh(&group, Instant::now());
        if !controller.members.is_empty() {
            tokio::time::sleep(TICK).await;
        }
    }
    let _ = done.send(true);
}
