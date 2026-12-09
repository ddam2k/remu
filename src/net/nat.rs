use super::{
    DNS, GATEWAY, GUEST, MAX, QUEUE, push,
    routed::{Claim, RoutedTcp},
};
use anyhow::{Context, Result};
use smoltcp::{
    iface::{Config, Interface, SocketHandle, SocketSet},
    phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken},
    socket::tcp,
    time::Instant as SimTime,
    wire::{HardwareAddress, IpAddress, IpCidr, IpEndpoint},
};
use socket2::{Domain, Protocol, Socket, Type};
use std::{
    collections::{HashMap, VecDeque},
    io::{self, Read, Write},
    net::{Ipv4Addr, Shutdown, SocketAddr, SocketAddrV4, TcpListener, TcpStream, UdpSocket},
    time::{Duration, Instant},
};

const ROUTER_MAC: [u8; 6] = [0x52, 0x55, 0x0a, 0, 2, 2];
const SESSION_TIMEOUT: Duration = Duration::from_secs(180);
const MAX_SESSIONS: usize = 256;
const FORWARD_HANDSHAKE: Duration = Duration::from_secs(1);
const FIRST_ROUTED_PORT: u16 = 49152;

#[derive(Clone, Copy, Hash, Eq, PartialEq)]
struct Flow {
    guest: SocketAddrV4,
    remote: SocketAddrV4,
}

struct TcpFlow {
    handle: SocketHandle,
    stream: TcpStream,
    connecting: bool,
    host_eof: bool,
    guest_eof: bool,
    since: Instant,
    claim: Option<Claim>,
}
struct UdpFlow {
    socket: UdpSocket,
    active: Instant,
}
struct UdpForward {
    socket: UdpSocket,
    guest: SocketAddrV4,
    peers: HashMap<SocketAddrV4, SocketAddr>,
}
struct IcmpFlow {
    socket: Socket,
    dest: Ipv4Addr,
    source: Ipv4Addr,
    id: [u8; 2],
    wire_id: [u8; 2],
    sequence: [u8; 2],
    raw: bool,
    since: Instant,
}

