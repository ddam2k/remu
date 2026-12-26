mod clone_address;
mod dhcp;
mod ipv4;
mod lan;
mod nat;
mod routed;
mod stats;
mod virtual_tcp;

pub(crate) use lan::network_range;
pub(crate) use lan::{ForwardLoad, ForwardRule};
pub(crate) use lan::{Lans, Port as LanPort, mac as lan_mac};

pub(crate) use routed::{Delivery, ProxyStream, Receipt, RoutedTcp};
pub(crate) use stats::NetworkMonitor;

use crate::api::{LanAttachment, LanLease, Request};
use anyhow::{Result, ensure};
use std::{collections::VecDeque, sync::Arc};

const MAX: usize = 1518;
const QUEUE: usize = 256;
pub(crate) const MAX_NICS: usize = 8;

pub(crate) fn mode(request: &Request) -> &str {
    if request.network.is_empty() {
        "lan"
    } else {
        &request.network
    }
}
pub(crate) fn lan_requests(request: &Request) -> Result<Vec<LanAttachment>> {
    if request.lans.is_empty() {
        if request.lan.is_empty() && request.lan_cidr.is_empty() {
            return Ok(if mode(request) == "lan" {
                vec![LanAttachment {
                    name: "default".into(),
                    cidr: String::new(),
                    nat: true,
                }]
            } else {
                Vec::new()
            });
        }
        return Ok(vec![LanAttachment {
            name: request.lan.clone(),
            cidr: request.lan_cidr.clone(),
            nat: request.lan_nat,
        }]);
    }
    ensure!(
        request.lan.is_empty() && request.lan_cidr.is_empty(),
        "use either lans or lan/lan_cidr"
    );
    ensure!(!request.lan_nat, "use lans[].nat with multiple LANs");
    Ok(request.lans.clone())
}

pub fn validate(request: &Request, no_network: bool) -> Result<()> {
    ensure!(
        mode(request) == "lan"
            && request.hostfwd.is_empty()
            && request.bridge_interface.is_empty()
            && request.bridge_link.is_empty()
            && request.bridge_key.is_empty()
            && request.bridge_helper.is_empty(),
        "network configuration is managed by the cluster"
    );
    let lans = lan_requests(request)?;
    let mode = mode(request);
    ensure!(
        !no_network || (request.lan.is_empty() && request.lans.is_empty()),
        "LAN networking cannot be disabled"
    );
    let max_lans = MAX_NICS;
    ensure!(
        lans.len() <= max_lans,
        "at most {max_lans} LAN attachments with network={mode}"
    );
    for (i, entry) in lans.iter().enumerate() {
        lan::validate(&entry.name, &entry.cidr)?;
        ensure!(
            !lans[..i].iter().any(|prior| prior.name == entry.name),
            "duplicate LAN {}",
            entry.name
        );
    }
    Ok(())
}

pub struct Network {
    backend: Backend,
    rx: VecDeque<Vec<u8>>,
    counters: Arc<stats::Counters>,
    clone_address: Option<clone_address::CloneAddress>,
}
enum Backend {
    Lan {
        port: Arc<LanPort>,
        tcp: Option<Box<virtual_tcp::VirtualTcp<()>>>,
        nat: Option<Box<nat::Nat>>,
    },
}
impl Network {
    pub(crate) fn lan(port: Arc<LanPort>) -> Result<Self> {
        let nat = if port.lease.nat && !port.shared_nat() {
            let (router_mac, gateway) = port.nat_gateway().unwrap();
            let (_, prefix, _) = port.proxy_endpoint();
            Some(Box::new(nat::Nat::new(
                port.mac(),
                router_mac,
                gateway,
                port.lease.address,
                prefix,
            )?))
        } else {
            None
        };
        Ok(Self {
            backend: Backend::Lan {
                port,
                tcp: None,
                nat,
            },
            rx: VecDeque::new(),
            counters: Arc::default(),
            clone_address: None,
        })
    }

    pub(crate) fn use_clone_address(&mut self, guest: std::net::Ipv4Addr) {
        let external = self.lease().unwrap().address;
        if guest != external {
            self.clone_address = Some(clone_address::CloneAddress::new(guest, external));
        }
    }

