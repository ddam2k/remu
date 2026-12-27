mod proxy;

use super::*;
use anyhow::Context;
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    sync::{Mutex as StdMutex, atomic::AtomicUsize},
    time::Instant,
};
use tokio::{
    net::TcpListener,
    sync::{Notify, watch},
    task::{JoinHandle, JoinSet},
};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Protocol {
    Http,
    Https,
    Websocket,
    WebsocketTls,
    Grpc,
    Grpcs,
}

impl Protocol {
    fn tls(self) -> bool {
        matches!(self, Self::Https | Self::WebsocketTls | Self::Grpcs)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Target {
    Vm { id: String, port: u16 },
    ServiceGroup { name: String },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Rule {
    pub name: String,
    pub domain: String,
    pub external_port: u16,
    #[serde(default = "root")]
    pub path: String,
    #[serde(default)]
    pub certificate: Option<String>,
    pub backend_protocol: Protocol,
    #[serde(default)]
    pub backend_tls_name: Option<String>,
    #[serde(default)]
    pub backend_ca_pem: Option<String>,
    pub target: Target,
}

fn root() -> String {
    "/".into()
}

pub(super) fn normalize_domain(domain: &str) -> Option<String> {
    let domain = domain.strip_suffix('.').unwrap_or(domain);
    if domain.is_empty()
        || domain.len() > 253
        || domain.parse::<IpAddr>().is_ok()
        || !domain.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
    {
        return None;
    }
    Some(domain.to_ascii_lowercase())
}

impl Rule {
    pub(super) fn normalize(&mut self) -> Result<()> {
        ensure!(valid_name(&self.name), "invalid ingress name");
        self.domain = normalize_domain(&self.domain).context("invalid ingress domain")?;
        ensure!(self.external_port != 0, "invalid ingress port");
        ensure!(
            self.path.starts_with('/')
                && self.path.len() <= 1024
                && !self.path.contains(['?', '#', '%', '\\'])
                && self.path.parse::<axum::http::uri::PathAndQuery>().is_ok()
                && !self
                    .path
                    .split('/')
                    .any(|segment| matches!(segment, "." | "..")),
            "invalid ingress path"
        );
        self.path
            .truncate(self.path.trim_end_matches('/').len().max(1));
        ensure!(
            self.certificate.as_deref().is_none_or(valid_name),
            "invalid certificate name"
        );
        match &self.target {
            Target::Vm { id, port } => ensure!(valid_vm_id(id) && *port != 0, "invalid VM target"),
            Target::ServiceGroup { name } => {
                ensure!(valid_name(name), "invalid service group target")
            }
        }
        if let Some(name) = &mut self.backend_tls_name {
            *name = normalize_domain(name).context("invalid backend TLS server name")?;
        }
        if self.backend_tls_name.is_some() || self.backend_ca_pem.is_some() {
            ensure!(
                self.backend_protocol.tls(),
                "backend TLS settings require a TLS protocol"
            );
        }
        if let Some(pem) = &self.backend_ca_pem {
            ensure!(pem.len() <= 64 << 10, "backend CA PEM is too large");
            crate::ingress::tls_client(&[], Some(pem))?;
        }
        Ok(())
    }
}

#[derive(Serialize)]
pub(super) struct RuleStatus {
    #[serde(flatten)]
    pub(super) rule: Rule,
    pub(super) bound: bool,
    pub(super) listen: SocketAddr,
    pub(super) ready_backends: usize,
    pub(super) error: Option<String>,
}

#[derive(PartialEq, Eq)]
struct Certificate {
    pem: String,
    key: String,
}

#[derive(Clone, PartialEq, Eq)]
struct Backend {
    vm: String,
    port: u16,
    url: String,
    token: String,
    instance: String,
}

#[derive(PartialEq, Eq)]
struct Resolved {
    rule: Rule,
    cert: Option<Arc<Certificate>>,
    targets: Vec<Backend>,
    wait: Duration,
}

struct Listener {
    task: JoinHandle<()>,
    config: watch::Sender<Option<Arc<proxy::Port>>>,
    desired: Vec<Resolved>,
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.config.send_replace(None);
        self.task.abort();
    }
}

#[derive(Default)]
struct Listeners {
    running: HashMap<u16, Listener>,
    errors: HashMap<u16, String>,
}

pub(super) struct Ingress {
    bind: IpAddr,
    listeners: Mutex<Listeners>,
    groups: StdMutex<HashMap<String, Arc<GroupTraffic>>>,
    instance: String,
    demand: Arc<Notify>,
    routes_changed: Notify,
}

impl Ingress {
    pub(super) fn new(bind: IpAddr) -> Result<Self> {
        Ok(Self {
            bind,
            listeners: Mutex::default(),
            groups: StdMutex::default(),
            instance: crate::api::random_id()?,
            demand: Arc::new(Notify::new()),
            routes_changed: Notify::new(),
        })
    }

    pub(super) async fn statuses(&self, rules: Vec<Rule>) -> Vec<RuleStatus> {
        let listeners = self.listeners.lock().await;
        rules
            .into_iter()
            .map(|rule| {
                let applied = listeners
                    .running
                    .get(&rule.external_port)
                    .filter(|listener| !listener.task.is_finished())
                    .and_then(|listener| listener.desired.iter().find(|entry| entry.rule == rule));
                RuleStatus {
                    bound: applied.is_some(),
                    listen: SocketAddr::new(self.bind, rule.external_port),
                    ready_backends: applied.map_or(0, |entry| entry.targets.len()),
                    error: listeners.errors.get(&rule.external_port).cloned(),
                    rule,
                }
            })
            .collect()
    }

    async fn reconcile(&self, desired: BTreeMap<u16, Vec<Resolved>>) {
        let group_names: HashSet<_> = desired
            .values()
            .flatten()
            .filter_map(|entry| match &entry.rule.target {
                Target::ServiceGroup { name } => Some(name.as_str()),
                Target::Vm { .. } => None,
            })
            .collect();
        let groups = {
            let mut groups = self.groups.lock().unwrap();
            groups
                .retain(|name, traffic| group_names.contains(name.as_str()) || traffic.in_flight());
            for name in group_names {
                groups.entry(name.to_owned()).or_insert_with(|| {
                    Arc::new(GroupTraffic {
                        traffic: StdMutex::default(),
                        demand: self.demand.clone(),
                    })
                });
            }
            groups.clone()
        };
        let mut listeners = self.listeners.lock().await;
        listeners
            .running
            .retain(|port, listener| desired.contains_key(port) && !listener.task.is_finished());
        listeners.errors.clear();
        for (port, routes) in desired {
            if listeners
                .running
                .get(&port)
                .is_some_and(|listener| listener.desired == routes)
            {
                continue;
            }
            let addr = SocketAddr::new(self.bind, port);
            match Self::apply(listeners.running.get_mut(&port), addr, routes, &groups).await {
                Ok(Some(listener)) => {
                    listeners.running.insert(port, listener);
                }
                Ok(None) => {}
                Err(error) => {
                    listeners.running.remove(&port);
                    listeners.errors.insert(port, format!("{error:#}"));
                }
            }
        }
    }

    async fn apply(
        previous: Option<&mut Listener>,
        addr: SocketAddr,
        routes: Vec<Resolved>,
        groups: &HashMap<String, Arc<GroupTraffic>>,
    ) -> Result<Option<Listener>> {
        let settings = Some(Arc::new(proxy::Port::new(&routes, groups)?));
        if let Some(previous) = previous {
            previous.config.send_replace(settings);
            previous.desired = routes;
            return Ok(None);
        }
        let listener = TcpListener::bind(addr)
            .await
            .with_context(|| format!("bind ingress {addr}"))?;
        let (config, receiver) = watch::channel(settings);
        Ok(Some(Listener {
            task: tokio::spawn(proxy::serve(listener, receiver)),
            config,
            desired: routes,
        }))
    }

    fn load(&self, wake: &mut Vec<String>) -> HashMap<String, GroupLoad> {
        self.groups
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(name, group)| {
                let mut traffic = group.traffic.lock().unwrap();
                if std::mem::take(&mut traffic.wake) && traffic.pending != 0 {
                    wake.push(name.clone());
                }
                let load = traffic.load();
                (load.recent != 0 || load.pending != 0 || !load.active.is_empty())
                    .then(|| (name.clone(), load))
            })
            .collect()
    }
}

#[derive(Deserialize, Serialize)]
pub(super) struct GroupLoad {
    pub recent: u64,
    pub pending: u64,
    pub active: HashMap<String, u64>,
}

struct GroupTraffic {
    traffic: StdMutex<Traffic>,
    demand: Arc<Notify>,
}

#[derive(Default)]
struct Traffic {
    wake: bool,
    recent: VecDeque<(Instant, u64)>,
    pending: u64,
    active: HashMap<String, u64>,
}

impl GroupTraffic {
    fn in_flight(&self) -> bool {
        let traffic = self.traffic.lock().unwrap();
        traffic.pending != 0 || !traffic.active.is_empty()
    }