pub struct Nat {
    mac: [u8; 6],
    nic: IpDevice,
    iface: Interface,
    sockets: SocketSet<'static>,
    epoch: Instant,
    tcp: HashMap<Flow, TcpFlow>,
    udp: HashMap<Flow, UdpFlow>,
    icmp: Vec<IcmpFlow>,
    tcp_fwd: Vec<(TcpListener, SocketAddrV4)>,
    udp_fwd: Vec<UdpForward>,
    resolver: Ipv4Addr,
    routed_port: u16,
}
impl Nat {
    pub fn new(mac: [u8; 6], rules: &[String]) -> Result<Self> {
        let mut nic = IpDevice::default();
        let mut config = Config::new(HardwareAddress::Ip);
        let mut random = [0; 8];
        getrandom::fill(&mut random).map_err(|e| anyhow::anyhow!("{e}"))?;
        config.random_seed = u64::from_le_bytes(random);
        let mut iface = Interface::new(config, &mut nic, SimTime::from_millis(0));
        iface.update_ip_addrs(|addresses| {
            addresses
                .push(IpCidr::new(IpAddress::Ipv4(GATEWAY), 24))
                .unwrap();
        });
        iface.routes_mut().add_default_ipv4_route(GATEWAY).unwrap();
        iface.set_any_ip(true);
        let mut tcp_fwd = Vec::new();
        let mut udp_fwd = Vec::new();
        for entry in rules {
            let rule = super::forward(entry)?;
            if rule.tcp {
                let listener = TcpListener::bind(rule.host)
                    .with_context(|| format!("bind TCP {}", rule.host))?;
                listener.set_nonblocking(true)?;
                tcp_fwd.push((listener, rule.guest));
            } else {
                let socket = UdpSocket::bind(rule.host)
                    .with_context(|| format!("bind UDP {}", rule.host))?;
                socket.set_nonblocking(true)?;
                udp_fwd.push(UdpForward {
                    socket,
                    guest: rule.guest,
                    peers: HashMap::new(),
                });
            }
        }
        let resolver = std::fs::read_to_string("/etc/resolv.conf")
            .unwrap_or_default()
            .lines()
            .filter_map(|line| {
                let mut words = line.split_whitespace();
                (words.next() == Some("nameserver"))
                    .then(|| words.next()?.parse().ok())
                    .flatten()
            })
            .next()
            .unwrap_or(Ipv4Addr::new(1, 1, 1, 1));
        Ok(Self {
            mac,
            nic,
            iface,
            sockets: SocketSet::new(Vec::new()),
            epoch: Instant::now(),
            tcp: HashMap::new(),
            udp: HashMap::new(),
            icmp: Vec::new(),
            tcp_fwd,
            udp_fwd,
            resolver,
            routed_port: FIRST_ROUTED_PORT
                + u16::from_le_bytes([random[0], random[1]]) % (u16::MAX - FIRST_ROUTED_PORT + 1),
        })
    }
    fn host_ip(&self, ipv4: Ipv4Addr) -> Ipv4Addr {
        if ipv4 == DNS {
            self.resolver
        } else if ipv4 == GATEWAY {
            Ipv4Addr::LOCALHOST
        } else {
            ipv4
        }
    }
    pub fn ingress(&mut self, frame: &[u8], out: &mut VecDeque<Vec<u8>>) {
        if frame.len() < 14 {
            return;
        }
        if frame[12..14] == [8, 6] {
            if frame.len() >= 42 && frame[14..22] == [0, 1, 8, 0, 6, 4, 0, 1] {
                let target = ip(&frame[38..42]);
                if target == GATEWAY || target == DNS {
                    let mut reply = ether(&self.mac, 0x0806);
                    reply.extend_from_slice(&[0, 1, 8, 0, 6, 4, 0, 2]);
                    reply.extend_from_slice(&ROUTER_MAC);
                    reply.extend_from_slice(&target.octets());
                    reply.extend_from_slice(&frame[22..32]);
                    push(out, reply);
                }
            }
            return;
        }
        let packet = &frame[14..];
        if frame[12..14] != [8, 0] || packet.len() < 20 || packet[0] >> 4 != 4 {
            return;
        }
        let offset = usize::from(packet[0] & 15) * 4;
        let total = usize::from(be16(packet, 2));
        if offset < 20 || total < offset || total > packet.len() || be16(packet, 6) & 0x3fff != 0 {
            return;
        }
        let src = ip(&packet[12..16]);
        let dst = ip(&packet[16..20]);
        let payload = &packet[offset..total];
        if packet[9] == 17 && payload.len() >= 8 && be16(payload, 0) == 68 && be16(payload, 2) == 67
        {
            if let Some(data) = dhcp(&payload[8..], self.mac) {
                push(
                    out,
                    udp_frame(
                        [255; 6],
                        SocketAddrV4::new(GATEWAY, 67),
                        SocketAddrV4::new(Ipv4Addr::BROADCAST, 68),
                        &data,
                    ),
                );
            }
            return;
        }
        if src.is_unspecified() || src.is_multicast() || dst.is_multicast() || dst.is_broadcast() {
            return;
        }
        match packet[9] {
            6 if payload.len() >= 20 => {
                let flow = Flow {
                    guest: SocketAddrV4::new(src, be16(payload, 0)),
                    remote: SocketAddrV4::new(dst, be16(payload, 2)),
                };
                if !self.tcp.contains_key(&flow)
                    && payload[13] & 0x12 == 2
                    && self.tcp.len() < MAX_SESSIONS
                {
                    self.outbound_tcp(flow);
                }
                if self.nic.rx.len() < QUEUE {
                    self.nic.rx.push_back(packet[..total].to_vec());
                }
            }
            17 if payload.len() >= 8 => {
                let len = usize::from(be16(payload, 4));
                if len < 8 || len > payload.len() {
                    return;
                }
                let flow = Flow {
                    guest: SocketAddrV4::new(src, be16(payload, 0)),
                    remote: SocketAddrV4::new(dst, be16(payload, 2)),
                };
                self.udp_send(flow, &payload[8..len]);
            }
            1 if payload.len() >= 8 && payload[0] == 8 && payload[1] == 0 => {
                if dst == GATEWAY || dst == DNS {
                    let mut reply = payload.to_vec();
                    reply[0] = 0;
                    reply[2] = 0;
                    reply[3] = 0;
                    let sum = checksum(&reply);
                    reply[2..4].copy_from_slice(&sum.to_be_bytes());
                    push(out, ip_frame(self.mac, dst, src, 1, &reply));
                } else if self.icmp.len() < 64 {
                    self.ping(src, dst, payload);
                }
            }
            _ => {}
        }
    }

