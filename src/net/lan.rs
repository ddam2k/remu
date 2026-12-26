mod router;

use super::{
    QUEUE,
    dhcp::Dhcp,
    ipv4::{arp_reply, arp_target, be16, ip, udp_frame},
    nat::Nat,
};
use crate::{
    api::{LanAttachment, LanLease},
    wake::{Wake, readable},
};
use anyhow::{Context, Result, bail, ensure};
use router::Routers;
use std::{
    collections::{HashMap, VecDeque},
    fs::File,
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddrV4, TcpListener, UdpSocket},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

const DEFAULT_CIDR: &str = "10.42.0.0/24";
const SERVER_MAC: [u8; 6] = [0x02, 0xff, 0, 0, 0, 1];
const MAX_UDP_FORWARD_FLOWS: usize = 4096;
#[derive(Default)]
struct FrameQueue {
    packets: VecDeque<Arc<[u8]>>,
    wake: Option<Arc<Wake>>,
}
type Frames = Mutex<FrameQueue>;

#[derive(Clone, Copy, Eq, PartialEq)]
struct Subnet {
    network: u32,
    prefix: u32,
    mask: u32,
}

impl Subnet {
    fn parse(cidr: &str) -> Result<Self> {
        let (address, prefix) = cidr.split_once('/').context("expected an IPv4 CIDR")?;
        let address: Ipv4Addr = address.parse().context("invalid LAN network address")?;
        let prefix: u32 = prefix.parse().context("invalid LAN prefix length")?;
        ensure!((1..=30).contains(&prefix), "LAN prefix must be 1–30");
        let mask = u32::MAX << (32 - prefix);
        let network = u32::from(address);
        ensure!(
            network & mask == network,
            "LAN CIDR must start at the network address"
        );
        let broadcast = Ipv4Addr::from(network | !mask);
        ensure!(
            address.octets()[0] != 0
                && broadcast.octets()[0] < 224
                && !(address.octets()[0] <= 127 && broadcast.octets()[0] >= 127),
            "LAN CIDR must use unicast addresses"
        );
        Ok(Self {
            network,
            prefix,
            mask,
        })
    }

    fn server(self) -> Ipv4Addr {
        Ipv4Addr::from(self.network + 1)
    }

    fn first(self) -> u32 {
        self.network + 2
    }

    fn end(self) -> u32 {
        self.network | !self.mask
    }

    fn cidr(self) -> String {
        format!("{}/{}", Ipv4Addr::from(self.network), self.prefix)
    }

    fn overlaps(self, other: Self) -> bool {
        self.network <= other.end() && other.network <= self.end()
    }
}

pub(crate) fn network_range(cidr: &str) -> Result<(Ipv4Addr, Ipv4Addr, Ipv4Addr)> {
    let subnet = Subnet::parse(cidr)?;
    Ok((
        subnet.server(),
        Ipv4Addr::from(subnet.first()),
        Ipv4Addr::from(subnet.end()),
    ))
}

pub(super) fn validate(name: &str, cidr: &str) -> Result<()> {
    ensure!(
        (1..=48).contains(&name.len())
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
        "LAN name must contain 1–48 ASCII letters, digits, hyphens or underscores"
    );
    if !cidr.is_empty() {
        Subnet::parse(cidr)?;
    }
    Ok(())
}

#[derive(Default)]
pub(crate) struct Lans {
    segments: Mutex<HashMap<String, Arc<Segment>>>,
    routers: Arc<RwLock<Routers>>,
    uplinks: Mutex<HashMap<String, Uplink>>,
    forward_stats: Arc<Mutex<HashMap<String, ForwardLoad>>>,
}

struct Uplink {
    stop: Arc<AtomicBool>,
    wake: Arc<Wake>,
    worker: Option<thread::JoinHandle<()>>,
    commands: mpsc::Sender<ForwardCommand>,
}

#[derive(Clone, Debug)]
pub(crate) struct ForwardRule {
    pub name: String,
    pub protocol: String,
    pub bind: SocketAddrV4,
    pub targets: Vec<SocketAddrV4>,
    pub request_timeout_secs: u32,
}

#[derive(Clone, Debug, Default, serde::Deserialize, serde::Serialize)]
pub(crate) struct ForwardLoad {
    pub name: String,
    pub recent_connections: u32,
    pub pending_connections: u32,
    pub sessions: Vec<ForwardBackendLoad>,
}

#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
pub(crate) struct ForwardBackendLoad {
    pub ip: Ipv4Addr,
    pub connections: u32,
}

enum ForwardCommand {
    Upsert(ForwardRule, mpsc::Sender<Result<()>>),
    Delete(String, mpsc::Sender<Result<()>>),
}

struct ForwardListener {
    rule: ForwardRule,
    listener: TcpListener,
    recent: VecDeque<Instant>,
    pending: VecDeque<PendingForward>,
}

struct UdpForwardListener {
    rule: ForwardRule,
    socket: UdpSocket,
}

struct UdpForwardFlow {
    ingress: [u8; 6],
    rule: Option<String>,
    original_remote: SocketAddrV4,
    last: Instant,
}

fn udp_packet(frame: &[u8]) -> Option<(SocketAddrV4, SocketAddrV4, &[u8])> {
    if frame.len() < 42
        || frame[12..14] != [8, 0]
        || frame[14] != 0x45
        || frame[23] != 17
        || be16(frame, 20) & 0x3fff != 0
    {
        return None;
    }
    let total = usize::from(be16(frame, 16));
    let udp_len = usize::from(be16(frame, 38));
    if total < 28 || 14 + total > frame.len() || udp_len < 8 || udp_len > total - 20 {
        return None;
    }
    let source = SocketAddrV4::new(ip(&frame[26..30]), be16(frame, 34));
    let dest = SocketAddrV4::new(ip(&frame[30..34]), be16(frame, 36));
    Some((source, dest, &frame[42..34 + udp_len]))
}

