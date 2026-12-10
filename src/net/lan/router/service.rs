use super::{Lans, Routers, firewall::Prefix, mac, validate};
use crate::{
    api::{LanLease, RouterServiceConfig},
    net::{
        ipv4::ether,
        lan::{Frames, enqueue},
        routed::ProxyStream,
        virtual_tcp::{SERVICE_QUEUE, TcpPacket, VirtualTcp},
    },
};
use anyhow::{Context, Result, ensure};
use std::{
    net::{Ipv4Addr, SocketAddrV4},
    sync::Arc,
    time::Duration,
};
use tokio::sync::mpsc;

pub(in crate::net::lan) const SERVICE_MAC_PREFIX: [u8; 2] = [0x02, 0xfd];
const MAX_SERVICES: usize = 64;

pub(super) struct Service {
    id: String,
    pub(super) lan: String,
    pub(super) endpoint: SocketAddrV4,
    pub(super) backend: Option<LanLease>,
    source: Prefix,
    input: mpsc::Sender<Input>,
}

struct Reply {
    address: [u8; 6],
    frames: Arc<Frames>,
}

struct Input {
    packet: Vec<u8>,
    reply: Reply,
}

pub(crate) struct ServiceListener {
    tcp: VirtualTcp<Reply>,
    mac: [u8; 6],
    input: mpsc::Receiver<Input>,
}

impl Lans {
    pub(crate) fn register_service(
        &self,
        router: &str,
        config: &RouterServiceConfig,
        backend: Option<&LanLease>,
        id: &str,
    ) -> Result<ServiceListener> {
        validate(&config.name, "")?;
        ensure!(
            config.port != 0 && config.guest_port != 0,
            "service and guest ports must be nonzero"
        );
        let mut routers = self.routers.write().unwrap();
        let router = routers
            .by_name
            .get_mut(router)
            .context("router not found")?;
        ensure!(
            router.services.len() < MAX_SERVICES,
            "too many services on this router"
        );
        ensure!(
            !router.services.contains_key(&config.name),
            "service already exists"
        );
        let interface = router
            .interfaces
            .get(&config.lan)
            .context("service LAN is not attached to router")?;
        let endpoint = SocketAddrV4::new(config.address, config.port);
        ensure!(
            !router
                .services
                .values()
                .any(|service| service.lan == config.lan && service.endpoint == endpoint),
            "LAN service endpoint is already registered"
        );
        let subnet = interface.segment.subnet;
        ensure!(
            (subnet.first()..subnet.end()).contains(&config.address.to_bits())
                && config.address != interface.gateway,
            "service IP must be an available host address on its LAN"
        );
        ensure!(
            !router.services.values().any(|service| service
                .backend
                .as_ref()
                .is_some_and(|lease| lease.name == config.lan && lease.address == config.address)),
            "service IP overlaps a reserved backend address"
        );
        if let Some(lease) = backend {
            let target = router
                .interfaces
                .get(&lease.name)
                .context("snapshot LAN is not attached to router")?;
            ensure!(
                target.segment.subnet.cidr() == lease.cidr,
                "snapshot subnet differs from the attached LAN"
            );
            ensure!(
                (target.segment.subnet.first()..target.segment.subnet.end())
                    .contains(&lease.address.to_bits())
                    && lease.address != target.gateway
                    && !(lease.name == config.lan && lease.address == config.address)
                    && !router.services.values().any(|service| {
                        (service.lan == lease.name && *service.endpoint.ip() == lease.address)
                            || service.backend.as_ref().is_some_and(|other| {
                                other.name == lease.name && other.address == lease.address
                            })
                    }),
                "snapshot LAN address overlaps a router address or another service"
            );
            ensure!(
                !target
                    .segment
                    .switch
                    .lock()
                    .unwrap()
                    .ports
                    .contains_key(&mac(lease.address)),
                "snapshot LAN address is still in use; stop the original VM first"
            );
        }
        ensure!(
            !interface
                .segment
                .switch
                .lock()
                .unwrap()
                .ports
                .contains_key(&mac(config.address)),
            "service IP is already assigned to a VM"
        );
        let source = Prefix::for_lan(config.source.as_deref(), interface)?;
        let tcp = VirtualTcp::new(config.address, subnet.prefix as u8)?;
        let (send, input) = mpsc::channel(SERVICE_QUEUE);
        router.services.insert(
            config.name.clone(),
            Service {
                id: id.into(),
                lan: config.lan.clone(),
                endpoint,
                backend: backend.cloned(),
                source,
                input: send,
            },
        );
        Ok(ServiceListener {
            tcp,
            mac: service_mac(config.address),
            input,
        })
    }