    fn outbound_tcp(&mut self, flow: Flow) {
        let address = SocketAddrV4::new(self.host_ip(*flow.remote.ip()), flow.remote.port());
        let Ok(stream) = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP)) else {
            return;
        };
        if stream.set_nonblocking(true).is_err() {
            return;
        }
        let (connecting, failed) = match stream.connect(&SocketAddr::V4(address).into()) {
            Ok(()) => (false, false),
            Err(e) if e.raw_os_error() == Some(libc::EINPROGRESS) => (true, false),
            Err(_) => (false, true),
        };
        let mut socket = tcp_socket();
        if socket.listen(endpoint(flow.remote)).is_err() {
            return;
        }
        let handle = self.sockets.add(socket);
        let stream: TcpStream = stream.into();
        let _ = stream.set_nodelay(true);
        self.tcp.insert(
            flow,
            TcpFlow {
                handle,
                stream,
                connecting,
                host_eof: failed,
                guest_eof: false,
                since: Instant::now(),
                claim: None,
            },
        );
    }

    fn accept_tcp(&mut self) {
        for (listener, guest) in &self.tcp_fwd {
            for _ in 0..8 {
                if self.tcp.len() >= MAX_SESSIONS {
                    break;
                }
                let Ok((stream, SocketAddr::V4(remote))) = listener.accept() else {
                    break;
                };
                if stream.set_nonblocking(true).is_err() {
                    continue;
                }
                let _ = stream.set_nodelay(true);
                let remote = visible(remote);
                let flow = Flow {
                    guest: *guest,
                    remote,
                };
                if self.tcp.contains_key(&flow) {
                    continue;
                }
                let mut sock = tcp_socket();
                if sock
                    .connect(self.iface.context(), endpoint(*guest), endpoint(remote))
                    .is_err()
                {
                    continue;
                }
                let handle = self.sockets.add(sock);
                self.tcp.insert(
                    flow,
                    TcpFlow {
                        handle,
                        stream,
                        connecting: false,
                        host_eof: false,
                        guest_eof: false,
                        since: Instant::now(),
                        claim: None,
                    },
                );
            }
        }
    }

    pub(crate) fn route_tcp(&mut self, request: RoutedTcp) {
        if self.tcp.len() >= MAX_SESSIONS || request.claim.cancelled() {
            return;
        }
        let guest = SocketAddrV4::new(GUEST, request.port);
        let flow = loop {
            let remote = SocketAddrV4::new(GATEWAY, self.routed_port);
            self.routed_port = self.routed_port.checked_add(1).unwrap_or(FIRST_ROUTED_PORT);
            let flow = Flow { guest, remote };
            if !self.tcp.contains_key(&flow) {
                break flow;
            }
        };
        let mut socket = tcp_socket();
        if socket
            .connect(self.iface.context(), endpoint(guest), endpoint(flow.remote))
            .is_err()
        {
            return;
        }
        let _ = request.stream.set_nodelay(true);
        self.tcp.insert(
            flow,
            TcpFlow {
                handle: self.sockets.add(socket),
                stream: request.stream,
                connecting: false,
                host_eof: false,
                guest_eof: false,
                since: Instant::now(),
                claim: Some(request.claim),
            },
        );
    }

    fn udp_send(&mut self, flow: Flow, data: &[u8]) {
        for forward in &self.udp_fwd {
            if flow.guest == forward.guest
                && let Some(peer) = forward.peers.get(&flow.remote)
            {
                let _ = forward.socket.send_to(data, peer);
                return;
            }
        }
        if let Some(flow) = self.udp.get_mut(&flow) {
            let _ = flow.socket.send(data);
            flow.active = Instant::now();
            return;
        }
        if self.udp.len() >= MAX_SESSIONS {
            return;
        }
        let dest = SocketAddrV4::new(self.host_ip(*flow.remote.ip()), flow.remote.port());
        if let Ok(socket) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
            && socket.set_nonblocking(true).is_ok()
            && socket.connect(dest).is_ok()
            && socket.send(data).is_ok()
        {
            self.udp.insert(
                flow,
                UdpFlow {
                    socket,
                    active: Instant::now(),
                },
            );
        }
    }

    fn ping(&mut self, source: Ipv4Addr, dest: Ipv4Addr, payload: &[u8]) {
        let datagram = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::ICMPV4));
        let (socket, raw) = match datagram {
            Ok(socket) => (socket, false),
            Err(_) => {
                let Ok(socket) = Socket::new(
                    Domain::IPV4,
                    Type::from(libc::SOCK_RAW),
                    Some(Protocol::ICMPV4),
                ) else {
                    return;
                };
                (socket, true)
            }
        };
        let mut request = payload.to_vec();
        let mut wire_id = [0; 2];
        if raw {
            if getrandom::fill(&mut wire_id).is_err() {
                return;
            }
            request[4..6].copy_from_slice(&wire_id);
            request[2..4].fill(0);
            let sum = checksum(&request);
            request[2..4].copy_from_slice(&sum.to_be_bytes());
        }
        if socket.set_nonblocking(true).is_ok()
            && socket
                .send_to(&request, &SocketAddr::V4(SocketAddrV4::new(dest, 0)).into())
                .is_ok()
        {
            self.icmp.push(IcmpFlow {
                socket,
                source,
                dest,
                id: [payload[4], payload[5]],
                wire_id,
                sequence: [payload[6], payload[7]],
                raw,
                since: Instant::now(),
            });
        }
    }

    pub fn poll(&mut self, out: &mut VecDeque<Vec<u8>>) {
        self.accept_tcp();
        let time = SimTime::from_millis(self.epoch.elapsed().as_millis() as i64);
        self.iface.poll(time, &mut self.nic, &mut self.sockets);
        self.tcp.retain(|_, flow| {
            let socket = self.sockets.get_mut::<tcp::Socket>(flow.handle);
            if flow.since.elapsed() > SESSION_TIMEOUT || socket.state() == tcp::State::Closed {
                self.sockets.remove(flow.handle);
                return false;
            }
            if let Some(claim) = &mut flow.claim
                && !claim.established()
            {
                if flow.since.elapsed() >= FORWARD_HANDSHAKE || claim.cancelled() {
                    self.sockets.remove(flow.handle);
                    return false;
                }
                if !matches!(
                    socket.state(),
                    tcp::State::Established | tcp::State::CloseWait
                ) {
                    return true;
                }
                if !claim.confirm() {
                    self.sockets.remove(flow.handle);
                    return false;
                }
            }
            pump_tcp(socket, flow);
            if flow.host_eof && flow.guest_eof {
                // The wire socket can remain in TIME_WAIT after the client
                // and guest have both finished the application connection.
                flow.claim = None;
            }
            true
        });
        self.iface.poll(time, &mut self.nic, &mut self.sockets);
        for packet in self.nic.tx.drain(..) {
            let mut frame = ether(&self.mac, 0x0800);
            frame.extend(packet);
            if frame.len() <= MAX {
                push(out, frame);
            }
        }
        let mut buffer = [0; MAX - 42];
        let mac = self.mac;
        self.udp.retain(|key, flow| {
            for _ in 0..8 {
                let Ok(n) = flow.socket.recv(&mut buffer) else {
                    break;
                };
                flow.active = Instant::now();
                push(out, udp_frame(mac, key.remote, key.guest, &buffer[..n]));
            }
            flow.active.elapsed() < Duration::from_secs(60)
        });
        for forward in &mut self.udp_fwd {
            for _ in 0..8 {
                let Ok((n, SocketAddr::V4(sender))) = forward.socket.recv_from(&mut buffer) else {
                    break;
                };
                let remote = visible(sender);
                if forward.peers.len() >= MAX_SESSIONS && !forward.peers.contains_key(&remote) {
                    forward.peers.clear();
                }
                forward.peers.insert(remote, SocketAddr::V4(sender));
                push(out, udp_frame(mac, remote, forward.guest, &buffer[..n]));
            }
        }
        self.icmp.retain(|flow| {
            let mut buffer = [std::mem::MaybeUninit::<u8>::uninit(); MAX];
            for _ in 0..8 {
                let Ok((len, peer)) = flow.socket.recv_from(&mut buffer) else {
                    break;
                };
                if peer
                    .as_socket_ipv4()
                    .is_none_or(|peer| *peer.ip() != flow.dest)
                {
                    continue;
                }
                // recv_from initialized exactly the first len bytes.
                let packet = unsafe {
                    std::slice::from_raw_parts_mut(buffer.as_mut_ptr().cast::<u8>(), len)
                };
                let offset = if flow.raw && len >= 20 {
                    usize::from(packet[0] & 15) * 4
                } else {
                    0
                };
                if offset + 8 > len || len - offset > MAX - 34 {
                    continue;
                }
                let reply = &mut packet[offset..];
                if reply[0] != 0
                    || reply[6..8] != flow.sequence
                    || flow.raw && reply[4..6] != flow.wire_id
                {
                    continue;
                }
                reply[4..6].copy_from_slice(&flow.id);
                reply[2..4].fill(0);
                let sum = checksum(reply);
                reply[2..4].copy_from_slice(&sum.to_be_bytes());
                push(out, ip_frame(mac, flow.dest, flow.source, 1, reply));
                return false;
            }
            flow.since.elapsed() < Duration::from_secs(5)
        });
    }
}

