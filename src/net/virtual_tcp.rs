use super::{
    MAX, QUEUE,
    ipv4::{be16, checksum, ip},
    nat::{IpDevice, TcpFlow, endpoint, pump_tcp, tcp_socket},
    push,
    routed::{ProxyStream, RoutedTcp},
};
use anyhow::Result;
use smoltcp::{
    iface::{Config, Interface, SocketSet},
    socket::tcp,
    time::Instant as SimTime,
    wire::{HardwareAddress, IpAddress, IpCidr},
};
use std::{
    collections::HashMap,
    net::{Ipv4Addr, SocketAddrV4},
    os::unix::net::UnixStream,
    time::{Duration, Instant},
};
use tokio::sync::mpsc;

const MAX_FLOWS: usize = 128;
const HANDSHAKE: Duration = Duration::from_secs(1);
pub(super) const STREAM_TIMEOUT: Duration = Duration::from_secs(180);

pub(super) struct TcpPacket<'a> {
    pub(super) source: SocketAddrV4,
    pub(super) destination: SocketAddrV4,
    pub(super) syn: bool,
    pub(super) ip: &'a [u8],
}

impl<'a> TcpPacket<'a> {
    pub(super) fn parse(packet: &'a [u8]) -> Option<Self> {
        let header = packet.get(..20)?;
        if header[0] != 0x45
            || header[9] != 6
            || header[8] == 0
            || be16(header, 6) & 0xbfff != 0
            || checksum(header) != 0
        {
            return None;
        }
        let ip = packet.get(..usize::from(be16(header, 2)))?;
        let tcp = ip.get(20..)?;
        if tcp.len() < 20 || !(20..=tcp.len()).contains(&(usize::from(tcp[12] >> 4) * 4)) {
            return None;
        }
        Some(Self {
            source: SocketAddrV4::new(super::ipv4::ip(&header[12..16]), be16(tcp, 0)),
            destination: SocketAddrV4::new(super::ipv4::ip(&header[16..20]), be16(tcp, 2)),
            syn: tcp[13] & 0x17 == 2,
            ip,
        })
    }

    pub(super) fn from_frame(frame: &'a [u8]) -> Option<Self> {
        if frame.get(12..14)? != [8, 0] {
            return None;
        }
        Self::parse(frame.get(14..)?)
    }
}

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
struct FlowKey {
    local: SocketAddrV4,
    remote: SocketAddrV4,
}

struct Flow<T> {
    tcp: TcpFlow,
    pending: Option<UnixStream>,
    metadata: T,
}

pub(super) struct VirtualTcp<T> {
    local: Ipv4Addr,
    iface: Interface,
    device: IpDevice,
    sockets: SocketSet<'static>,
    flows: HashMap<FlowKey, Flow<T>>,
    epoch: Instant,
    next_port: u16,
}

impl<T> VirtualTcp<T> {
    pub(super) fn new(local: Ipv4Addr, prefix: u8) -> Result<Self> {
        let mut device = IpDevice::default();
        let mut seed = [0; 8];
        getrandom::fill(&mut seed).map_err(|error| anyhow::anyhow!("{error}"))?;
        let mut config = Config::new(HardwareAddress::Ip);
        config.random_seed = u64::from_le_bytes(seed);
        let mut iface = Interface::new(config, &mut device, SimTime::from_millis(0));
        iface.update_ip_addrs(|addresses| {
            addresses
                .push(IpCidr::new(IpAddress::Ipv4(local), prefix))
                .unwrap();
        });
        Ok(Self {
            local,
            iface,
            device,
            sockets: SocketSet::new(Vec::new()),
            flows: HashMap::new(),
            epoch: Instant::now(),
            // A restored guest can still have sockets from its original health
            // check. Start at a fresh ephemeral port for the new proxy stack.
            next_port: 49152 + (u16::from_le_bytes([seed[0], seed[1]]) % 16384),
        })
    }

    pub(super) fn active(&self) -> bool {
        !self.flows.is_empty()
    }

    pub(super) fn listen(&mut self, packet: &TcpPacket<'_>, metadata: T) {
        let key = FlowKey {
            local: packet.destination,
            remote: packet.source,
        };
        if !self.flows.contains_key(&key) {
            if !packet.syn || self.flows.len() >= MAX_FLOWS {
                return;
            }
            let Ok((wire, client)) = UnixStream::pair() else {
                return;
            };
            if wire
                .set_nonblocking(true)
                .and_then(|_| client.set_nonblocking(true))
                .is_err()
            {
                return;
            }
            let mut socket = tcp_socket();
            if socket.listen(endpoint(key.local)).is_err() {
                return;
            }
            let flow = self.flow(socket, ProxyStream::Local(wire), Some(client), metadata);
            self.flows.insert(key, flow);
        }
        push(&mut self.device.rx, packet.ip.to_vec());
    }

