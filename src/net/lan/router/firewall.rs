use super::{BTreeMap, Interface};
use crate::{
    api::{RouterAction, RouterProtocol, RouterRule},
    net::ipv4::{be16, checksum, ip},
};
use anyhow::{Context, Result, ensure};
use std::{
    collections::HashMap,
    net::{Ipv4Addr, SocketAddrV4},
    time::{Duration, Instant},
};

const MAX_CONNECTIONS: usize = 8192;

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
struct Flow {
    source: SocketAddrV4,
    destination: SocketAddrV4,
    protocol: RouterProtocol,
}

impl Flow {
    fn reverse(self) -> Self {
        Self {
            source: self.destination,
            destination: self.source,
            protocol: self.protocol,
        }
    }
}

#[derive(Clone, Copy)]
enum Transport {
    Tcp(u8),
    Udp,
    Echo { request: bool },
}

pub(super) struct Packet<'a> {
    pub(super) ip: &'a [u8],
    flow: Flow,
    transport: Transport,
}

impl<'a> Packet<'a> {
    pub(super) fn parse(frame: &'a [u8]) -> Option<Self> {
        let ip_packet = frame.get(14..)?;
        let header = ip_packet.get(..20)?;
        // A transport rule needs the initial transport header on every packet.
        // Reject IP options and fragments, as well as expired or invalid headers.
        if frame[12..14] != [8, 0]
            || header[0] != 0x45
            || header[8] <= 1
            || be16(header, 6) & 0xbfff != 0
            || checksum(header) != 0
        {
            return None;
        }
        let datagram = ip_packet.get(..usize::from(be16(header, 2)))?;
        let payload = datagram.get(20..)?;
        let (protocol, transport, source, destination) = match (header[9], payload.len()) {
            (6, 20..) if (20..=payload.len()).contains(&(usize::from(payload[12] >> 4) * 4)) => (
                RouterProtocol::Tcp,
                Transport::Tcp(payload[13]),
                be16(payload, 0),
                be16(payload, 2),
            ),
            (17, 8..) if usize::from(be16(payload, 4)) == payload.len() => (
                RouterProtocol::Udp,
                Transport::Udp,
                be16(payload, 0),
                be16(payload, 2),
            ),
            (1, 8..) if matches!(payload[0], 0 | 8) && payload[1] == 0 => {
                let request = payload[0] == 8;
                let id = be16(payload, 4);
                let sequence = be16(payload, 6);
                let (source, destination) = if request {
                    (id, sequence)
                } else {
                    (sequence, id)
                };
                (
                    RouterProtocol::Icmp,
                    Transport::Echo { request },
                    source,
                    destination,
                )
            }
            _ => return None,
        };
        Some(Self {
            ip: datagram,
            flow: Flow {
                source: SocketAddrV4::new(ip(&header[12..16]), source),
                destination: SocketAddrV4::new(ip(&header[16..20]), destination),
                protocol,
            },
            transport,
        })
    }

    pub(super) fn source(&self) -> Ipv4Addr {
        *self.flow.source.ip()
    }

    pub(super) fn destination(&self) -> Ipv4Addr {
        *self.flow.destination.ip()
    }
}

#[derive(Clone, Copy)]
pub(super) struct Prefix {
    network: u32,
    mask: u32,
}

impl Prefix {
    pub(super) fn for_lan(text: Option<&str>, interface: &Interface) -> Result<Self> {
        let subnet = interface.segment.subnet;
        let Some(text) = text else {
            return Ok(Self {
                network: subnet.network,
                mask: subnet.mask,
            });
        };
        let (address, prefix) = text.split_once('/').unwrap_or((text, "32"));
        let address: Ipv4Addr = address.parse().context("invalid IPv4 rule address")?;
        let prefix: u32 = prefix.parse().context("invalid rule prefix")?;
        ensure!(
            (subnet.prefix..=32).contains(&prefix),
            "rule CIDR must be within the attached LAN"
        );
        let mask = u32::MAX << (32 - prefix);
        let network = address.to_bits();
        ensure!(
            network & mask == network,
            "rule CIDR must start at its network address"
        );
        ensure!(
            network & subnet.mask == subnet.network,
            "rule address is outside the attached LAN"
        );
        Ok(Self { network, mask })
    }

