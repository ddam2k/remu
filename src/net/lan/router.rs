mod firewall;
mod service;

pub(super) use service::SERVICE_MAC_PREFIX;

use super::{Lans, Segment, Subnet, enqueue, mac, validate};
use crate::{
    api::{LanLease, RouterConfig},
    net::ipv4::{checksum, ether, ip},
};
use anyhow::{Context, Result, ensure};
use firewall::{Firewall, Packet};
use std::{
    collections::{BTreeMap, HashMap},
    net::Ipv4Addr,
    sync::{Arc, Mutex},
};

const MAX_INTERFACES: usize = 16;
const MAX_RULES: usize = 256;
pub(super) const GATEWAY_MAC_PREFIX: [u8; 2] = [0x02, 0xfe];

#[derive(Default)]
pub(super) struct Routers {
    by_name: BTreeMap<String, Router>,
    owners: HashMap<String, String>,
}

struct Router {
    config: RouterConfig,
    interfaces: BTreeMap<String, Interface>,
    firewall: Mutex<Firewall>,
    services: BTreeMap<String, service::Service>,
}

pub(super) struct Interface {
    segment: Arc<Segment>,
    pub(super) gateway: Ipv4Addr,
    pub(super) dhcp_routes: Vec<u8>,
}

impl Interface {
    pub(super) fn mac(&self) -> [u8; 6] {
        let [a, b, c, d] = self.gateway.octets();
        let [first, second] = GATEWAY_MAC_PREFIX;
        [first, second, a, b, c, d]
    }
}

impl Lans {
    pub(crate) fn configure_router(
        &self,
        mut config: RouterConfig,
        replace: bool,
    ) -> Result<Option<RouterConfig>> {
        validate(&config.name, "")?;
        ensure!(
            (1..=MAX_INTERFACES).contains(&config.interfaces.len()),
            "provide 1–{MAX_INTERFACES} router interfaces"
        );
        ensure!(
            config.rules.len() <= MAX_RULES,
            "at most {MAX_RULES} router rules"
        );

        // Take the same registry locks as LAN attachment before examining guest leases.
        let mut segments = self.segments.lock().unwrap();
        let mut routers = self.routers.write().unwrap();
        if routers.by_name.contains_key(&config.name) != replace {
            return Ok(None);
        }

        let mut interfaces: BTreeMap<String, Interface> = BTreeMap::new();
        for entry in &mut config.interfaces {
            validate(&entry.lan, &entry.cidr)?;
            ensure!(
                !interfaces.contains_key(&entry.lan),
                "duplicate interface {}",
                entry.lan
            );
            ensure!(
                routers
                    .owners
                    .get(&entry.lan)
                    .is_none_or(|name| name == &config.name),
                "LAN {} is already attached to another router",
                entry.lan
            );

            let segment = if let Some(segment) = segments.get(&entry.lan) {
                ensure!(
                    entry.cidr.is_empty() || Subnet::parse(&entry.cidr)? == segment.subnet,
                    "LAN {} already uses {}",
                    entry.lan,
                    segment.subnet.cidr()
                );
                segment.clone()
            } else {
                ensure!(
                    !entry.cidr.is_empty(),
                    "provide a CIDR for new LAN {}",
                    entry.lan
                );
                Arc::new(Segment::new(Subnet::parse(&entry.cidr)?, false))
            };
            let subnet = segment.subnet;
            ensure!(
                !segment.nat,
                "LAN {} has NAT enabled and cannot attach a virtual router",
                entry.lan
            );
            ensure!(
                !interfaces
                    .values()
                    .any(|other| subnet.overlaps(other.segment.subnet)),
                "router LANs must use non-overlapping subnets"
            );
            let gateway = entry.gateway.unwrap_or_else(|| subnet.server());
            ensure!(
                (subnet.network + 1..subnet.end()).contains(&gateway.to_bits()),
                "gateway {gateway} must be a usable address on LAN {}",
                entry.lan
            );
            ensure!(
                !segment
                    .switch
                    .lock()
                    .unwrap()
                    .ports
                    .contains_key(&mac(gateway)),
                "gateway {gateway} is already leased on LAN {}",
                entry.lan
            );
            entry.gateway = Some(gateway);
            entry.cidr = subnet.cidr();
            interfaces.insert(
                entry.lan.clone(),
                Interface {
                    segment,
                    gateway,
                    dhcp_routes: Vec::new(),
                },
            );
        }

        let subnets: Vec<_> = interfaces
            .iter()
            .map(|(name, interface)| (name.clone(), interface.segment.subnet))
            .collect();
        for entry in &config.interfaces {
            if !entry.advertise_routes {
                continue;
            }
            let interface = interfaces.get_mut(&entry.lan).unwrap();
            for (name, subnet) in &subnets {
                if name != &entry.lan {
                    let prefix = subnet.prefix as u8;
                    interface.dhcp_routes.push(prefix);
                    interface.dhcp_routes.extend_from_slice(
                        &subnet.network.to_be_bytes()[..usize::from(prefix.div_ceil(8))],
                    );
                    interface.dhcp_routes.extend(interface.gateway.octets());
                }
            }
        }
        let firewall =
            Firewall::new(&config.rules, &interfaces).context("invalid firewall rules")?;

        if let Some(router) = routers.by_name.get(&config.name) {
            for service in router.services.values() {
                ensure!(
                    interfaces.contains_key(&service.lan)
                        && service
                            .backend
                            .as_ref()
                            .is_none_or(|lease| interfaces.contains_key(&lease.name)),
                    "remove services before detaching their LANs"
                );
                ensure!(
                    interfaces[&service.lan].gateway != *service.endpoint.ip(),
                    "gateway address overlaps a registered service"
                );
                ensure!(
                    service
                        .backend
                        .as_ref()
                        .is_none_or(|lease| interfaces[&lease.name].gateway != lease.address),
                    "gateway address overlaps a reserved backend address"
                );
            }
        }
        let services = routers
            .remove(&config.name)
            .map_or_else(BTreeMap::new, |old| old.services);
        for (name, interface) in &interfaces {
            segments
                .entry(name.clone())
                .or_insert_with(|| interface.segment.clone());
            routers.owners.insert(name.clone(), config.name.clone());
        }
        routers.by_name.insert(
            config.name.clone(),
            Router {
                config: config.clone(),
                interfaces,
                firewall: Mutex::new(firewall),
                services,
            },
        );
        Ok(Some(config))
    }

