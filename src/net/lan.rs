mod router;

use super::{
    QUEUE,
    dhcp::Dhcp,
    ipv4::{arp_reply, arp_target, be16, udp_frame},
};
use crate::api::{LanAttachment, LanLease};
use anyhow::{Context, Result, bail, ensure};
use router::Routers;
use std::{
    collections::{HashMap, VecDeque},
    net::{Ipv4Addr, SocketAddrV4},
    sync::{Arc, Mutex, RwLock},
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
}

impl Lans {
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
    switch: Mutex<Switch>,
}

struct Switch {
    next: u32,
    ports: HashMap<[u8; 6], Arc<Frames>>,
}

impl Segment {
    fn new(subnet: Subnet, nat: bool) -> Self {
        Self {
            subnet,
            nat,
            switch: Mutex::new(Switch {
                next: subnet.first(),
                ports: HashMap::new(),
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
        let switch = self.segment.switch.lock().unwrap();
        if dest[0] & 1 != 0 {
            let frame: Arc<[u8]> = frame.into();
            for (&peer, frames) in &switch.ports {
                if peer != source {
                    enqueue(frames, frame.clone());
                }
            }
        } else if dest != source
            && let Some(frames) = switch.ports.get(&dest)
        {
            enqueue(frames, frame.into());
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
