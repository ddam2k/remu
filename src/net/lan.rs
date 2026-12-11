mod router;

use super::{
    QUEUE,
    dhcp::Dhcp,
    ipv4::{arp_reply, arp_target, be16, ip, udp_frame},
    nat::Nat,
};
use crate::api::{LanAttachment, LanLease};
use anyhow::{Context, Result, bail, ensure};
use router::Routers;
use std::{
    collections::{HashMap, VecDeque},
    fs::File,
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddrV4},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

const DEFAULT_CIDR: &str = "10.42.0.0/24";
const SERVER_MAC: [u8; 6] = [0x02, 0xff, 0, 0, 0, 1];
type Frames = Mutex<VecDeque<Arc<[u8]>>>;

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
}

struct Uplink {
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Drop for Uplink {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Lans {
    pub(crate) fn connect_uplink(
        &self,
        name: &str,
        cidr: &str,
        nat: bool,
        gateway_owner: bool,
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
        let queue = Arc::new(Mutex::new(VecDeque::new()));
        segment.switch.lock().unwrap().uplink = Some(queue.clone());
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let worker_name = name.to_owned();
        let worker = thread::Builder::new()
            .name(format!("remu-uplink-{name}"))
            .spawn(move || {
                let mut frame = [0u8; super::MAX + 1];
                let mut sessions: HashMap<Ipv4Addr, (Nat, Instant)> = HashMap::new();
                let mut replies = VecDeque::new();
                while !worker_stop.load(Ordering::Acquire) {
                    let mut worked = false;
                    let owner = segment.gateway_owner.load(Ordering::Acquire);
                    if !owner {
                        sessions.clear();
                    }
                    for _ in 0..64 {
                        let next = segment.gateway_in.lock().unwrap().pop_front();
                        let Some(next) = next else { break };
                        if owner {
                            segment.nat_frame(&worker_name, &next, &mut sessions, &mut replies);
                        }
                        worked = true;
                    }
                    for _ in 0..64 {
                        match tap.read(&mut frame) {
                            Ok(n) if (14..=super::MAX).contains(&n) => {
                                if !(owner
                                    && segment.nat_frame(
                                        &worker_name,
                                        &frame[..n],
                                        &mut sessions,
                                        &mut replies,
                                    ))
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
                    while let Some(reply) = replies.pop_front() {
                        if !segment.inject(&reply) {
                            enqueue(&queue, reply.into());
                        }
                        worked = true;
                    }
                    for _ in 0..64 {
                        let next = queue.lock().unwrap().pop_front();
                        let Some(next) = next else { break };
                        if tap.write_all(&next).is_err() {
                            break;
                        }
                        worked = true;
                    }
                    if !worked {
                        thread::sleep(Duration::from_millis(1));
                    }
                }
            })?;
        uplinks.insert(
            name.to_owned(),
            Uplink {
                stop,
                worker: Some(worker),
            },
        );
        Ok(())
    }

    pub(crate) fn set_gateway_owner(&self, name: &str, owner: bool) -> Result<()> {
        let segments = self.segments.lock().unwrap();
        let segment = segments.get(name).context("cluster LAN is not attached")?;
        ensure!(!owner || segment.nat, "NAT owner requires NAT on the LAN");
        segment.gateway_owner.store(owner, Ordering::Release);
        Ok(())
    }

    pub(crate) fn attach(
        &self,
        requested: &[LanAttachment],
        saved: &[LanLease],
        reservation: Option<&str>,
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
                &routers.reserved_ips(&entry.name, reservation),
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
                &[],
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
            gateway_in: Mutex::new(VecDeque::new()),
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
        let frames = Arc::new(Mutex::new(VecDeque::new()));
        switch.ports.insert(mac(address), frames.clone());
        Ok(Arc::new(Port {
            segment: self.clone(),
            routers,
            lease: LanLease {
                name: name.into(),
                cidr: self.subnet.cidr(),
                address,
                nat: self.nat,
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
                .service_arp(&self.lease.name, target)
        {
            enqueue(&self.frames, arp_reply(frame, sender, target).into());
            return true;
        }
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
        if dest[..2] == router::SERVICE_MAC_PREFIX {
            self.routers
                .read()
                .unwrap()
                .service_ingress(&self.lease, frame, &self.frames);
            return true;
        }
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
        let frame = self.frames.lock().unwrap().pop_front()?;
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

fn enqueue(queue: &Frames, frame: Arc<[u8]>) {
    let mut queue = queue.lock().unwrap();
    if queue.len() < QUEUE {
        queue.push_back(frame);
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
        lans.connect_uplink("test", "10.99.0.0/24", false, false, tap)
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
                }],
                None,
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
