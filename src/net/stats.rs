use crate::api::{NetworkInterfaceStats, NetworkTraffic};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering::Relaxed},
};

#[derive(Default)]
pub(super) struct Counters {
    rx_bytes: AtomicU64,
    rx_packets: AtomicU64,
    tx_bytes: AtomicU64,
    tx_packets: AtomicU64,
}

impl Counters {
    // The device lock serializes writes. Status readers do not take that lock.
    pub(super) fn received(&self, len: usize) {
        Self::add(&self.rx_bytes, len as u64);
        Self::add(&self.rx_packets, 1);
    }

    pub(super) fn transmitted(&self, len: usize) {
        Self::add(&self.tx_bytes, len as u64);
        Self::add(&self.tx_packets, 1);
    }

    fn add(counter: &AtomicU64, amount: u64) {
        counter.store(counter.load(Relaxed).saturating_add(amount), Relaxed);
    }

    fn read(&self) -> NetworkTraffic {
        NetworkTraffic {
            rx_bytes: self.rx_bytes.load(Relaxed),
            rx_packets: self.rx_packets.load(Relaxed),
            tx_bytes: self.tx_bytes.load(Relaxed),
            tx_packets: self.tx_packets.load(Relaxed),
        }
    }
}

pub(crate) struct NetworkMonitor {
    pub(super) network: &'static str,
    pub(super) lan: Option<String>,
    pub(super) counters: Arc<Counters>,
}

impl NetworkMonitor {
    pub(crate) fn read(&self, index: usize) -> NetworkInterfaceStats {
        NetworkInterfaceStats {
            index,
            network: self.network.into(),
            lan: self.lan.clone(),
            traffic: self.counters.read(),
        }
    }
}