fn deliver_udp_response(
    frame: &[u8],
    local_ingress_mac: [u8; 6],
    flows: &mut HashMap<ForwardFlow, UdpForwardFlow>,
    listeners: &HashMap<String, UdpForwardListener>,
) -> bool {
    if frame.get(..6) != Some(&local_ingress_mac) {
        return false;
    }
    let Some((guest, remote, payload)) = udp_packet(frame) else {
        return false;
    };
    let Some(flow) = flows.get_mut(&ForwardFlow { guest, remote }) else {
        return false;
    };
    flow.last = Instant::now();
    if let Some(socket) = flow.rule.as_ref().and_then(|name| listeners.get(name)) {
        let _ = socket.socket.send_to(payload, remote);
    }
    true
}

struct PendingForward {
    stream: std::net::TcpStream,
    remote: SocketAddrV4,
    since: Instant,
}

impl ForwardListener {
    fn bind(rule: ForwardRule) -> std::io::Result<Self> {
        let listener = TcpListener::bind(rule.bind)?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            rule,
            listener,
            recent: VecDeque::new(),
            pending: VecDeque::new(),
        })
    }
}

impl UdpForwardListener {
    fn bind(rule: ForwardRule) -> std::io::Result<Self> {
        let socket = UdpSocket::bind(rule.bind)?;
        socket.set_nonblocking(true)?;
        Ok(Self { rule, socket })
    }
}

#[derive(Clone, Copy, Hash, Eq, PartialEq)]
struct ForwardFlow {
    guest: SocketAddrV4,
    remote: SocketAddrV4,
}

impl Drop for Uplink {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.wake.notify();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Lans {
    pub(crate) fn disconnect_uplink(&self, name: &str) -> Result<()> {
        let mut uplinks = self.uplinks.lock().unwrap();
        let mut segments = self.segments.lock().unwrap();
        if let Some(segment) = segments.get(name) {
            ensure!(
                segment.switch.lock().unwrap().ports.is_empty(),
                "LAN has attached VM ports"
            );
        }
        let uplink = uplinks.remove(name);
        segments.remove(name);
        drop(segments);
        drop(uplinks);
        drop(uplink);
        Ok(())
    }

