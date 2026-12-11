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
use anyhow::{Context, Result, ensure};
use std::{
    collections::VecDeque,
    fs::{File, OpenOptions},
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream},
    os::fd::{AsRawFd, RawFd},
    os::unix::fs::OpenOptionsExt,
    process::{Child, Command, Stdio},
    sync::Arc,
    time::Duration,
};

const MAX: usize = 1518;
const QUEUE: usize = 256;
pub(crate) const MAX_NICS: usize = 8;

#[derive(Clone, Copy)]
pub struct Forward {
    pub tcp: bool,
    pub host: SocketAddrV4,
    pub guest: SocketAddrV4,
}

pub fn forward(text: &str) -> Result<Forward> {
    let (protocol, rule) = text
        .split_once(':')
        .context("expected protocol:host-port-guest-port")?;
    ensure!(
        matches!(protocol, "tcp" | "udp"),
        "forward protocol must be tcp or udp"
    );
    let (host, guest) = rule
        .split_once('-')
        .context("missing port forwarding destination")?;
    fn address(text: &str, default: Ipv4Addr) -> Result<SocketAddrV4> {
        let (ip, port) = text.split_once(':').unwrap_or(("", text));
        let port: u16 = port.parse().context("invalid forwarding port")?;
        ensure!(port != 0, "forwarding port cannot be zero");
        Ok(SocketAddrV4::new(
            if ip.is_empty() {
                default
            } else {
                ip.parse().context("invalid forwarding IPv4 address")?
            },
            port,
        ))
    }
    Ok(Forward {
        tcp: protocol == "tcp",
        host: address(host, Ipv4Addr::LOCALHOST)?,
        guest: address(guest, Ipv4Addr::UNSPECIFIED)?,
    })
}
pub(crate) fn mode(request: &Request) -> &str {
    if request.network.is_empty() {
        "lan"
    } else {
        &request.network
    }
}
pub fn bridge_mode(request: &Request) -> bool {
    mode(request) == "bridge"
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
    for rule in &request.hostfwd {
        forward(rule)?;
    }
    if no_network {
        ensure!(
            request.hostfwd.is_empty(),
            "port forwarding requires networking"
        );
    }
    if !bridge_mode(request) {
        ensure!(
            request.bridge_link.is_empty()
                && request.bridge_interface.is_empty()
                && request.bridge_key.is_empty()
                && request.bridge_helper.is_empty(),
            "bridge options require network=bridge"
        );
    }
    let lans = lan_requests(request)?;
    let mode = mode(request);
    ensure!(
        !request.lan_nat || mode == "lan",
        "LAN NAT requires network=lan"
    );
    match mode {
        "lan" => {
            ensure!(
                !no_network || (request.lan.is_empty() && request.lans.is_empty()),
                "LAN networking cannot be disabled"
            );
            ensure!(
                request.hostfwd.is_empty() || lans.first().is_some_and(|lan| lan.nat),
                "host port forwarding requires NAT on the primary LAN"
            );
        }
        "bridge" => {
            ensure!(lans.is_empty(), "LAN attachments require network=lan");
            ensure!(
                !no_network && request.hostfwd.is_empty(),
                "bridge networking cannot be disabled or use port forwarding"
            );
            ensure!(
                request.bridge_interface.is_empty() != request.bridge_link.is_empty(),
                "provide exactly one TAP interface or bridge link"
            );
            if !request.bridge_link.is_empty() {
                loopback(&request.bridge_link)?;
                ensure!(!request.bridge_key.is_empty(), "bridge link requires a key");
            } else {
                ensure!(
                    request.bridge_helper.is_empty() && request.bridge_key.is_empty(),
                    "bridge key and helper require a bridge link"
                );
                ensure!(
                    request.bridge_interface.len() < libc::IFNAMSIZ
                        && request
                            .bridge_interface
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')),
                    "invalid TAP interface name"
                );
            }
        }
        _ => anyhow::bail!("network must be lan or bridge"),
    }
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

fn loopback(address: &str) -> Result<SocketAddr> {
    let addr: SocketAddr = address.parse().context("expected 127.0.0.1:port")?;
    ensure!(
        addr.ip() == Ipv4Addr::LOCALHOST && addr.port() != 0,
        "bridge link must be on 127.0.0.1"
    );
    Ok(addr)
}

pub struct Network {
    backend: Backend,
    rx: VecDeque<Vec<u8>>,
    counters: Arc<stats::Counters>,
}
enum Backend {
    Lan {
        port: Arc<LanPort>,
        tcp: Option<Box<virtual_tcp::VirtualTcp<()>>>,
        nat: Option<Box<nat::Nat>>,
    },
    Tap(File),
    Link(Link),
}
impl Network {
    pub fn open(request: &Request, disabled: bool, mac: [u8; 6]) -> Result<Option<Self>> {
        if !disabled {
            ensure!(
                lan_requests(request)?.is_empty(),
                "LAN attachments need a remud LAN membership"
            );
        }
        Self::open_primary(request, disabled, mac)
    }

    pub(crate) fn open_primary(
        request: &Request,
        disabled: bool,
        mac: [u8; 6],
    ) -> Result<Option<Self>> {
        validate(request, disabled)?;
        if disabled {
            return Ok(None);
        }
        ensure!(
            mode(request) != "lan",
            "LAN mode needs a remud LAN membership"
        );
        let backend = if !request.bridge_interface.is_empty() {
            let name = &request.bridge_interface;
            ensure!(
                std::path::Path::new(&format!("/sys/class/net/{name}/tun_flags")).is_file(),
                "TAP {name} must already exist"
            );
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open("/dev/net/tun")?;
            let mut request = unsafe { std::mem::zeroed::<libc::ifreq>() };
            for (dest, src) in request.ifr_name.iter_mut().zip(name.bytes()) {
                *dest = src as libc::c_char;
            }
            request.ifr_ifru.ifru_flags = (libc::IFF_TAP | libc::IFF_NO_PI) as libc::c_short;
            if unsafe { libc::ioctl(file.as_raw_fd(), 0x400454ca, &request) } != 0 {
                return Err(std::io::Error::last_os_error())
                    .with_context(|| format!("attach TAP {name}"));
            }
            Backend::Tap(file)
        } else {
            Backend::Link(Link::open(request, mac)?)
        };
        Ok(Some(Self {
            backend,
            rx: VecDeque::new(),
            counters: Arc::default(),
        }))
    }
    pub(crate) fn lan(port: Arc<LanPort>, hostfwd: &[String]) -> Result<Self> {
        let nat = if port.lease.nat && !port.shared_nat() {
            let (router_mac, gateway) = port.nat_gateway().unwrap();
            let (_, prefix, _) = port.proxy_endpoint();
            Some(Box::new(nat::Nat::new(
                port.mac(),
                router_mac,
                gateway,
                port.lease.address,
                prefix,
                hostfwd,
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
        })
    }

    pub(crate) fn monitor(&self) -> NetworkMonitor {
        let network = match &self.backend {
            Backend::Lan { .. } => "lan",
            Backend::Tap(_) | Backend::Link(_) => "bridge",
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
            _ => None,
        }
    }

    pub fn send(&mut self, frame: &[u8]) -> bool {
        if !(14..=MAX).contains(&frame.len()) {
            return false;
        }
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
            Backend::Tap(tap) => tap.write(frame).is_ok_and(|n| n == frame.len()),
            Backend::Link(link) => link.send(frame),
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
            _ => {}
        }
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
            Backend::Tap(tap) => {
                let mut data = [0; MAX + 1];
                for _ in 0..64 {
                    match tap.read(&mut data) {
                        Ok(n) if (14..=MAX).contains(&n) => push(&mut self.rx, data[..n].to_vec()),
                        _ => break,
                    }
                }
            }
            Backend::Link(link) => link.poll(&mut self.rx),
        }
    }
    pub fn receive(&mut self, out: &mut [u8]) -> Option<usize> {
        let len = if let Some(frame) = self.rx.pop_front() {
            out.get_mut(..frame.len())?.copy_from_slice(&frame);
            frame.len()
        } else {
            match &self.backend {
                Backend::Lan { port, .. } => port.receive(out),
                _ => None,
            }?
        };
        self.counters.received(len);
        Some(len)
    }
}

fn push(queue: &mut VecDeque<Vec<u8>>, packet: Vec<u8>) {
    if queue.len() < QUEUE {
        queue.push_back(packet);
    }
}

struct Link {
    reader: Box<dyn Read + Send>,
    writer: Box<dyn Write + Send>,
    child: Option<Child>,
    read_buffer: Vec<u8>,
    pending: VecDeque<Vec<u8>>,
    offset: usize,
    closed: bool,
}

impl Link {
    fn open(request: &Request, mac: [u8; 6]) -> Result<Self> {
        let addr = loopback(&request.bridge_link)?;
        let key = std::fs::read(&request.bridge_key)?;
        ensure!(key.len() == 32, "bridge key must contain 32 bytes");
        let (reader, writer, child): (Box<dyn Input>, Box<dyn Output>, _) =
            if request.bridge_helper.is_empty() {
                let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))?;
                stream.set_nodelay(true)?;
                (Box::new(stream.try_clone()?), Box::new(stream), None)
            } else {
                let mut child = Command::new(&request.bridge_helper)
                    .arg("-bridge-stdio")
                    .arg(addr.to_string())
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .spawn()
                    .context("start bridge relay")?;
                (
                    Box::new(child.stdout.take().unwrap()),
                    Box::new(child.stdin.take().unwrap()),
                    Some(child),
                )
            };
        let reader_fd = reader.as_raw_fd();
        let writer_fd = writer.as_raw_fd();
        let mut link = Self {
            reader,
            writer,
            child,
            read_buffer: Vec::new(),
            pending: VecDeque::new(),
            offset: 0,
            closed: false,
        };
        link.writer.write_all(&[key, mac.to_vec()].concat())?;
        let mut pollfd = libc::pollfd {
            fd: reader_fd,
            events: libc::POLLIN,
            revents: 0,
        };
        ensure!(
            unsafe { libc::poll(&mut pollfd, 1, 5000) } > 0,
            "bridge handshake timed out"
        );
        let mut ack = [0];
        link.reader.read_exact(&mut ack)?;
        ensure!(ack[0] == 1, "bridge rejected key or MAC");
        set_nonblocking(reader_fd)?;
        set_nonblocking(writer_fd)?;
        Ok(link)
    }
    fn send(&mut self, frame: &[u8]) -> bool {
        if self.closed || self.pending.len() >= QUEUE {
            return false;
        }
        let mut data = (frame.len() as u16).to_le_bytes().to_vec();
        data.extend_from_slice(frame);
        self.pending.push_back(data);
        self.flush();
        !self.closed
    }
    fn flush(&mut self) {
        while !self.closed
            && let Some(packet) = self.pending.front()
        {
            match self.writer.write(&packet[self.offset..]) {
                Ok(0) => {
                    self.closed = true;
                }
                Ok(n) => {
                    self.offset += n;
                    if self.offset == packet.len() {
                        self.pending.pop_front();
                        self.offset = 0;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => self.closed = true,
            }
        }
    }
    fn poll(&mut self, queue: &mut VecDeque<Vec<u8>>) {
        self.flush();
        let mut data = [0; 4096];
        for _ in 0..64 {
            if self.closed {
                break;
            }
            match self.reader.read(&mut data) {
                Ok(0) => self.closed = true,
                Ok(n) => {
                    self.read_buffer.extend_from_slice(&data[..n]);
                    while self.read_buffer.len() >= 2 {
                        let len =
                            u16::from_le_bytes(self.read_buffer[..2].try_into().unwrap()) as usize;
                        if !(14..=MAX).contains(&len) {
                            self.closed = true;
                            break;
                        }
                        if self.read_buffer.len() < 2 + len {
                            break;
                        }
                        push(queue, self.read_buffer[2..2 + len].to_vec());
                        self.read_buffer.drain(..2 + len);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => self.closed = true,
            }
        }
    }
}
impl Drop for Link {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
trait Input: Read + Send + AsRawFd {}
impl<T: Read + Send + AsRawFd> Input for T {}
trait Output: Write + Send + AsRawFd {}
impl<T: Write + Send + AsRawFd> Output for T {}
fn set_nonblocking(fd: RawFd) -> Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}