    pub(crate) fn list_routers(&self) -> Vec<RouterConfig> {
        self.routers
            .read()
            .unwrap()
            .by_name
            .values()
            .map(|router| router.config.clone())
            .collect()
    }

    pub(crate) fn router(&self, name: &str) -> Option<RouterConfig> {
        self.routers
            .read()
            .unwrap()
            .by_name
            .get(name)
            .map(|router| router.config.clone())
    }

    pub(crate) fn remove_router(&self, name: &str) -> Result<bool> {
        let mut routers = self.routers.write().unwrap();
        ensure!(
            routers
                .by_name
                .get(name)
                .is_none_or(|router| router.services.is_empty()),
            "remove services before deleting the router"
        );
        Ok(routers.remove(name).is_some())
    }
}

impl Routers {
    fn remove(&mut self, name: &str) -> Option<Router> {
        let router = self.by_name.remove(name)?;
        for lan in router.interfaces.keys() {
            self.owners.remove(lan);
        }
        Some(router)
    }

    pub(super) fn interface(&self, lan: &str) -> Option<&Interface> {
        self.by_name.get(self.owners.get(lan)?)?.interfaces.get(lan)
    }

    pub(super) fn forward(&self, lease: &LanLease, frame: &[u8]) {
        let Some(router) = self
            .owners
            .get(&lease.name)
            .and_then(|name| self.by_name.get(name))
        else {
            return;
        };
        let Some(ingress) = router.interfaces.get(&lease.name) else {
            return;
        };
        if frame[..6] != ingress.mac() {
            return;
        }
        if !router.config.gateway_owner {
            if let Some(uplink) = &ingress.segment.switch.lock().unwrap().uplink {
                enqueue(uplink, frame.into());
            }
            return;
        }
        let Some(packet) = Packet::parse(frame) else {
            return;
        };
        if packet.source() != lease.address {
            return;
        }
        let destination_ip = packet.destination();
        let destination_mac = mac(destination_ip);
        let Some((destination_lan, interface)) = router.interfaces.iter().find(|(name, link)| {
            *name != &lease.name
                && (link.segment.subnet.first()..link.segment.subnet.end())
                    .contains(&destination_ip.to_bits())
        }) else {
            return;
        };
        let frames = {
            let switch = interface.segment.switch.lock().unwrap();
            switch
                .ports
                .get(&destination_mac)
                .cloned()
                .or_else(|| switch.uplink.clone())
        };
        let Some(frames) = frames else { return };
        if !router
            .firewall
            .lock()
            .unwrap()
            .allow(&lease.name, destination_lan, &packet)
        {
            return;
        }
        let mut forwarded = ether(destination_mac, interface.mac(), 0x0800);
        let offset = forwarded.len();
        forwarded.extend_from_slice(packet.ip);
        forwarded[offset + 8] -= 1;
        forwarded[offset + 10..offset + 12].fill(0);
        let sum = checksum(&forwarded[offset..offset + 20]);
        forwarded[offset + 10..offset + 12].copy_from_slice(&sum.to_be_bytes());
        enqueue(&frames, forwarded.into());
    }

    pub(super) fn forward_remote(&self, lan: &str, frame: &[u8]) -> bool {
        let Some(interface) = self.interface(lan) else {
            return false;
        };
        let Some(router) = self.owners.get(lan).and_then(|name| self.by_name.get(name)) else {
            return false;
        };
        if !router.config.gateway_owner || frame.get(..6) != Some(&interface.mac()[..]) {
            return false;
        }
        let Some(source) = frame.get(26..30).map(ip) else {
            return true;
        };
        if frame.get(12..14) != Some(&[8, 0][..])
            || !(interface.segment.subnet.first()..interface.segment.subnet.end())
                .contains(&source.to_bits())
            || frame.get(6..12) != Some(&mac(source)[..])
        {
            return true;
        }
        let lease = LanLease {
            name: lan.to_owned(),
            cidr: interface.segment.subnet.cidr(),
            address: source,
            nat: false,
            mtu: None,
        };
        self.forward(&lease, frame);
        true
    }
}