    pub(crate) fn connect_uplink(
        &self,
        name: &str,
        cidr: &str,
        nat: bool,
        gateway_owner: bool,
        local: Ipv4Addr,
        mut tap: File,
    ) -> Result<()> {
        ensure!(!gateway_owner || nat, "NAT owner requires NAT on the LAN");
        let subnet = Subnet::parse(cidr)?;
        let mut uplinks = self.uplinks.lock().unwrap();
        let mut segments = self.segments.lock().unwrap();
        let segment = segments
            .entry(name.to_owned())
            .or_insert_with(|| Arc::new(Segment::new(subnet, nat)))
            .clone();
        ensure!(
            segment.subnet == subnet && segment.nat == nat,
            "LAN {name} configuration differs from cluster network"
        );
        if uplinks.contains_key(name) {
            segment
                .gateway_owner
                .store(gateway_owner, Ordering::Release);
            uplinks[name].wake.notify();
            return Ok(());
        }
        ensure!(
            segment.switch.lock().unwrap().ports.is_empty(),
            "LAN {name} already has local VM ports; cannot join it to a cluster"
        );
        segment.shared_nat.store(true, Ordering::Release);
        segment
            .gateway_owner
            .store(gateway_owner, Ordering::Release);
        let wake = Arc::new(Wake::new()?);
        let worker_wake = wake.clone();
        let queue = Arc::new(Mutex::new(FrameQueue {
            wake: Some(wake.clone()),
            ..Default::default()
        }));
        segment.gateway_in.lock().unwrap().wake = Some(wake.clone());
        segment.switch.lock().unwrap().uplink = Some(queue.clone());
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let worker_name = name.to_owned();
        let local_ingress_mac = ingress_mac(local);
        let routers = self.routers.clone();
        let forward_stats = self.forward_stats.clone();
        let (commands, requests) = mpsc::channel();
        let worker = thread::Builder::new()
            .name(format!("remu-uplink-{name}"))
            .spawn(move || {
                let mut frame = [0u8; super::MAX + 1];
                let mut sessions: HashMap<Ipv4Addr, (Nat, Instant)> = HashMap::new();
                let mut replies = VecDeque::new();
                let mut forward_replies = VecDeque::new();
                let mut listeners: HashMap<String, ForwardListener> = HashMap::new();
                let mut udp_listeners: HashMap<String, UdpForwardListener> = HashMap::new();
                let mut udp_flows: HashMap<ForwardFlow, UdpForwardFlow> = HashMap::new();
                let mut ingress_nats: HashMap<Ipv4Addr, Nat> = HashMap::new();
                let mut flows: HashMap<ForwardFlow, ([u8; 6], Instant)> = HashMap::new();
                let mut last_gc = Instant::now();
                let mut last_stats = Instant::now();
                let mut descriptors = Vec::new();
                while !worker_stop.load(Ordering::Acquire) {
                    let mut worked = false;
                    let owner = segment.gateway_owner.load(Ordering::Acquire);
                    if !owner {
                        sessions.clear();
                        flows.clear();
                    }
                    while let Ok(command) = requests.try_recv() {
                        match command {
                            ForwardCommand::Upsert(rule, reply) => {
                                let result = if rule.protocol == "udp" {
                                    if let Some(current) = udp_listeners.get_mut(&rule.name)
                                        && current.rule.bind == rule.bind
                                    {
                                        current.rule = rule;
                                        Ok(())
                                    } else {
                                        let old = udp_listeners.remove(&rule.name).map(|old| {
                                            drop(old.socket);
                                            old.rule
                                        });
                                        match UdpForwardListener::bind(rule.clone()) {
                                            Ok(listener) => {
                                                listeners.remove(&rule.name);
                                                forward_stats.lock().unwrap().remove(&rule.name);
                                                udp_listeners.insert(rule.name.clone(), listener);
                                                Ok(())
                                            }
                                            Err(error) => {
                                                if let Some(old) = old
                                                    && let Ok(listener) =
                                                        UdpForwardListener::bind(old)
                                                {
                                                    udp_listeners.insert(
                                                        listener.rule.name.clone(),
                                                        listener,
                                                    );
                                                }
                                                Err(error.into())
                                            }
                                        }
                                    }
                                } else if listeners
                                    .get(&rule.name)
                                    .is_some_and(|current| current.rule.bind == rule.bind)
                                {
                                    let name = rule.name.clone();
                                    listeners.get_mut(&name).unwrap().rule = rule;
                                    Ok(())
                                } else {
                                    let old = listeners.remove(&rule.name).map(|current| {
                                        let ForwardListener {
                                            rule,
                                            listener,
                                            recent,
                                            pending,
                                        } = current;
                                        drop(listener);
                                        (rule, recent, pending)
                                    });
                                    match ForwardListener::bind(rule.clone()) {
                                        Ok(mut listener) => {
                                            if let Some((_, recent, pending)) = old {
                                                listener.recent = recent;
                                                listener.pending = pending;
                                            }
                                            listeners.insert(rule.name.clone(), listener);
                                            Ok(())
                                        }
                                        Err(error) => {
                                            if let Some((old_rule, recent, pending)) = old {
                                                if let Ok(mut listener) =
                                                    ForwardListener::bind(old_rule.clone())
                                                {
                                                    listener.recent = recent;
                                                    listener.pending = pending;
                                                    listeners.insert(old_rule.name, listener);
                                                }
                                            }
                                            Err(error.into())
                                        }
                                    }
                                };
                                let _ = reply.send(result);
                            }
                            ForwardCommand::Delete(name, reply) => {
                                listeners.remove(&name);
                                udp_listeners.remove(&name);
                                udp_flows
                                    .retain(|_, flow| flow.rule.as_deref() != Some(name.as_str()));
                                forward_stats.lock().unwrap().remove(&name);
                                let _ = reply.send(Ok(()));
                            }
                        }
                        worked = true;
                    }
                    let mut accepted = Vec::new();
                    for listener in listeners.values_mut() {
                        let timeout = Duration::from_secs(u64::from(
                            listener.rule.request_timeout_secs.max(1),
                        ));
                        while listener
                            .pending
                            .front()
                            .is_some_and(|pending| pending.since.elapsed() >= timeout)
                        {
                            listener.pending.pop_front();
                        }
                        if !listener.rule.targets.is_empty() {
                            for _ in 0..8 {
                                let Some(pending) = listener.pending.pop_front() else {
                                    break;
                                };
                                accepted.push((
                                    pending.stream,
                                    pending.remote,
                                    listener.rule.targets.clone(),
                                ));
                            }
                        }
                        for _ in 0..8 {
                            let Ok((stream, std::net::SocketAddr::V4(remote))) =
                                listener.listener.accept()
                            else {
                                break;
                            };
                            worked = true;
                            if remote.ip().is_loopback() {
                                continue;
                            }
                            listener.recent.push_back(Instant::now());
                            if listener.rule.targets.is_empty() {
                                if listener.pending.len() < 256 {
                                    listener.pending.push_back(PendingForward {
                                        stream,
                                        remote,
                                        since: Instant::now(),
                                    });
                                }
                            } else {
                                accepted.push((stream, remote, listener.rule.targets.clone()));
                            }
                        }
                        while listener
                            .recent
                            .front()
                            .is_some_and(|time| time.elapsed() >= Duration::from_secs(10))
                        {
                            listener.recent.pop_front();
                        }
                    }
                    for (stream, remote, targets) in accepted {
                        let target = targets.iter().min_by_key(|target| {
                            ingress_nats.get(target.ip()).map_or(0, Nat::tcp_sessions)
                        });
                        let Some(&target) = target else { continue };
                        if !ingress_nats.contains_key(target.ip()) {
                            match Nat::new(
                                mac(*target.ip()),
                                local_ingress_mac,
                                segment.subnet.server(),
                                *target.ip(),
                                segment.subnet.prefix as u8,
                            ) {
                                Ok(nat) => {
                                    ingress_nats.insert(*target.ip(), nat);
                                }
                                Err(error) => {
                                    eprintln!("LAN {worker_name} forward NAT init: {error:#}");
                                    continue;
                                }
                            }
                        }
                        ingress_nats
                            .get_mut(target.ip())
                            .unwrap()
                            .accept_forward(stream, remote, target);
                    }
                    let mut datagrams = Vec::new();
                    let mut udp_buffer = [0u8; super::MAX - 42];
                    for listener in udp_listeners.values() {
                        let Some(&target) = listener.rule.targets.first() else {
                            continue;
                        };
                        for _ in 0..8 {
                            let Ok((size, std::net::SocketAddr::V4(remote))) =
                                listener.socket.recv_from(&mut udp_buffer)
                            else {
                                break;
                            };
                            worked = true;
                            if !remote.ip().is_loopback() {
                                datagrams.push((
                                    listener.rule.name.clone(),
                                    remote,
                                    target,
                                    udp_buffer[..size].to_vec(),
                                ));
                            }
                        }
                    }
                    for (name, remote, target, payload) in datagrams {
                        if udp_flows.len() >= MAX_UDP_FORWARD_FLOWS
                            && !udp_flows.contains_key(&ForwardFlow {
                                guest: target,
                                remote,
                            })
                        {
                            continue;
                        }
                        udp_flows.insert(
                            ForwardFlow {
                                guest: target,
                                remote,
                            },
                            UdpForwardFlow {
                                ingress: local_ingress_mac,
                                rule: Some(name),
                                original_remote: remote,
                                last: Instant::now(),
                            },
                        );
                        let packet =
                            udp_frame(SERVER_MAC, local_ingress_mac, remote, target, &payload);
                        if owner {
                            segment.route_udp_forward(
                                &packet,
                                local_ingress_mac,
                                &mut udp_flows,
                                &udp_listeners,
                                &queue,
                            );
                        } else {
                            enqueue(&queue, packet.into());
                        }
                    }
                    for _ in 0..64 {
                        let next = segment.gateway_in.lock().unwrap().packets.pop_front();
                        let Some(next) = next else { break };
                        if owner {
                            if !segment.route_udp_forward(
                                &next,
                                local_ingress_mac,
                                &mut udp_flows,
                                &udp_listeners,
                                &queue,
                            ) && !segment.route_forward(
                                &next,
                                local_ingress_mac,
                                &mut flows,
                                &mut ingress_nats,
                                &mut forward_replies,
                                &queue,
                            ) {
                                segment.nat_frame(&worker_name, &next, &mut sessions, &mut replies);
                            }
                        }
                        worked = true;
                    }
                    for _ in 0..64 {
                        match tap.read(&mut frame) {
                            Ok(n) if (14..=super::MAX).contains(&n) => {
                                let incoming = &frame[..n];
                                if deliver_udp_response(
                                    incoming,
                                    local_ingress_mac,
                                    &mut udp_flows,
                                    &udp_listeners,
                                ) {
                                } else if incoming.get(..6) == Some(&local_ingress_mac)
                                    && let Some(packet) =
                                        super::virtual_tcp::TcpPacket::from_frame(incoming)
                                {
                                    if let Some(nat) = ingress_nats.get_mut(packet.source.ip()) {
                                        nat.ingress(incoming, &mut forward_replies);
                                    }
                                } else if routers
                                    .read()
                                    .unwrap()
                                    .forward_remote(&worker_name, incoming)
                                {
                                } else if !(owner
                                    && (segment.route_udp_forward(
                                        incoming,
                                        local_ingress_mac,
                                        &mut udp_flows,
                                        &udp_listeners,
                                        &queue,
                                    ) || segment.route_forward(
                                        incoming,
                                        local_ingress_mac,
                                        &mut flows,
                                        &mut ingress_nats,
                                        &mut forward_replies,
                                        &queue,
                                    ) || segment.nat_frame(
                                        &worker_name,
                                        incoming,
                                        &mut sessions,
                                        &mut replies,
                                    )))
                                {
                                    segment.inject(&frame[..n]);
                                }
                                worked = true;
                            }
                            _ => break,
                        }
                    }
                    if owner {
                        for (nat, _) in sessions.values_mut() {
                            nat.poll(&mut replies);
                        }
                        sessions.retain(|_, (nat, last)| {
                            nat.active() || last.elapsed() < Duration::from_secs(60)
                        });
                    }
                    for nat in ingress_nats.values_mut() {
                        nat.poll(&mut forward_replies);
                    }
                    while let Some(mut reply) = forward_replies.pop_front() {
                        reply[..6].copy_from_slice(&SERVER_MAC);
                        if owner {
                            segment.route_forward(
                                &reply,
                                local_ingress_mac,
                                &mut flows,
                                &mut ingress_nats,
                                &mut forward_replies,
                                &queue,
                            );
                        } else {
                            enqueue(&queue, reply.into());
                        }
                        worked = true;
                    }
                    ingress_nats.retain(|_, nat| nat.active());
                    if last_stats.elapsed() >= Duration::from_secs(1) {
                        let sessions: Vec<_> = ingress_nats
                            .iter()
                            .map(|(ip, nat)| ForwardBackendLoad {
                                ip: *ip,
                                connections: nat.tcp_sessions() as u32,
                            })
                            .collect();
                        let mut stats = forward_stats.lock().unwrap();
                        for listener in listeners.values() {
                            stats.insert(
                                listener.rule.name.clone(),
                                ForwardLoad {
                                    name: listener.rule.name.clone(),
                                    recent_connections: listener.recent.len() as u32,
                                    pending_connections: listener.pending.len() as u32,
                                    sessions: sessions.clone(),
                                },
                            );
                        }
                        last_stats = Instant::now();
                    }
                    if last_gc.elapsed() >= Duration::from_secs(5) {
                        flows.retain(|_, (_, last)| last.elapsed() < Duration::from_secs(180));
                        udp_flows.retain(|_, flow| flow.last.elapsed() < Duration::from_secs(60));
                        last_gc = Instant::now();
                    }
                    while let Some(reply) = replies.pop_front() {
                        if !segment.inject(&reply) {
                            enqueue(&queue, reply.into());
                        }
                        worked = true;
                    }
                    for _ in 0..64 {
                        let next = queue.lock().unwrap().packets.pop_front();
                        let Some(next) = next else { break };
                        if let Err(error) = tap.write_all(&next) {
                            eprintln!("LAN {worker_name} TAP write: {error}");
                            break;
                        }
                        worked = true;
                    }
                    if !worked {
                        descriptors.push(readable(&tap));
                        descriptors.extend(
                            listeners.values().map(|listener| readable(&listener.listener)),
                        );
                        descriptors.extend(
                            udp_listeners.values().map(|listener| readable(&listener.socket)),
                        );
                        let mut timeout =
                            Duration::from_secs(1).saturating_sub(last_stats.elapsed());
                        for nat in sessions
                            .values_mut()
                            .map(|(nat, _)| nat)
                            .chain(ingress_nats.values_mut())
                        {
                            if let Some(delay) = nat.poll_timeout(&mut descriptors) {
                                timeout = timeout.min(delay);
                            }
                        }
                        if let Err(error) = worker_wake.wait(&mut descriptors, Some(timeout)) {
                            eprintln!("LAN {worker_name} wait: {error}");
                            break;
                        }
                    }
                }
            })?;
        uplinks.insert(
            name.to_owned(),
            Uplink {
                stop,
                wake,
                worker: Some(worker),
                commands,
            },
        );
        Ok(())
    }