fn tcp_socket() -> tcp::Socket<'static> {
    let mut socket = tcp::Socket::new(
        tcp::SocketBuffer::new(vec![0; 32768]),
        tcp::SocketBuffer::new(vec![0; 32768]),
    );
    socket.set_timeout(Some(smoltcp::time::Duration::from_secs(180)));
    socket
}

fn pump_tcp(socket: &mut tcp::Socket<'_>, flow: &mut TcpFlow) {
    if flow.connecting {
        match flow.stream.take_error() {
            Ok(Some(_)) | Err(_) => {
                socket.abort();
                return;
            }
            Ok(None) if flow.stream.peer_addr().is_ok() => flow.connecting = false,
            Ok(None) if flow.since.elapsed() > Duration::from_secs(10) => {
                socket.abort();
                return;
            }
            Ok(None) => return,
        }
    }
    if socket.can_recv() {
        let mut disconnect = false;
        let _ = socket.recv(|data| match flow.stream.write(data) {
            Ok(n) => {
                if n > 0 {
                    flow.since = Instant::now();
                }
                (n, ())
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => (0, ()),
            Err(_) => {
                disconnect = true;
                (0, ())
            }
        });
        if disconnect {
            socket.abort();
            return;
        }
    }
    if !socket.may_recv()
        && !socket.can_recv()
        && !flow.guest_eof
        && matches!(
            socket.state(),
            tcp::State::CloseWait | tcp::State::LastAck | tcp::State::TimeWait
        )
    {
        let _ = flow.stream.shutdown(Shutdown::Write);
        flow.guest_eof = true;
    }
    if socket.can_send() && !flow.host_eof {
        let mut eof = false;
        let mut failed = false;
        let _ = socket.send(|data| match flow.stream.read(data) {
            Ok(0) => {
                eof = true;
                (0, ())
            }
            Ok(n) => {
                flow.since = Instant::now();
                (n, ())
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => (0, ()),
            Err(_) => {
                failed = true;
                (0, ())
            }
        });
        if failed {
            socket.abort();
            return;
        }
        flow.host_eof = eof;
    }
    if flow.host_eof && socket.may_send() {
        socket.close();
    }
}

fn endpoint(value: SocketAddrV4) -> IpEndpoint {
    IpEndpoint::new(IpAddress::Ipv4(*value.ip()), value.port())
}
fn visible(mut address: SocketAddrV4) -> SocketAddrV4 {
    if address.ip().is_loopback() {
        address.set_ip(GATEWAY);
    }
    address
}
fn ip(data: &[u8]) -> Ipv4Addr {
    Ipv4Addr::from(<[u8; 4]>::try_from(data).unwrap())
}
fn be16(data: &[u8], offset: usize) -> u16 {
    u16::from_be_bytes(data[offset..offset + 2].try_into().unwrap())
}
fn ether(mac: &[u8; 6], kind: u16) -> Vec<u8> {
    [&mac[..], &ROUTER_MAC, &kind.to_be_bytes()].concat()
}
fn checksum(data: &[u8]) -> u16 {
    let mut total: u32 = data
        .chunks(2)
        .map(|chunk| u32::from(chunk[0]) * 256 + u32::from(*chunk.get(1).unwrap_or(&0)))
        .sum();
    while total > 65535 {
        total = (total & 65535) + (total >> 16);
    }
    !(total as u16)
}
fn ip_frame(mac: [u8; 6], source: Ipv4Addr, dest: Ipv4Addr, protocol: u8, data: &[u8]) -> Vec<u8> {
    let mut frame = ether(&mac, 0x0800);
    let mut header = [0; 20];
    header[0] = 0x45;
    header[2..4].copy_from_slice(&((20 + data.len()) as u16).to_be_bytes());
    header[8] = 64;
    header[9] = protocol;
    header[12..16].copy_from_slice(&source.octets());
    header[16..20].copy_from_slice(&dest.octets());
    let sum = checksum(&header);
    header[10..12].copy_from_slice(&sum.to_be_bytes());
    frame.extend(header);
    frame.extend(data);
    frame
}
fn udp_frame(mac: [u8; 6], source: SocketAddrV4, dest: SocketAddrV4, payload: &[u8]) -> Vec<u8> {
    let mut data = Vec::with_capacity(8 + payload.len());
    data.extend(source.port().to_be_bytes());
    data.extend(dest.port().to_be_bytes());
    data.extend(((8 + payload.len()) as u16).to_be_bytes());
    data.extend([0, 0]);
    data.extend(payload);
    ip_frame(mac, *source.ip(), *dest.ip(), 17, &data)
}
fn dhcp(data: &[u8], mac: [u8; 6]) -> Option<Vec<u8>> {
    if data.len() < 240
        || data[0] != 1
        || data[1] != 1
        || data[2] != 6
        || data[28..34] != mac
        || data[236..240] != [99, 130, 83, 99]
    {
        return None;
    }
    let mut pos = 240;
    let mut kind = 0;
    let mut requested = None;
    let mut server = None;
    while let Some(&code) = data.get(pos) {
        pos += 1;
        if code == 255 {
            break;
        }
        if code == 0 {
            continue;
        }
        let len = usize::from(*data.get(pos)?);
        pos += 1;
        let content = data.get(pos..pos + len)?;
        pos += len;
        match (code, len) {
            (53, 1) => kind = content[0],
            (50, 4) => requested = Some(ip(content)),
            (54, 4) => server = Some(ip(content)),
            _ => {}
        }
    }
    if server.is_some_and(|id| id != GATEWAY) {
        return None;
    }
    let invalid = requested.is_some_and(|ip| ip != GUEST);
    let reply = match kind {
        1 => 2,
        3 if invalid => 6,
        3 | 8 => 5,
        _ => return None,
    };
    let mut response = vec![0; 240];
    response[0] = 2;
    response[1] = 1;
    response[2] = 6;
    response[4..8].copy_from_slice(&data[4..8]);
    response[10..12].copy_from_slice(&data[10..12]);
    if reply != 6 && kind != 8 {
        response[16..20].copy_from_slice(&GUEST.octets());
    }
    response[20..24].copy_from_slice(&GATEWAY.octets());
    response[28..34].copy_from_slice(&mac);
    response[236..240].copy_from_slice(&[99, 130, 83, 99]);
    response.extend([53, 1, reply, 54, 4]);
    response.extend(GATEWAY.octets());
    if reply != 6 {
        response.extend([1, 4, 255, 255, 255, 0, 3, 4]);
        response.extend(GATEWAY.octets());
        response.extend([6, 4]);
        response.extend(DNS.octets());
        response.extend([51, 4, 0, 0, 0x0e, 0x10]);
    }
    response.push(255);
    Some(response)
}

#[derive(Default)]
struct IpDevice {
    rx: VecDeque<Vec<u8>>,
    tx: VecDeque<Vec<u8>>,
}
struct Rx(Vec<u8>);
impl RxToken for Rx {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}
struct Tx<'a>(&'a mut VecDeque<Vec<u8>>);
impl TxToken for Tx<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut data = vec![0; len];
        let result = f(&mut data);
        push(self.0, data);
        result
    }
}
impl Device for IpDevice {
    type RxToken<'a> = Rx;
    type TxToken<'a> = Tx<'a>;
    fn receive(&mut self, _: SimTime) -> Option<(Rx, Tx<'_>)> {
        Some((Rx(self.rx.pop_front()?), Tx(&mut self.tx)))
    }
    fn transmit(&mut self, _: SimTime) -> Option<Tx<'_>> {
        (self.tx.len() < QUEUE).then_some(Tx(&mut self.tx))
    }
    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ip;
        caps.max_transmission_unit = 1500;
        caps
    }
}