    fn request(self: &Arc<Self>, cold: bool) -> TrafficGuard {
        let mut traffic = self.traffic.lock().unwrap();
        traffic.expire();
        match traffic.recent.back_mut() {
            Some((when, count)) if when.elapsed() < Duration::from_secs(1) => *count += 1,
            _ => traffic.recent.push_back((Instant::now(), 1)),
        }
        if cold && traffic.pending == 0 {
            traffic.wake = true;
            self.demand.notify_one();
        }
        traffic.pending += 1;
        TrafficGuard {
            group: self.clone(),
            vm: None,
        }
    }

    fn pending(self: &Arc<Self>) -> TrafficGuard {
        self.traffic.lock().unwrap().pending += 1;
        TrafficGuard {
            group: self.clone(),
            vm: None,
        }
    }
}

impl Traffic {
    fn load(&mut self) -> GroupLoad {
        self.expire();
        GroupLoad {
            recent: self.recent.iter().map(|(_, count)| count).sum(),
            pending: self.pending,
            active: self.active.clone(),
        }
    }

    fn expire(&mut self) {
        while self
            .recent
            .front()
            .is_some_and(|(when, _)| when.elapsed() >= Duration::from_secs(10))
        {
            self.recent.pop_front();
        }
    }
}

struct TrafficGuard {
    group: Arc<GroupTraffic>,
    vm: Option<String>,
}

impl TrafficGuard {
    fn connect(&mut self, vm: &str) {
        let mut traffic = self.group.traffic.lock().unwrap();
        traffic.pending -= 1;
        *traffic.active.entry(vm.to_owned()).or_default() += 1;
        self.vm = Some(vm.to_owned());
    }
}

impl Drop for TrafficGuard {
    fn drop(&mut self) {
        let mut traffic = self.group.traffic.lock().unwrap();
        if let Some(vm) = &self.vm {
            let active = traffic.active.get_mut(vm).unwrap();
            *active -= 1;
            if *active == 0 {
                traffic.active.remove(vm);
            }
        } else {
            traffic.pending -= 1;
        }
    }
}

impl Controller {
    // A stopped controller cannot acknowledge later backend changes. Retire its
    // records only after it has stopped accepting connections and publishing.
    pub(super) async fn close_ingress(&self) -> Result<()> {
        self.0.ingress.listeners.lock().await.running.clear();
        let slot = self.db().await?;
        slot.as_ref().unwrap().execute(
            "WITH removed AS (
                DELETE FROM remu_cluster_ingress_targets WHERE cluster=$1 AND controller=$2
             ) DELETE FROM remu_cluster_ingress_load WHERE cluster=$1 AND controller=$2",
            &[&self.0.name, &self.0.ingress.instance],
        ).await?;
        Ok(())
    }