    pub(crate) fn set_gateway_owner(&self, name: &str, owner: bool) -> Result<()> {
        let uplinks = self.uplinks.lock().unwrap();
        let segments = self.segments.lock().unwrap();
        let segment = segments.get(name).context("cluster LAN is not attached")?;
        ensure!(!owner || segment.nat, "NAT owner requires NAT on the LAN");
        segment.gateway_owner.store(owner, Ordering::Release);
        if let Some(uplink) = uplinks.get(name) {
            uplink.wake.notify();
        }
        Ok(())
    }

    pub(crate) fn upsert_forward(&self, lan: &str, rule: ForwardRule) -> Result<()> {
        let uplinks = self.uplinks.lock().unwrap();
        let uplink = uplinks.get(lan).context("forward LAN is not attached")?;
        let (reply, result) = mpsc::channel();
        uplink.commands.send(ForwardCommand::Upsert(rule, reply))?;
        uplink.wake.notify();
        result.recv_timeout(Duration::from_secs(5))??;
        Ok(())
    }

    pub(crate) fn delete_forward(&self, lan: &str, name: &str) -> Result<()> {
        let uplinks = self.uplinks.lock().unwrap();
        let uplink = uplinks.get(lan).context("forward LAN is not attached")?;
        let (reply, result) = mpsc::channel();
        uplink
            .commands
            .send(ForwardCommand::Delete(name.to_owned(), reply))?;
        uplink.wake.notify();
        result.recv_timeout(Duration::from_secs(5))??;
        Ok(())
    }