    pub(super) fn connect(&mut self, peer: Ipv4Addr, request: RoutedTcp, metadata: T) {
        if self.flows.len() >= MAX_FLOWS || request.claim.cancelled() {
            return;
        }
        let remote = SocketAddrV4::new(peer, request.port);
        let key = loop {
            let local = SocketAddrV4::new(self.local, self.next_port);
            self.next_port = self.next_port.checked_add(1).unwrap_or(49152);
            let key = FlowKey { local, remote };
            if !self.flows.contains_key(&key) {
                break key;
            }
        };
        let mut socket = tcp_socket();
        if socket
            .connect(self.iface.context(), endpoint(remote), endpoint(key.local))
            .is_err()
        {
            return;
        }
        request.stream.nodelay();
        let mut flow = self.flow(socket, request.stream, None, metadata);
        flow.tcp.claim = Some(request.claim);
        self.flows.insert(key, flow);
    }

    fn flow(
        &mut self,
        socket: tcp::Socket<'static>,
        stream: ProxyStream,
        pending: Option<UnixStream>,
        metadata: T,
    ) -> Flow<T> {
        Flow {
            tcp: TcpFlow {
                handle: self.sockets.add(socket),
                stream,
                connecting: false,
                host_eof: false,
                guest_eof: false,
                since: Instant::now(),
                claim: None,
            },
            pending,
            metadata,
        }
    }

    pub(super) fn ingress(&mut self, frame: &[u8]) -> bool {
        let Some(packet) = TcpPacket::from_frame(frame) else {
            return false;
        };
        let key = FlowKey {
            local: packet.destination,
            remote: packet.source,
        };
        if self.flows.contains_key(&key) {
            push(&mut self.device.rx, packet.ip.to_vec());
            return true;
        }
        false
    }

    pub(super) fn poll(
        &mut self,
        accept: Option<&mpsc::Sender<ProxyStream>>,
        mut emit: impl FnMut(Vec<u8>, &T),
    ) {
        let now = Instant::now();
        let time = SimTime::from_millis(now.duration_since(self.epoch).as_millis() as i64);
        // Feed one packet at a time so separate SYNs addressed to the same port
        // are assigned to their respective listening sockets in arrival order.
        let mut input = std::mem::take(&mut self.device.rx);
        while let Some(packet) = input.pop_front() {
            self.device.rx.push_back(packet);
            self.iface.poll(time, &mut self.device, &mut self.sockets);
            self.emit(&mut emit);
        }
        self.flows.retain(|_, flow| {
            let tcp = &mut flow.tcp;
            let socket = self.sockets.get_mut::<tcp::Socket>(tcp.handle);
            if socket.state() == tcp::State::Closed || tcp.since.elapsed() >= STREAM_TIMEOUT {
                self.sockets.remove(tcp.handle);
                return false;
            }
            let established = matches!(
                socket.state(),
                tcp::State::Established | tcp::State::CloseWait
            );
            if flow.pending.is_some() {
                if established {
                    if !accept.is_some_and(|sender| {
                        sender
                            .try_send(ProxyStream::Local(flow.pending.take().unwrap()))
                            .is_ok()
                    }) {
                        flow.pending = None;
                        socket.abort();
                        return true;
                    }
                } else if tcp.since.elapsed() >= HANDSHAKE {
                    self.sockets.remove(tcp.handle);
                    return false;
                } else {
                    return true;
                }
            }
            if let Some(claim) = &mut tcp.claim
                && !claim.established()
            {
                if claim.cancelled() || tcp.since.elapsed() >= HANDSHAKE {
                    self.sockets.remove(tcp.handle);
                    return false;
                }
                if !established {
                    return true;
                }
                if !claim.confirm() {
                    self.sockets.remove(tcp.handle);
                    return false;
                }
            }
            pump_tcp(socket, tcp);
            if tcp.host_eof && tcp.guest_eof {
                tcp.claim = None;
            }
            true
        });
        self.iface.poll(time, &mut self.device, &mut self.sockets);
        self.emit(&mut emit);
    }

    fn emit(&mut self, emit: &mut impl FnMut(Vec<u8>, &T)) {
        for packet in self.device.tx.drain(..) {
            // The stack only emits unfragmented IPv4 TCP here. Its offset and
            // endpoints are available even when checksum offload is enabled.
            if packet.len() > MAX - 14 || packet.len() < 40 {
                continue;
            }
            let local = SocketAddrV4::new(ip(&packet[12..16]), be16(&packet, 20));
            let remote = SocketAddrV4::new(ip(&packet[16..20]), be16(&packet, 22));
            if let Some(flow) = self.flows.get(&FlowKey { local, remote }) {
                emit(packet, &flow.metadata);
            }
        }
    }
}

pub(super) const SERVICE_QUEUE: usize = QUEUE;
