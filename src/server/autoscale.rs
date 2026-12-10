use super::{
    App, Entry, Http, bad, conflict, internal, missing, queue_snapshot, start_guest, stop_guest,
};
use crate::{
    api::{
        self, AutoscaleConfig, AutoscaleInstance, AutoscaleStatus, Guest, Request, SnapshotKind,
        SnapshotState, State,
    },
    boot,
    net::{Delivery, Receipt, RoutedTcp},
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
    net::TcpStream,
    sync::{Arc, Mutex, atomic::Ordering},
    time::{Duration, Instant},
};
use tokio::{
    net::TcpListener,
    sync::{Notify, watch},
};

const TICK: Duration = Duration::from_millis(25);
const RETRY: Duration = Duration::from_secs(1);
const ROUTE_RETRY: Duration = Duration::from_millis(100);
const MAX_ROUTES_PER_VM: usize = 128;
const MAX_HANDSHAKES_PER_VM: usize = 4;

pub(super) struct Group {
    status: Mutex<AutoscaleStatus>,
    stop: Notify,
    done: watch::Receiver<bool>,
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
        connection_demand: 0,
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
    let mut groups = app.0.autoscale.lock().unwrap();
    if app.0.shutdown.load(Ordering::Acquire) {
        return Err(conflict("server is shutting down"));
    }
    if groups.contains_key(&config.name) {
        return Err(conflict("autoscale group already exists"));
    }
    groups.insert(config.name.clone(), group.clone());
    drop(groups);
    tokio::spawn(run(app, group, config, id, listener, done));
    Ok((StatusCode::CREATED, Json(info)))
}

async fn delete(
    AxState(app): AxState<App>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Http<StatusCode> {
    app.auth(&headers)?;
    let group = find(&app, &name)?;
    group.stop.notify_one();
    let _ = group.done.clone().wait_for(|done| *done).await;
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
            !manifest.boot.no_network && manifest.network == "nat",
            "autoscale requires a NAT-enabled snapshot"
        );
    }
    Ok(config)
}

struct Waiting {
    client: TcpStream,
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
}

impl Member {
    fn info(&self) -> Guest {
        self.entry.state.lock().unwrap().info.clone()
    }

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

struct Controller {
    app: App,
    config: AutoscaleConfig,
    id: String,
    next_member: u64,
    members: Vec<Member>,
    waiting: VecDeque<Waiting>,
    rate: Rate,
    last_connection: Instant,
    low_demand_since: Option<Instant>,
    next_launch: Instant,
    next_capture: Instant,
    capture: Option<(Arc<Entry>, String)>,
    snapshot_id: String,
    error: String,
}

impl Controller {
    fn accept(&mut self, client: TcpStream) {
        let now = Instant::now();
        self.last_connection = now;
        self.rate.record(now);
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

    fn refresh(&mut self, group: &Group, now: Instant) -> u64 {
        for member in &mut self.members {
            let guest = member.info();
            member.state = guest.state;
            if self.snapshot_id.is_empty() && !guest.snapshot_base.is_empty() {
                self.snapshot_id = guest.snapshot_base;
            }
            if guest.state == State::Failed {
                self.error = guest.error;
                self.next_launch = now + RETRY;
            }
        }
        self.members.retain(|member| {
            if member.state.finished() {
                self.app.0.guests.lock().unwrap().remove(&member.id);
                false
            } else {
                true
            }
        });
        let (recent, demand) = self.connection_counts(now);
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
            })
            .collect();
        view.queued = self.waiting.len();
        view.active = self.members.iter().map(|member| member.active.len()).sum();
        view.connections_last_second = recent;
        view.connection_demand = demand;
        view.snapshot_id.clone_from(&self.snapshot_id);
        view.error.clone_from(&self.error);
        demand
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
            let request = Request {
                name: format!(
                    "{}-{}-{}",
                    self.config.name,
                    &self.id[..12],
                    self.next_member
                ),
                boot,
                snapshot_id: self.snapshot_id.clone(),
                network: "nat".into(),
                exit_on_reboot: true,
                ..Request::default()
            };
            match start_guest(&self.app, request, None, true) {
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
                    match queue_snapshot(&member.entry, SnapshotKind::Full) {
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
        if minimum == 0 && idle {
            self.low_demand_since = None;
            self.scale_to_zero(now);
            return;
        }
        let required = demand
            .div_ceil(u64::from(self.config.connections_per_second))
            .min(u64::from(self.config.max)) as usize;
        let target = minimum.max(required);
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
        self.scale_in(target, now);
    }
}

async fn run(
    app: App,
    group: Arc<Group>,
    config: AutoscaleConfig,
    id: String,
    listener: TcpListener,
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
            result = listener.accept() => match result {
                Ok((stream, _)) => {
                    if let Ok(stream) = stream.into_std() {
                        controller.accept(stream);
                    }
                }
                Err(error) => {
                    controller.error = error.to_string();
                    tokio::time::sleep(ROUTE_RETRY).await;
                }
            }
        }
    }
    drop(listener);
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