    pub(crate) fn forward_loads(&self) -> Vec<ForwardLoad> {
        let mut loads: Vec<_> = self
            .forward_stats
            .lock()
            .unwrap()
            .values()
            .cloned()
            .collect();
        loads.sort_by(|a, b| a.name.cmp(&b.name));
        loads
    }

    pub(crate) fn attach(
        &self,
        requested: &[LanAttachment],
        saved: &[LanLease],
    ) -> Result<Vec<Arc<Port>>> {
        let mut lans = self.segments.lock().unwrap();
        let mut segments: Vec<Arc<Segment>> = Vec::with_capacity(requested.len());
        for entry in requested {
            let wanted = (!entry.cidr.is_empty())
                .then(|| Subnet::parse(&entry.cidr))
                .transpose()?;
            let segment = if let Some(segment) = lans.get(&entry.name) {
                ensure!(
                    wanted.is_none_or(|wanted| wanted == segment.subnet),
                    "LAN {} already uses {}",
                    entry.name,
                    segment.subnet.cidr()
                );
                ensure!(
                    entry.nat == segment.nat,
                    "LAN {} already has NAT={} configured",
                    entry.name,
                    segment.nat
                );
                segment.clone()
            } else {
                let subnet = wanted.unwrap_or_else(|| Subnet::parse(DEFAULT_CIDR).unwrap());
                Arc::new(Segment::new(subnet, entry.nat))
            };
            ensure!(
                !segments
                    .iter()
                    .any(|other| other.subnet.overlaps(segment.subnet)),
                "LAN {} ({}) overlaps another LAN attached to this VM",
                entry.name,
                segment.subnet.cidr()
            );
            segments.push(segment);
        }
        let mut ports = Vec::with_capacity(requested.len());
        let routers = self.routers.read().unwrap();
        for (i, (entry, segment)) in requested.iter().zip(&segments).enumerate() {
            ports.push(segment.attach(
                &entry.name,
                saved.get(i).map(|lease| lease.address),
                saved.get(i).and_then(|lease| lease.mtu),
                &routers.reserved_ips(&entry.name),
                self.routers.clone(),
            )?);
        }
        // Publish new LANs only after all addresses have been reserved.
        for (entry, segment) in requested.iter().zip(segments) {
            lans.entry(entry.name.clone()).or_insert(segment);
        }
        Ok(ports)
    }
}

struct Segment {
    subnet: Subnet,
    nat: bool,
    shared_nat: AtomicBool,
    gateway_owner: AtomicBool,
    gateway_in: Frames,
    switch: Mutex<Switch>,
}

struct Switch {
    next: u32,
    ports: HashMap<[u8; 6], Arc<Frames>>,
    uplink: Option<Arc<Frames>>,
}

impl Segment {
    fn route_udp_forward(
        &self,
        frame: &[u8],
        local_ingress_mac: [u8; 6],
        flows: &mut HashMap<ForwardFlow, UdpForwardFlow>,
        listeners: &HashMap<String, UdpForwardListener>,
        uplink: &Frames,
    ) -> bool {
        if frame.get(..6) != Some(&SERVER_MAC) {
            return false;
        }
        let Some((source, dest, payload)) = udp_packet(frame) else {
            return false;
        };
        let source_mac: [u8; 6] = frame[6..12].try_into().unwrap();
        let guest_range = self.subnet.first()..self.subnet.end();
        if source_mac[..2] == [0x02, 0xfd]
            && guest_range.contains(&u32::from(*dest.ip()))
            && !guest_range.contains(&u32::from(*source.ip()))
        {
            let translated = flows.iter().find_map(|(key, flow)| {
                (key.guest == dest && flow.ingress == source_mac && flow.original_remote == source)
                    .then_some(key.remote.port())
            });
            let translated = translated.or_else(|| {
                if flows.len() >= MAX_UDP_FORWARD_FLOWS {
                    return None;
                }
                std::iter::once(source.port())
                    .chain(49152..=65535)
                    .find(|port| {
                        !flows.contains_key(&ForwardFlow {
                            guest: dest,
                            remote: SocketAddrV4::new(*source.ip(), *port),
                        })
                    })
            });
            let Some(translated_port) = translated else {
                return true;
            };
            let flow = flows
                .entry(ForwardFlow {
                    guest: dest,
                    remote: SocketAddrV4::new(*source.ip(), translated_port),
                })
                .or_insert_with(|| UdpForwardFlow {
                    ingress: source_mac,
                    rule: None,
                    original_remote: source,
                    last: Instant::now(),
                });
            flow.last = Instant::now();
            let mut forwarded = frame.to_vec();
            forwarded[..6].copy_from_slice(&mac(*dest.ip()));
            forwarded[34..36].copy_from_slice(&translated_port.to_be_bytes());
            forwarded[40..42].fill(0);
            if !self.inject(&forwarded) {
                forwarded[6] = 0x02;
                forwarded[7] = 0xfe;
                enqueue(uplink, forwarded.into());
            }
            return true;
        }
        if source_mac == mac(*source.ip())
            && guest_range.contains(&u32::from(*source.ip()))
            && let Some(flow) = flows.get_mut(&ForwardFlow {
                guest: source,
                remote: dest,
            })
        {
            flow.last = Instant::now();
            if flow.ingress == local_ingress_mac {
                if let Some(socket) = flow.rule.as_ref().and_then(|name| listeners.get(name)) {
                    let _ = socket.socket.send_to(payload, flow.original_remote);
                }
            } else {
                let mut forwarded = frame.to_vec();
                forwarded[..6].copy_from_slice(&flow.ingress);
                forwarded[6] = 0x02;
                forwarded[7] = 0xfe;
                forwarded[36..38].copy_from_slice(&flow.original_remote.port().to_be_bytes());
                forwarded[40..42].fill(0);
                enqueue(uplink, forwarded.into());
            }
            return true;
        }
        false
    }

