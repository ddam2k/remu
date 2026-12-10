use super::{
    GATEWAY, NAT_MASK, NAT_PREFIX, QUEUE,
    dhcp::Dhcp,
    ipv4::{arp_reply, arp_target, be16, udp_frame},
};
use crate::api::{LanAttachment, LanLease};
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::{HashMap, VecDeque},
    net::{Ipv4Addr, SocketAddrV4},
    sync::{Arc, Mutex},
};

const DEFAULT_CIDR: &str = "10.42.0.0/24";
const SERVER_MAC: [u8; 6] = [0x02, 0xff, 0, 0, 0, 1];
const NAT_SUBNET: Subnet = Subnet {
    network: GATEWAY.to_bits() & NAT_MASK.to_bits(),
    prefix: NAT_PREFIX as u32,
    mask: NAT_MASK.to_bits(),
};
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
pub(crate) struct Lans(Mutex<HashMap<String, Arc<Segment>>>);

impl Lans {
    pub(crate) fn attach(
        &self,
        requested: &[LanAttachment],
        saved: &[LanLease],
        with_nat: bool,
    ) -> Result<Vec<Arc<Port>>> {
        let mut lans = self.0.lock().unwrap();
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
                segment.clone()
            } else {
                let subnet = wanted.unwrap_or_else(|| Subnet::parse(DEFAULT_CIDR).unwrap());
                Arc::new(Segment {
                    subnet,
                    switch: Mutex::new(Switch {
                        next: subnet.first(),
                        ports: HashMap::new(),
                    }),
                })
            };
            ensure!(
                !with_nat || !NAT_SUBNET.overlaps(segment.subnet),
                "LAN {} ({}) overlaps the NAT subnet {}",
                entry.name,
                segment.subnet.cidr(),
                NAT_SUBNET.cidr()
            );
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
        for (i, (entry, segment)) in requested.iter().zip(&segments).enumerate() {
            ports.push(segment.attach(&entry.name, saved.get(i).map(|lease| lease.address))?);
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
    switch: Mutex<Switch>,
}

struct Switch {
    next: u32,
    ports: HashMap<[u8; 6], Arc<Frames>>,
}

impl Segment {
    fn attach(self: &Arc<Self>, name: &str, saved: Option<Ipv4Addr>) -> Result<Arc<Port>> {
        let mut switch = self.switch.lock().unwrap();
        let first = self.subnet.first();
        let end = self.subnet.end();
        let address = if let Some(address) = saved {
            ensure!(
                (first..end).contains(&u32::from(address)),
                "saved address is outside LAN {name}"
            );
            ensure!(
                !switch.ports.contains_key(&mac(address)),
                "address {address} is already in use on LAN {name}"
            );
            address
        } else {
            ensure!(
                switch.ports.len() < (end - first) as usize,
                "LAN {name} has no free IPv4 addresses"
            );
            let Some(next) = (switch.next..end)
                .chain(first..switch.next)
                .find(|next| !switch.ports.contains_key(&mac(Ipv4Addr::from(*next))))
            else {
                bail!("LAN {name} has no free IPv4 addresses");
            };
            switch.next = if next + 1 == end { first } else { next + 1 };
            Ipv4Addr::from(next)
        };
        let frames = Arc::new(Mutex::new(VecDeque::new()));
        switch.ports.insert(mac(address), frames.clone());
        Ok(Arc::new(Port {
            segment: self.clone(),
            lease: LanLease {
                name: name.into(),
                cidr: self.subnet.cidr(),
                address,
            },
            frames,
        }))
    }
}

pub(crate) struct Port {
    segment: Arc<Segment>,
    pub(crate) lease: LanLease,
    frames: Arc<Frames>,
}

impl Port {
    pub(crate) fn mac(&self) -> [u8; 6] {
        mac(self.lease.address)
    }

    pub(super) fn send(&self, frame: &[u8]) -> bool {
        let source = self.mac();
        if frame[6..12] != source {
            return false;
        }
        let subnet = self.segment.subnet;
        let server = subnet.server();
        if arp_target(frame) == Some(server) {
            enqueue(&self.frames, arp_reply(frame, SERVER_MAC, server).into());
            return true;
        }
        if let Some(payload) = dhcp_payload(frame) {
            let dhcp = Dhcp {
                server,
                address: self.lease.address,
                mask: Ipv4Addr::from(subnet.mask),
                router: None,
                dns: None,
            };
            if let Some(reply) = dhcp.reply(payload, source) {
                enqueue(
                    &self.frames,
                    udp_frame(
                        if reply.unicast.is_some() {
                            source
                        } else {
                            [255; 6]
                        },
                        SERVER_MAC,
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