    pub(super) async fn reconcile_ingress_loop(self) {
        let mut interval = tokio::time::interval(Duration::from_secs(2));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = interval.tick() => {}
                _ = self.0.ingress.routes_changed.notified() => {}
            }
            match self.resolve_ingress().await {
                Ok(desired) => {
                    self.0.ingress.reconcile(desired).await;
                    if let Err(error) = self.record_ingress_targets().await {
                        eprintln!("cluster ingress targets: {error:#}");
                    }
                }
                Err(error) => eprintln!("cluster ingress reconciliation: {error:#}"),
            }
        }
    }

    async fn record_ingress_targets(&self) -> Result<()> {
        let targets = {
            let listeners = self.0.ingress.listeners.lock().await;
            let mut targets = BTreeMap::new();
            for listener in listeners.running.values().filter(|l| !l.task.is_finished()) {
                for entry in &listener.desired {
                    if matches!(entry.rule.target, Target::ServiceGroup { .. }) {
                        targets.insert(entry.rule.name.clone(),
                            entry.targets.iter().map(|target| target.vm.clone()).collect::<Vec<_>>());
                    }
                }
            }
            targets
        };
        let slot = self.db().await?;
        slot.as_ref().unwrap().execute(
            "INSERT INTO remu_cluster_ingress_targets(cluster,controller,targets) VALUES($1,$2,$3)
             ON CONFLICT(cluster,controller) DO UPDATE SET targets=EXCLUDED.targets,observed_at=clock_timestamp()",
            &[&self.0.name,&self.0.ingress.instance,&serde_json::to_value(targets)?],
        ).await?;
        Ok(())
    }

    pub(super) async fn publish_ingress_load(self) {
        let mut interval = tokio::time::interval(Duration::from_secs(2));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut reporting = false;
        let mut starts = JoinSet::new();
        loop {
            tokio::select! {
                _ = interval.tick() => {}
                _ = self.0.ingress.demand.notified() => {}
                Some(result) = starts.join_next() => {
                    if let Err(error) = result {
                        eprintln!("cluster ingress activation: {error}");
                    }
                    continue;
                }
            }
            let mut wake = Vec::new();
            let load = self.0.ingress.load(&mut wake);
            if !reporting && load.is_empty() {
                continue;
            }
            if let Err(error) = self.record_ingress_load(&load).await {
                eprintln!("cluster ingress load: {error:#}");
                continue;
            }
            reporting = !load.is_empty();
            // Publish demand before claiming the group so that every controller
            // sees the pending requests in the usual autoscaling calculation.
            for name in wake {
                let controller = self.clone();
                starts.spawn(async move {
                    if let Err(error) = controller.activate_group(&name).await {
                        eprintln!("cluster ingress activation {name}: {error:#}");
                    }
                });
            }
        }
    }

    pub(super) async fn listen_for_ingress_changes(self) {
        loop {
            if let Err(error) = self.listen_for_routes().await {
                eprintln!("cluster ingress notifications: {error:#}");
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    // LISTEN needs its own connection. Reconcile once after subscribing
    // to cover changes during startup or a database reconnect.
    async fn listen_for_routes(&self) -> Result<()> {
        let (client, mut connection) = tokio::time::timeout(
            Duration::from_secs(5),
            self.0.database.connect(tokio_postgres::NoTls),
        ).await??;
        let mut listen = std::pin::pin!(client.batch_execute("LISTEN remu_ingress"));
        loop {
            tokio::select! {
                result = &mut listen => {
                    result?;
                    break;
                }
                message = futures_util::future::poll_fn(|cx| connection.poll_message(cx)) => {
                    message.context("ingress notification connection closed")??;
                }
            }
        }
        self.0.ingress.routes_changed.notify_one();
        while let Some(message) = futures_util::future::poll_fn(|cx| connection.poll_message(cx)).await {
            if let tokio_postgres::AsyncMessage::Notification(event) = message?
                && event.payload() == self.0.name
            {
                self.0.ingress.routes_changed.notify_one();
            }
        }
        Ok(())
    }

    async fn record_ingress_load(&self, load: &HashMap<String, GroupLoad>) -> Result<()> {
        let slot = self.db().await?;
        let client = slot.as_ref().unwrap();
        client
            .execute(
                "DELETE FROM remu_cluster_ingress_load WHERE cluster=$1 AND
             (observed_at < clock_timestamp()-interval '15 seconds' OR (controller=$2 AND $3))",
                &[&self.0.name, &self.0.ingress.instance, &load.is_empty()],
            )
            .await?;
        if !load.is_empty() {
            client.execute(
                "INSERT INTO remu_cluster_ingress_load(cluster,controller,groups) VALUES($1,$2,$3)
                 ON CONFLICT(cluster,controller) DO UPDATE
                 SET groups=EXCLUDED.groups,observed_at=clock_timestamp()",
                &[&self.0.name, &self.0.ingress.instance, &serde_json::to_value(load)?],
            ).await?;
        }
        Ok(())
    }

    async fn resolve_ingress(&self) -> Result<BTreeMap<u16, Vec<Resolved>>> {
        let mut slot = self.db().await?;
        let client = slot
            .as_mut()
            .unwrap()
            .build_transaction()
            .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
            .read_only(true)
            .start()
            .await?;
        let rows = client.query(
            "SELECT i.config,c.certificate_pem,c.private_key_pem,
                    COALESCE((g.config#>>'{autoscale,request_timeout_secs}')::integer,120)
             FROM remu_cluster_ingress i
             LEFT JOIN remu_cluster_ingress_certificate c
                 ON c.cluster=i.cluster AND c.name=i.certificate
             LEFT JOIN remu_cluster_service_group g ON g.cluster=i.cluster
                 AND i.config#>>'{target,type}'='service_group' AND g.name=i.config#>>'{target,name}'
             WHERE i.cluster=$1 ORDER BY i.name",
            &[&self.0.name],
        ).await?;
        if rows.is_empty() {
            client.commit().await?;
            return Ok(BTreeMap::new());
        }
        let mut backends = HashMap::<String, Vec<Backend>>::new();
        for row in client.query(
            "SELECT i.name,v.id,n.url,n.token,n.sample->>'instance',
                    COALESCE((i.config#>>'{target,port}')::integer,(g.config->>'guest_port')::integer)
             FROM remu_cluster_ingress i
             LEFT JOIN remu_cluster_service_group g ON g.cluster=i.cluster AND NOT g.deleting
                 AND i.config#>>'{target,type}'='service_group' AND g.name=i.config#>>'{target,name}'
             LEFT JOIN remu_cluster_service_member m
                 ON m.cluster=g.cluster AND m.group_name=g.name AND m.ready AND NOT m.draining
             JOIN remu_cluster_vm v ON v.cluster=i.cluster
                 AND v.id=COALESCE(i.config#>>'{target,id}',m.vm_id)
             JOIN remu_cluster_node n ON n.cluster=v.cluster AND n.name=v.node
             WHERE i.cluster=$1 AND v.observed AND v.desired='running' AND v.guest->>'state'='running'
                 AND v.guest->>'lan' IS NOT NULL AND n.sample->>'instance'=v.instance
                 AND n.observed_at>clock_timestamp()-interval '15 seconds'
             ORDER BY i.name,v.id",
            &[&self.0.name],
        ).await? {
            let port = u16::try_from(row.get::<_, i32>(5))?;
            backends.entry(row.get(0)).or_default().push(Backend {
                vm: row.get(1),
                port,
                url: row.get(2),
                token: row.get(3),
                instance: row.get(4),
            });
        }
        client.commit().await?;
        let mut certificates = HashMap::<String, Arc<Certificate>>::new();
        let mut desired = BTreeMap::<u16, Vec<Resolved>>::new();
        for row in rows {
            let rule: Rule = serde_json::from_value(row.get::<_, Value>(0))?;
            let cert = rule.certificate.as_ref().map(|name| {
                certificates
                    .entry(name.clone())
                    .or_insert_with(|| {
                        Arc::new(Certificate {
                            pem: row.get(1),
                            key: row.get(2),
                        })
                    })
                    .clone()
            });
            let targets = backends.remove(&rule.name).unwrap_or_default();
            let wait = Duration::from_secs(row.get::<_, i32>(3).max(1) as u64);
            desired
                .entry(rule.external_port)
                .or_default()
                .push(Resolved {
                    rule,
                    cert,
                    targets,
                    wait,
                });
        }
        Ok(desired)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cold_requests_wake_once_and_preserve_pending_count() -> Result<()> {
        let ingress = Ingress::new(Ipv4Addr::LOCALHOST.into())?;
        let group = Arc::new(GroupTraffic {
            traffic: StdMutex::default(),
            demand: ingress.demand.clone(),
        });
        ingress.groups.lock().unwrap().insert("app".into(), group.clone());
        let warm = group.request(false);
        drop(warm);
        let first = group.request(true);
        let second = group.request(true);
        tokio::time::timeout(Duration::from_millis(100), ingress.demand.notified()).await?;
        let mut wake = Vec::new();
        let load = ingress.load(&mut wake);
        assert_eq!(wake, ["app"]);
        assert_eq!(load["app"].pending, 2);
        wake.clear();
        ingress.load(&mut wake);
        assert!(wake.is_empty());
        drop((first, second));
        let cancelled = group.request(true);
        drop(cancelled);
        assert_eq!(ingress.load(&mut wake)["app"].pending, 0);
        assert!(wake.is_empty());
        Ok(())
    }
}