    fn route_forward(
        &self,
        frame: &[u8],
        local_ingress_mac: [u8; 6],
        flows: &mut HashMap<ForwardFlow, ([u8; 6], Instant)>,
        ingress_nats: &mut HashMap<Ipv4Addr, Nat>,
        replies: &mut VecDeque<Vec<u8>>,
        uplink: &Frames,
    ) -> bool {
        if frame.get(..6) != Some(&SERVER_MAC) {
            return false;
        }
        let Some(packet) = super::virtual_tcp::TcpPacket::from_frame(frame) else {
            return false;
        };
        let source: [u8; 6] = frame[6..12].try_into().unwrap();
        let guest_range = self.subnet.first()..self.subnet.end();
        if source[..2] == [0x02, 0xfd]
            && guest_range.contains(&u32::from(*packet.destination.ip()))
            && !guest_range.contains(&u32::from(*packet.source.ip()))
        {
            flows.insert(
                ForwardFlow {
                    guest: packet.destination,
                    remote: packet.source,
                },
                (source, Instant::now()),
            );
            let mut forwarded = frame.to_vec();
            forwarded[..6].copy_from_slice(&mac(*packet.destination.ip()));
            if !self.inject(&forwarded) {
                forwarded[6] = 0x02;
                forwarded[7] = 0xfe;
                enqueue(uplink, forwarded.into());
            }
            return true;
        }
        if source == mac(*packet.source.ip())
            && guest_range.contains(&u32::from(*packet.source.ip()))
            && let Some((ingress, last)) = flows.get_mut(&ForwardFlow {
                guest: packet.source,
                remote: packet.destination,
            })
        {
            *last = Instant::now();
            if *ingress == local_ingress_mac {
                if let Some(nat) = ingress_nats.get_mut(packet.source.ip()) {
                    nat.ingress(frame, replies);
                }
            } else {
                let mut forwarded = frame.to_vec();
                forwarded[..6].copy_from_slice(ingress);
                forwarded[6] = 0x02;
                forwarded[7] = 0xfe;
                enqueue(uplink, forwarded.into());
            }
            return true;
        }
        false
    }

    fn inject(&self, frame: &[u8]) -> bool {
        let dest: [u8; 6] = frame[..6].try_into().unwrap();
        let source: [u8; 6] = frame[6..12].try_into().unwrap();
        let switch = self.switch.lock().unwrap();
        if dest[0] & 1 != 0 {
            let frame: Arc<[u8]> = frame.into();
            for (&peer, frames) in &switch.ports {
                if peer != source {
                    enqueue(frames, frame.clone());
                }
            }
            true
        } else if let Some(frames) = switch.ports.get(&dest) {
            enqueue(frames, frame.into());
            true
        } else {
            false
        }
    }

    fn nat_frame(
        &self,
        name: &str,
        frame: &[u8],
        sessions: &mut HashMap<Ipv4Addr, (Nat, Instant)>,
        replies: &mut VecDeque<Vec<u8>>,
    ) -> bool {
        if frame.get(..6) != Some(&SERVER_MAC)
            || frame.get(12..14) != Some(&[8, 0][..])
            || frame.get(14).is_none_or(|byte| byte >> 4 != 4)
        {
            return false;
        }
        let Some(source) = frame.get(26..30).map(ip) else {
            return true;
        };
        if !(self.subnet.first()..self.subnet.end()).contains(&u32::from(source))
            || frame.get(6..12) != Some(&mac(source)[..])
        {
            return true;
        }
        if !sessions.contains_key(&source) {
            match Nat::new(
                mac(source),
                SERVER_MAC,
                self.subnet.server(),
                source,
                self.subnet.prefix as u8,
            ) {
                Ok(nat) => {
                    sessions.insert(source, (nat, Instant::now()));
                }
                Err(error) => {
                    eprintln!("LAN {name} NAT initialization failed: {error:#}");
                    return true;
                }
            }
        }
        let (nat, last) = sessions.get_mut(&source).unwrap();
        *last = Instant::now();
        nat.ingress(frame, replies);
        true
    }

    fn new(subnet: Subnet, nat: bool) -> Self {
        Self {
            subnet,
            nat,
            shared_nat: AtomicBool::new(false),
            gateway_owner: AtomicBool::new(false),
            gateway_in: Frames::default(),
            switch: Mutex::new(Switch {
                next: subnet.first(),
                ports: HashMap::new(),
                uplink: None,
            }),
        }
    }