    pub(super) fn contains(self, address: Ipv4Addr) -> bool {
        address.to_bits() & self.mask == self.network
    }
}

struct Rule {
    config: RouterRule,
    source: Prefix,
    destination: Prefix,
}

impl Rule {
    fn matches(&self, from: &str, to: &str, packet: &Packet<'_>) -> bool {
        let rule = &self.config;
        rule.from == from
            && rule.to == to
            && rule.protocol == packet.flow.protocol
            && self.source.contains(packet.source())
            && self.destination.contains(packet.destination())
            && rule
                .port
                .is_none_or(|port| port == packet.flow.destination.port())
    }
}

struct Connection {
    expires: Instant,
    opening: bool,
}

impl Connection {
    fn accept(&mut self, packet: &Packet<'_>, reverse: bool, now: Instant) -> bool {
        match packet.transport {
            Transport::Tcp(flags) if self.opening => {
                if reverse && flags & 0x17 == 0x12 {
                    self.opening = false;
                } else if !(reverse && flags & 4 != 0 || !reverse && flags & 0x17 == 2) {
                    return false;
                }
            }
            Transport::Echo { request } if request == reverse => return false,
            _ => {}
        }
        let seconds = match packet.transport {
            Transport::Tcp(flags) if flags & 5 != 0 || self.opening => 30,
            Transport::Tcp(_) => 300,
            Transport::Udp => 30,
            Transport::Echo { .. } => 10,
        };
        self.expires = now + Duration::from_secs(seconds);
        true
    }
}

pub(super) struct Firewall {
    rules: Vec<Rule>,
    connections: HashMap<Flow, Connection>,
    next_sweep: Instant,
}

impl Firewall {
    pub(super) fn new(
        rules: &[RouterRule],
        interfaces: &BTreeMap<String, Interface>,
    ) -> Result<Self> {
        let rules = rules
            .iter()
            .map(|config| {
                ensure!(
                    config.from != config.to,
                    "firewall rules must connect different LANs"
                );
                ensure!(config.port != Some(0), "port must be nonzero");
                ensure!(
                    config.protocol != RouterProtocol::Icmp || config.port.is_none(),
                    "ICMP rules cannot specify a port"
                );
                let source = interfaces
                    .get(&config.from)
                    .context("source LAN is not attached")?;
                let destination = interfaces
                    .get(&config.to)
                    .context("destination LAN is not attached")?;
                Ok(Rule {
                    source: Prefix::for_lan(config.source.as_deref(), source)?,
                    destination: Prefix::for_lan(config.destination.as_deref(), destination)?,
                    config: config.clone(),
                })
            })
            .collect::<Result<_>>()?;
        Ok(Self {
            rules,
            connections: HashMap::new(),
            next_sweep: Instant::now(),
        })
    }

    pub(super) fn allow(&mut self, from: &str, to: &str, packet: &Packet<'_>) -> bool {
        let now = Instant::now();
        if now >= self.next_sweep {
            self.connections
                .retain(|_, connection| connection.expires > now);
            self.next_sweep = now + Duration::from_secs(5);
        }
        for (flow, reverse) in [(packet.flow, false), (packet.flow.reverse(), true)] {
            if let Some(connection) = self.connections.get_mut(&flow)
                && connection.expires > now
            {
                return connection.accept(packet, reverse, now);
            }
        }

        let new_connection = match packet.transport {
            Transport::Tcp(flags) => flags & 0x17 == 2,
            Transport::Echo { request } => request,
            Transport::Udp => true,
        };
        if !new_connection
            || self.connections.len() >= MAX_CONNECTIONS
            || !self
                .rules
                .iter()
                .find(|rule| rule.matches(from, to, packet))
                .is_some_and(|rule| matches!(rule.config.action, RouterAction::Allow))
        {
            return false;
        }
        let mut connection = Connection {
            expires: now,
            opening: matches!(packet.transport, Transport::Tcp(_)),
        };
        connection.accept(packet, false, now);
        self.connections.insert(packet.flow, connection);
        true
    }
}