    pub(crate) fn unregister_service(&self, router: &str, name: &str) {
        if let Some(router) = self.routers.write().unwrap().by_name.get_mut(router) {
            router.services.remove(name);
        }
    }
}

impl Routers {
    pub(in crate::net::lan) fn service_arp(&self, lan: &str, address: Ipv4Addr) -> Option<[u8; 6]> {
        let router = self.by_name.get(self.owners.get(lan)?)?;
        router
            .services
            .values()
            .any(|service| service.lan == lan && *service.endpoint.ip() == address)
            .then(|| service_mac(address))
    }

    pub(in crate::net::lan) fn reserved_ips(
        &self,
        lan: &str,
        reservation: Option<&str>,
    ) -> Vec<Ipv4Addr> {
        let Some(router) = self.owners.get(lan).and_then(|name| self.by_name.get(name)) else {
            return Vec::new();
        };
        let mut reserved = vec![router.interfaces[lan].gateway];
        reserved.extend(
            router
                .services
                .values()
                .filter(|service| service.lan == lan)
                .map(|service| *service.endpoint.ip()),
        );
        reserved.extend(router.services.values().filter_map(|service| {
            service
                .backend
                .as_ref()
                .filter(|lease| lease.name == lan && reservation != Some(&service.id))
                .map(|lease| lease.address)
        }));
        reserved.sort_unstable();
        reserved.dedup();
        reserved
    }

    pub(in crate::net::lan) fn service_ingress(
        &self,
        lease: &LanLease,
        frame: &[u8],
        frames: &Arc<Frames>,
    ) {
        let Some(router) = self
            .owners
            .get(&lease.name)
            .and_then(|name| self.by_name.get(name))
        else {
            return;
        };
        let Some(packet) = TcpPacket::from_frame(frame) else {
            return;
        };
        if *packet.source.ip() != lease.address
            || frame[..6] != service_mac(*packet.destination.ip())
        {
            return;
        }
        if let Some(service) = router.services.values().find(|service| {
            service.lan == lease.name
                && service.endpoint == packet.destination
                && service.source.contains(lease.address)
        }) {
            let _ = service.input.try_send(Input {
                packet: packet.ip.to_vec(),
                reply: Reply {
                    address: mac(lease.address),
                    frames: frames.clone(),
                },
            });
        }
    }
}

impl ServiceListener {
    pub(crate) async fn run(mut self, clients: mpsc::Sender<ProxyStream>) {
        let mut tick = tokio::time::interval(Duration::from_millis(5));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = clients.closed() => break,
                input = self.input.recv() => {
                    let Some(input) = input else { break };
                    if let Some(packet) = TcpPacket::parse(&input.packet) {
                        self.tcp.listen(&packet, input.reply);
                    }
                }
                _ = tick.tick(), if self.tcp.active() => {}
            }
            self.tcp.poll(Some(&clients), |packet, reply| {
                let mut frame = ether(reply.address, self.mac, 0x0800);
                frame.extend(packet);
                enqueue(&reply.frames, frame.into());
            });
        }
    }
}

fn service_mac(address: Ipv4Addr) -> [u8; 6] {
    let [a, b, c, d] = address.octets();
    let [first, second] = SERVICE_MAC_PREFIX;
    [first, second, a, b, c, d]
}