    fn attach(
        self: &Arc<Self>,
        name: &str,
        saved: Option<Ipv4Addr>,
        mtu: Option<u32>,
        reserved: &[Ipv4Addr],
        routers: Arc<RwLock<Routers>>,
    ) -> Result<Arc<Port>> {
        let mut switch = self.switch.lock().unwrap();
        let first = self.subnet.first();
        let end = self.subnet.end();
        let address = if let Some(address) = saved {
            ensure!(
                (first..end).contains(&u32::from(address)),
                "saved address is outside LAN {name}"
            );
            ensure!(
                !reserved.contains(&address) && !switch.ports.contains_key(&mac(address)),
                "address {address} is already in use on LAN {name}"
            );
            address
        } else {
            let reserved_in_pool = reserved
                .iter()
                .filter(|ip| (first..end).contains(&ip.to_bits()))
                .count();
            ensure!(
                switch.ports.len() + reserved_in_pool < (end - first) as usize,
                "LAN {name} has no free IPv4 addresses"
            );
            let Some(next) = (switch.next..end).chain(first..switch.next).find(|&next| {
                let ip = Ipv4Addr::from(next);
                !reserved.contains(&ip) && !switch.ports.contains_key(&mac(ip))
            }) else {
                bail!("LAN {name} has no free IPv4 addresses");
            };
            switch.next = if next + 1 == end { first } else { next + 1 };
            Ipv4Addr::from(next)
        };
        let frames = Arc::new(Frames::default());
        switch.ports.insert(mac(address), frames.clone());
        Ok(Arc::new(Port {
            segment: self.clone(),
            routers,
            lease: LanLease {
                name: name.into(),
                cidr: self.subnet.cidr(),
                address,
                nat: self.nat,
                mtu,
            },
            frames,
        }))
    }
}

pub(crate) struct Port {
    segment: Arc<Segment>,
    routers: Arc<RwLock<Routers>>,
    pub(crate) lease: LanLease,
    frames: Arc<Frames>,
}

impl Port {
    pub(super) fn set_waker(&self, wake: Arc<Wake>) {
        self.frames.lock().unwrap().wake = Some(wake);
    }

    pub(super) fn has_frames(&self) -> bool {
        !self.frames.lock().unwrap().packets.is_empty()
    }

    pub(crate) fn shared_nat(&self) -> bool {
        self.segment.shared_nat.load(Ordering::Acquire)
    }
    pub(crate) fn mac(&self) -> [u8; 6] {
        mac(self.lease.address)
    }

    pub(super) fn nat_gateway(&self) -> Option<([u8; 6], Ipv4Addr)> {
        self.lease
            .nat
            .then_some((SERVER_MAC, self.segment.subnet.server()))
    }

    pub(super) fn proxy_endpoint(&self) -> (Ipv4Addr, u8, [u8; 6]) {
        let subnet = self.segment.subnet;
        let address = subnet.server();
        let routers = self.routers.read().unwrap();
        let source = routers
            .interface(&self.lease.name)
            .filter(|interface| interface.gateway == address)
            .map_or(SERVER_MAC, |interface| interface.mac());
        (address, subnet.prefix as u8, source)
    }

    pub(super) fn send(&self, frame: &[u8]) -> bool {
        let source = self.mac();
        if frame[6..12] != source {
            return false;
        }
        let subnet = self.segment.subnet;
        let server = subnet.server();
        if let Some(target) = arp_target(frame)
            && let Some(sender) = self
                .routers
                .read()
                .unwrap()
                .interface(&self.lease.name)
                .filter(|interface| target == interface.gateway)
                .map(|interface| interface.mac())
                .or_else(|| (target == server).then_some(SERVER_MAC))
        {
            enqueue(&self.frames, arp_reply(frame, sender, target).into());
            return true;
        }
        if let Some(payload) = dhcp_payload(frame) {
            let dhcp = Dhcp {
                server,
                address: self.lease.address,
                mask: Ipv4Addr::from(subnet.mask),
                router: self.segment.nat.then_some(server),
                dns: self.segment.nat.then_some(server),
                mtu: self.lease.mtu.and_then(|mtu| u16::try_from(mtu).ok()),
            };
            let routers = self.routers.read().unwrap();
            let interface = routers.interface(&self.lease.name);
            let routes = interface.map_or(&[][..], |interface| interface.dhcp_routes.as_slice());
            let server_mac = interface
                .filter(|interface| interface.gateway == server)
                .map_or(SERVER_MAC, |interface| interface.mac());
            if let Some(reply) = dhcp.reply(payload, source, routes) {
                enqueue(
                    &self.frames,
                    udp_frame(
                        if reply.unicast.is_some() {
                            source
                        } else {
                            [255; 6]
                        },
                        server_mac,
                        SocketAddrV4::new(server, 67),
                        SocketAddrV4::new(reply.unicast.unwrap_or(Ipv4Addr::BROADCAST), 68),
                        &reply.data,
                    )
                    .into(),
                );
            }
            return true;
        }

        let dest: [u8; 6] = frame[..6].try_into().unwrap();
        if dest[..2] == router::GATEWAY_MAC_PREFIX {
            self.routers.read().unwrap().forward(&self.lease, frame);
            return true;
        }
        if dest == SERVER_MAC
            && frame[12..14] == [8, 0]
            && self.segment.shared_nat.load(Ordering::Acquire)
            && self.segment.gateway_owner.load(Ordering::Acquire)
        {
            enqueue(&self.segment.gateway_in, frame.into());
            return true;
        }
        let switch = self.segment.switch.lock().unwrap();
        if dest[0] & 1 != 0 {
            let frame: Arc<[u8]> = frame.into();
            for (&peer, frames) in &switch.ports {
                if peer != source {
                    enqueue(frames, frame.clone());
                }
            }
            if let Some(uplink) = &switch.uplink {
                enqueue(uplink, frame);
            }
        } else if dest != source
            && let Some(frames) = switch.ports.get(&dest)
        {
            enqueue(frames, frame.into());
        } else if dest != source
            && let Some(uplink) = &switch.uplink
        {
            enqueue(uplink, frame.into());
        }
        true
    }