    pub(crate) fn monitor(&self) -> NetworkMonitor {
        let network = match &self.backend {
            Backend::Lan { .. } => "lan",
        };
        NetworkMonitor {
            network,
            lan: self.lease().map(|lease| lease.name.clone()),
            counters: self.counters.clone(),
        }
    }

    pub(crate) fn continue_monitor(&mut self, monitor: &NetworkMonitor) {
        self.counters = monitor.counters.clone();
    }

    pub(crate) fn lease(&self) -> Option<&LanLease> {
        match &self.backend {
            Backend::Lan { port, .. } => Some(&port.lease),
        }
    }

    pub fn send(&mut self, frame: &[u8]) -> bool {
        if !(14..=MAX).contains(&frame.len()) {
            return false;
        }
        let mut translated;
        let frame = if let Some(address) = &self.clone_address {
            translated = frame.to_vec();
            if !address.outbound(&mut translated) {
                return false;
            }
            translated.as_slice()
        } else {
            frame
        };
        let sent = match &mut self.backend {
            Backend::Lan { port, tcp, nat } => {
                if frame[6..12] == port.mac() && tcp.as_mut().is_some_and(|tcp| tcp.ingress(frame))
                {
                    true
                } else if frame[6..12] == port.mac()
                    && nat.as_ref().is_some_and(|nat| nat.accepts(frame))
                {
                    nat.as_mut().unwrap().ingress(frame, &mut self.rx);
                    true
                } else {
                    port.send(frame)
                }
            }
        };
        if sent {
            self.counters.transmitted(frame.len());
        }
        sent
    }
    pub(crate) fn route_tcp(&mut self, request: RoutedTcp) {
        match &mut self.backend {
            Backend::Lan { port, tcp, .. } => {
                if tcp.is_none() {
                    let (address, prefix, _) = port.proxy_endpoint();
                    *tcp = virtual_tcp::VirtualTcp::new(address, prefix)
                        .ok()
                        .map(Box::new);
                }
                if let Some(tcp) = tcp {
                    tcp.connect(port.lease.address, request, ());
                }
            }
        }
    }

    pub(crate) fn set_waker(&self, wake: Arc<crate::wake::Wake>) {
        let Backend::Lan { port, .. } = &self.backend;
        port.set_waker(wake);
    }

    pub(crate) fn needs_poll(&self) -> bool {
        let Backend::Lan { tcp, nat, .. } = &self.backend;
        tcp.as_ref().is_some_and(|tcp| tcp.active()) || nat.as_ref().is_some_and(|nat| nat.active())
    }

    pub(crate) fn has_frames(&self) -> bool {
        let Backend::Lan { port, .. } = &self.backend;
        !self.rx.is_empty() || port.has_frames()
    }

    pub fn poll(&mut self) {
        match &mut self.backend {
            Backend::Lan { port, tcp, nat } => {
                if let Some(nat) = nat {
                    nat.poll(&mut self.rx);
                }
                if let Some(tcp) = tcp
                    && tcp.active()
                {
                    let (_, _, source) = port.proxy_endpoint();
                    let dest = port.mac();
                    tcp.poll(None, |packet, ()| {
                        let mut frame = ipv4::ether(dest, source, 0x0800);
                        frame.extend(packet);
                        push(&mut self.rx, frame);
                    });
                }
            }
        }
    }
    pub fn receive(&mut self, out: &mut [u8]) -> Option<usize> {
        for _ in 0..QUEUE {
            let len = if let Some(frame) = self.rx.pop_front() {
                out.get_mut(..frame.len())?.copy_from_slice(&frame);
                frame.len()
            } else {
                match &self.backend {
                    Backend::Lan { port, .. } => port.receive(out),
                }?
            };
            if self
                .clone_address
                .as_ref()
                .is_some_and(|address| !address.inbound(&mut out[..len]))
            {
                continue;
            }
            self.counters.received(len);
            return Some(len);
        }
        None
    }
}

fn push(queue: &mut VecDeque<Vec<u8>>, packet: Vec<u8>) {
    if queue.len() < QUEUE {
        queue.push_back(packet);
    }
}