    pub(super) fn receive(&self, out: &mut [u8]) -> Option<usize> {
        let frame = self.frames.lock().unwrap().packets.pop_front()?;
        let dest = out.get_mut(..frame.len())?;
        dest.copy_from_slice(&frame);
        Some(frame.len())
    }
}

impl Drop for Port {
    fn drop(&mut self) {
        self.segment
            .switch
            .lock()
            .unwrap()
            .ports
            .remove(&self.mac());
    }
}

pub(crate) fn mac(address: Ipv4Addr) -> [u8; 6] {
    let [a, b, c, d] = address.octets();
    [0x02, 0, a, b, c, d]
}

fn ingress_mac(address: Ipv4Addr) -> [u8; 6] {
    let [a, b, c, d] = address.octets();
    [0x02, 0xfd, a, b, c, d]
}

fn enqueue(frames: &Frames, frame: Arc<[u8]>) {
    let mut queue = frames.lock().unwrap();
    if queue.packets.len() < QUEUE {
        let first = queue.packets.is_empty();
        queue.packets.push_back(frame);
        if first && let Some(wake) = &queue.wake {
            wake.notify();
        }
    }
}

fn dhcp_payload(frame: &[u8]) -> Option<&[u8]> {
    let packet = frame.get(14..)?;
    if frame[12..14] != [8, 0]
        || packet.len() < 20
        || packet[0] >> 4 != 4
        || packet[9] != 17
        || be16(packet, 6) & 0x3fff != 0
    {
        return None;
    }
    let offset = usize::from(packet[0] & 15) * 4;
    let len = usize::from(be16(packet, 2));
    if offset < 20 {
        return None;
    }
    let udp = packet.get(offset..len)?;
    if udp.len() < 8 || be16(udp, 0) != 68 || be16(udp, 2) != 67 {
        return None;
    }
    udp.get(8..usize::from(be16(udp, 4)))
}

#[cfg(test)]
mod uplink_tests {
    use super::*;
    use std::{
        fs::OpenOptions, os::fd::AsRawFd, os::unix::fs::OpenOptionsExt, process::Command,
        time::Instant,
    };

    fn ip(args: &[&str]) {
        let output = Command::new("ip").args(args).output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn queued_frames_wake_once_until_drained() -> Result<()> {
        let wake = Arc::new(Wake::new()?);
        let frames = Mutex::new(FrameQueue {
            wake: Some(wake.clone()),
            ..Default::default()
        });
        let mut descriptors = Vec::new();
        enqueue(&frames, Arc::from([1u8; 60]));
        assert!(wake.wait(&mut descriptors, Some(Duration::ZERO))?);
        enqueue(&frames, Arc::from([2u8; 60]));
        assert!(!wake.wait(&mut descriptors, Some(Duration::ZERO))?);
        assert_eq!(frames.lock().unwrap().packets.len(), 2);
        frames.lock().unwrap().packets.clear();
        enqueue(&frames, Arc::from([3u8; 60]));
        assert!(wake.wait(&mut descriptors, Some(Duration::ZERO))?);
        Ok(())
    }

    #[test]
    fn tap_uplink_reaches_kernel_bridge() {
        if std::env::var_os("REMU_LAN_UPLINK_TEST_CHILD").is_none() {
            let output = Command::new("unshare")
                .args(["-Urn"])
                .env("REMU_LAN_UPLINK_TEST_CHILD", "1")
                .arg(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "net::lan::uplink_tests::tap_uplink_reaches_kernel_bridge",
                    "--nocapture",
                ])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        ip(&["link", "add", "brtest", "type", "bridge"]);
        ip(&["tuntap", "add", "dev", "taptest", "mode", "tap"]);
        ip(&["link", "set", "dev", "taptest", "master", "brtest"]);
        ip(&["addr", "add", "10.99.0.2/24", "dev", "brtest"]);
        ip(&["link", "set", "dev", "brtest", "up"]);
        ip(&["link", "set", "dev", "taptest", "up"]);
        let tap = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open("/dev/net/tun")
            .unwrap();
        let mut request = unsafe { std::mem::zeroed::<libc::ifreq>() };
        for (dest, src) in request.ifr_name.iter_mut().zip(b"taptest") {
            *dest = *src as libc::c_char;
        }
        request.ifr_ifru.ifru_flags = (libc::IFF_TAP | libc::IFF_NO_PI) as libc::c_short;
        assert_eq!(
            unsafe { libc::ioctl(tap.as_raw_fd(), 0x400454ca, &request) },
            0
        );
        let lans = Lans::default();
        lans.connect_uplink(
            "test",
            "10.99.0.0/24",
            false,
            false,
            Ipv4Addr::LOCALHOST,
            tap,
        )
        .unwrap();
        let address = Ipv4Addr::new(10, 99, 0, 3);
        let port = lans
            .attach(
                &[LanAttachment {
                    name: "test".into(),
                    cidr: "10.99.0.0/24".into(),
                    nat: false,
                }],
                &[LanLease {
                    name: "test".into(),
                    cidr: "10.99.0.0/24".into(),
                    address,
                    nat: false,
                    mtu: None,
                }],
            )
            .unwrap()
            .remove(0);
        let mut arp = vec![0xff; 6];
        arp.extend(port.mac());
        arp.extend([0x08, 0x06, 0, 1, 0x08, 0, 6, 4, 0, 1]);
        arp.extend(port.mac());
        arp.extend(address.octets());
        arp.extend([0; 6]);
        arp.extend([10, 99, 0, 2]);
        assert!(port.send(&arp));
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut reply = [0u8; 1518];
        while Instant::now() < deadline {
            if let Some(n) = port.receive(&mut reply) {
                if n >= 42 && reply[12..14] == [0x08, 0x06] && reply[20..22] == [0, 2] {
                    assert_eq!(&reply[28..32], &[10, 99, 0, 2]);
                    return;
                }
            }
            thread::sleep(Duration::from_millis(1));
        }
        panic!("kernel bridge did not answer VM ARP over TAP");
    }
}
