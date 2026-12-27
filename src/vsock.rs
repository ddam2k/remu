//! Modern VirtIO-vsock PCI transport backed by the Linux vhost-vsock device.
use crate::{
    boot::{p16, p32, p64},
    memory::Memory,
};
use anyhow::{Context, Result, ensure};
use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    sync::atomic::{AtomicU32, Ordering},
};
use vmm_sys_util::eventfd::EventFd;

pub(crate) const SLOT: u8 = 23;
pub(crate) const BAR_SIZE: u32 = 0x4000;
const VERSION_1: u64 = 1 << 32;
const MAX_QUEUE: u16 = 256;
const AGENT_PORT: u32 = 4050;
const MAX_MESSAGE: usize = 16 * 1024;
static NEXT_CID: AtomicU32 = AtomicU32::new(3);

// Linux vhost ioctl ABI, with fixed-width C layouts.
const fn ioctl_number(direction: u64, number: u64, size: usize) -> libc::c_ulong {
    ((direction << 30) | ((size as u64) << 16) | (0xaf << 8) | number) as _
}
fn write_ioctl<T>(fd: &File, number: u64, data: &T) -> io::Result<()> {
    let result = unsafe {
        libc::ioctl(
            fd.as_raw_fd(),
            ioctl_number(1, number, std::mem::size_of::<T>()),
            data,
        )
    };
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
fn simple_ioctl(fd: &File, number: u64) -> io::Result<()> {
    let result = unsafe { libc::ioctl(fd.as_raw_fd(), ioctl_number(0, number, 0)) };
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[repr(C)]
struct Region {
    guest: u64,
    size: u64,
    host: u64,
    flags: u64,
}
#[repr(C)]
struct MemoryTable {
    count: u32,
    padding: u32,
    regions: [Region; 3],
}
#[repr(C)]
struct RingState {
    index: u32,
    value: u32,
}
#[repr(C)]
struct RingFile {
    index: u32,
    fd: i32,
}
#[repr(C)]
struct RingAddr {
    index: u32,
    flags: u32,
    desc: u64,
    used: u64,
    avail: u64,
    log: u64,
}

#[derive(Clone, Copy)]
struct Queue {
    size: u16,
    enabled: bool,
    desc: u64,
    avail: u64,
    used: u64,
}
impl Default for Queue {
    fn default() -> Self {
        Self {
            size: MAX_QUEUE,
            enabled: false,
            desc: 0,
            avail: 0,
            used: 0,
        }
    }
}

pub(crate) struct Device {
    backend: File,
    cid: u32,
    features: u64,
    guest_features: u64,
    feature_select: u32,
    driver_select: u32,
    queue_select: u16,
    queues: [Queue; 3],
    status: u8,
    interrupt: bool,
    active: bool,
    kick: [EventFd; 2],
    call: [EventFd; 2],
}

impl Device {
    pub fn new() -> Result<Self> {
        let backend = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/vhost-vsock")
            .context("open /dev/vhost-vsock")?;
        simple_ioctl(&backend, 1).context("VHOST_SET_OWNER")?;
        let mut features = 0u64;
        let result =
            unsafe { libc::ioctl(backend.as_raw_fd(), ioctl_number(2, 0, 8), &mut features) };
        if result < 0 {
            return Err(io::Error::last_os_error().into());
        }
        // Only split queues and modern VirtIO are advertised.
        ensure!(features & VERSION_1 != 0, "vhost-vsock lacks modern VirtIO");
        let cid = loop {
            let cid = NEXT_CID.fetch_add(1, Ordering::Relaxed);
            ensure!((3..u32::MAX).contains(&cid), "vsock CID range exhausted");
            match write_ioctl(&backend, 0x60, &u64::from(cid)) {
                Ok(()) => break cid,
                Err(error) if error.raw_os_error() == Some(libc::EADDRINUSE) => continue,
                Err(error) => return Err(error).context("VHOST_VSOCK_SET_GUEST_CID"),
            }
        };
        Ok(Self {
            backend,
            cid,
            features: VERSION_1,
            guest_features: 0,
            feature_select: 0,
            driver_select: 0,
            queue_select: 0,
            queues: [Queue::default(); 3],
            status: 0,
            interrupt: false,
            active: false,
            kick: [
                EventFd::new(libc::EFD_NONBLOCK)?,
                EventFd::new(libc::EFD_NONBLOCK)?,
            ],
            call: [
                EventFd::new(libc::EFD_NONBLOCK)?,
                EventFd::new(libc::EFD_NONBLOCK)?,
            ],
        })
    }
    pub fn cid(&self) -> u32 {
        self.cid
    }
    pub fn interrupt(&self) -> bool {
        self.interrupt
    }
    pub(crate) fn call_events(&self) -> &[EventFd] {
        &self.call
    }
    pub fn poll(&mut self) {
        for event in &self.call {
            if event.read().is_ok() {
                self.interrupt = true;
            }
        }
    }

    /// Modern VirtIO MMIO registers backed by the same vhost queues as PCI.
    #[cfg(target_arch = "aarch64")]
    pub(crate) fn mmio_transport(
        &mut self,
        offset: usize,
        data: &mut [u8],
        write: bool,
        memory: &Memory,
    ) -> Result<()> {
        if offset >= 0x100 {
            return self.mmio(0x3000 + offset - 0x100, data, write, memory);
        }
        if data.len() != 4 {
            if !write {
                data.fill(0);
            }
            return Ok(());
        }
        if write {
            let value = u32::from_le_bytes(data.try_into().unwrap());
            let register = match offset {
                0x014 => Some((0, 4)),
                0x020 => Some((12, 4)),
                0x024 => Some((8, 4)),
                0x030 => Some((0x16, 2)),
                0x038 => Some((0x18, 2)),
                0x044 => Some((0x1c, 2)),
                0x070 => Some((0x14, 1)),
                0x080 => Some((0x20, 4)),
                0x084 => Some((0x24, 4)),
                0x090 => Some((0x28, 4)),
                0x094 => Some((0x2c, 4)),
                0x0a0 => Some((0x30, 4)),
                0x0a4 => Some((0x34, 4)),
                0x050 => {
                    if self.active && value < 2 {
                        self.kick[value as usize].write(1)?;
                    }
                    None
                }
                0x064 => {
                    if value & 1 != 0 {
                        self.interrupt = false;
                    }
                    None
                }
                _ => None,
            };
            if let Some((register, width)) = register {
                ensure!(
                    width != 2 || value <= u32::from(u16::MAX),
                    "vsock MMIO register value exceeds queue range"
                );
                self.common(register, &mut data[..width], true, memory)?;
            }
        } else {
            let queue = self.queues.get(self.queue_select as usize);
            let value = match offset {
                0x000 => 0x7472_6976,
                0x004 => 2,
                0x008 => 19,
                0x00c => 0x554d_4552,
                0x010 if self.feature_select < 2 => {
                    (self.features >> (self.feature_select * 32)) as u32
                }
                0x034 => queue.map_or(0, |_| u32::from(MAX_QUEUE)),
                0x044 => u32::from(queue.is_some_and(|queue| queue.enabled)),
                0x060 => u32::from(self.interrupt),
                0x070 => u32::from(self.status),
                _ => 0,
            };
            data.copy_from_slice(&value.to_le_bytes());
        }
        Ok(())
    }

    pub fn mmio(
        &mut self,
        offset: usize,
        data: &mut [u8],
        write: bool,
        memory: &Memory,
    ) -> Result<()> {
        match offset {
            0..=0x3f => self.common(offset, data, write, memory),
            0x1000..=0x1fff => {
                let index = (offset - 0x1000) / 4;
                if write && self.active && index < 2 {
                    self.kick[index].write(1)?;
                }
                if !write {
                    data.fill(0);
                }
                Ok(())
            }
            0x2000..=0x2fff => {
                if !write {
                    data.fill(0);
                    if offset == 0x2000 && !data.is_empty() {
                        data[0] = u8::from(std::mem::take(&mut self.interrupt));
                    }
                }
                Ok(())
            }
            0x3000..=0x3fff => {
                if !write {
                    let config = u64::from(self.cid).to_le_bytes();
                    for (i, byte) in data.iter_mut().enumerate() {
                        *byte = config.get(offset - 0x3000 + i).copied().unwrap_or(0);
                    }
                }
                Ok(())
            }
            _ => {
                if !write {
                    data.fill(0xff);
                }
                Ok(())
            }
        }
    }
    fn common(
        &mut self,
        offset: usize,
        data: &mut [u8],
        write: bool,
        memory: &Memory,
    ) -> Result<()> {
        if write {
            if data.len() > 8 {
                return Ok(());
            }
            let mut bytes = [0; 8];
            bytes[..data.len()].copy_from_slice(data);
            let value = u64::from_le_bytes(bytes);
            match (offset, data.len()) {
                (0, 4) => self.feature_select = value as u32,
                (8, 4) => self.driver_select = value as u32,
                (12, 4) if self.status & 8 == 0 && self.driver_select < 2 => {
                    let shift = self.driver_select * 32;
                    self.guest_features =
                        self.guest_features & !(u64::from(u32::MAX) << shift) | value << shift;
                }
                (0x14, 1) => {
                    if value == 0 {
                        if self.active {
                            write_ioctl(&self.backend, 0x61, &0i32)?;
                        }
                        self.active = false;
                        self.status = 0;
                        self.guest_features = 0;
                        self.interrupt = false;
                        self.queues = [Queue::default(); 3];
                    } else {
                        self.status = value as u8;
                        if self.guest_features & !self.features != 0 {
                            self.status &= !8;
                        }
                        if self.status & 4 != 0 && !self.active {
                            self.activate(memory)?;
                        }
                    }
                }
                (0x16, 2) => self.queue_select = value as u16,
                (0x18, 2) | (0x1c, 2) | (0x20..=0x37, 4 | 8) if !self.active => {
                    if let Some(queue) = self.queues.get_mut(self.queue_select as usize) {
                        match offset {
                            0x18 => queue.size = value as u16,
                            0x1c => queue.enabled = value & 1 != 0,
                            0x20 | 0x24 | 0x28 | 0x2c | 0x30 | 0x34 => {
                                let address = match offset {
                                    0x20 | 0x24 => &mut queue.desc,
                                    0x28 | 0x2c => &mut queue.avail,
                                    _ => &mut queue.used,
                                };
                                if data.len() == 8 {
                                    *address = value;
                                } else if offset & 4 == 0 {
                                    *address = *address & !0xffff_ffff | value;
                                } else {
                                    *address = *address & 0xffff_ffff | value << 32;
                                }
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        } else {
            let mut common = [0; 0x40];
            p32(
                &mut common,
                4,
                if self.feature_select < 2 {
                    (self.features >> (self.feature_select * 32)) as u32
                } else {
                    0
                },
            );
            p32(
                &mut common,
                12,
                if self.driver_select < 2 {
                    (self.guest_features >> (self.driver_select * 32)) as u32
                } else {
                    0
                },
            );
            p16(&mut common, 0x10, u16::MAX);
            p16(&mut common, 0x12, 3);
            common[0x14] = self.status;
            p16(&mut common, 0x16, self.queue_select);
            if let Some(queue) = self.queues.get(self.queue_select as usize) {
                p16(&mut common, 0x18, queue.size);
                p16(&mut common, 0x1a, u16::MAX);
                p16(&mut common, 0x1c, u16::from(queue.enabled));
                p16(&mut common, 0x1e, self.queue_select);
                p64(&mut common, 0x20, queue.desc);
                p64(&mut common, 0x28, queue.avail);
                p64(&mut common, 0x30, queue.used);
            }
            for (i, byte) in data.iter_mut().enumerate() {
                *byte = common.get(offset + i).copied().unwrap_or(0);
            }
        }
        Ok(())
    }
    fn activate(&mut self, memory: &Memory) -> Result<()> {
        ensure!(
            self.status & 8 != 0 && self.guest_features == VERSION_1,
            "vsock features not negotiated"
        );
        write_ioctl(&self.backend, 0, &self.guest_features)?;
        let mut table = MemoryTable {
            count: 0,
            padding: 0,
            regions: std::array::from_fn(|_| Region {
                guest: 0,
                size: 0,
                host: 0,
                flags: 0,
            }),
        };
        for (guest, offset, size, _) in memory
            .slots()
            .into_iter()
            .filter(|(_, _, _, readonly)| !readonly)
        {
            let region = table
                .regions
                .get_mut(table.count as usize)
                .context("too many vsock memory regions")?;
            *region = Region {
                guest,
                size: size as u64,
                host: memory.host(offset),
                flags: 0,
            };
            table.count += 1;
        }
        // VHOST_SET_MEM_TABLE encodes only the fixed eight-byte header size.
        let result =
            unsafe { libc::ioctl(self.backend.as_raw_fd(), ioctl_number(1, 3, 8), &table) };
        if result < 0 {
            return Err(io::Error::last_os_error().into());
        }
        for (index, queue) in self.queues.iter().take(2).enumerate() {
            ensure!(
                queue.enabled
                    && queue.size > 0
                    && queue.size <= MAX_QUEUE
                    && queue.size.is_power_of_two(),
                "invalid vsock queue"
            );
            let host = |address, size| {
                memory
                    .offset(address, size)
                    .map(|offset| memory.host(offset))
                    .context("vsock ring outside guest RAM")
            };
            let desc = host(queue.desc, 16 * queue.size as usize)?;
            let avail = host(queue.avail, 6 + 2 * queue.size as usize)?;
            let used = host(queue.used, 6 + 8 * queue.size as usize)?;
            let index = index as u32;
            write_ioctl(
                &self.backend,
                0x10,
                &RingState {
                    index,
                    value: queue.size.into(),
                },
            )?;
            write_ioctl(
                &self.backend,
                0x11,
                &RingAddr {
                    index,
                    flags: 0,
                    desc,
                    used,
                    avail,
                    log: 0,
                },
            )?;
            write_ioctl(&self.backend, 0x12, &RingState { index, value: 0 })?;
            write_ioctl(
                &self.backend,
                0x21,
                &RingFile {
                    index,
                    fd: self.call[index as usize].as_raw_fd(),
                },
            )?;
            write_ioctl(
                &self.backend,
                0x20,
                &RingFile {
                    index,
                    fd: self.kick[index as usize].as_raw_fd(),
                },
            )?;
        }
        write_ioctl(&self.backend, 0x61, &1i32)?;
        self.active = true;
        Ok(())
    }
}
impl Drop for Device {
    fn drop(&mut self) {
        if self.active {
            let _ = write_ioctl(&self.backend, 0x61, &0i32);
        }
    }
}

pub(crate) fn pci_config() -> Vec<u8> {
    let mut config = vec![0; 256];
    p32(&mut config, 0, 0x10531af4); // device type 19
    p32(&mut config, 0x10, 0xf0110000);
    p32(&mut config, 0x2c, 0x00131af4);
    config[4] = 6;
    config[6] = 0x10;
    config[8] = 1;
    config[0xb] = 2;
    config[0x34] = 0x40;
    config[0x3c] = 10;
    config[0x3d] = 1;
    for (at, next, kind, offset) in [
        (0x40, 0x50, 1, 0),
        (0x50, 0x64, 2, 0x1000),
        (0x64, 0x74, 3, 0x2000),
        (0x74, 0, 4, 0x3000),
    ] {
        config[at] = 9;
        config[at + 1] = next;
        config[at + 2] = if kind == 2 { 20 } else { 16 };
        config[at + 3] = kind;
        p32(&mut config, at + 8, offset);
        p32(&mut config, at + 12, 0x1000);
        if kind == 2 {
            p32(&mut config, at + 16, 4);
        }
    }
    config
}

fn connect(cid: u32) -> Result<File> {
    ensure!(cid >= 3 && cid != u32::MAX, "invalid guest CID");
    let fd = unsafe { libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error().into());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let timeout = libc::timeval {
        tv_sec: 10,
        tv_usec: 0,
    };
    for option in [libc::SO_RCVTIMEO, libc::SO_SNDTIMEO] {
        if unsafe {
            libc::setsockopt(
                fd.as_raw_fd(),
                libc::SOL_SOCKET,
                option,
                (&timeout as *const libc::timeval).cast(),
                std::mem::size_of_val(&timeout) as _,
            )
        } < 0
        {
            return Err(io::Error::last_os_error().into());
        }
    }
    let mut address: libc::sockaddr_vm = unsafe { std::mem::zeroed() };
    address.svm_family = libc::AF_VSOCK as _;
    address.svm_cid = cid;
    address.svm_port = AGENT_PORT;
    if unsafe {
        libc::connect(
            fd.as_raw_fd(),
            (&address as *const libc::sockaddr_vm).cast(),
            std::mem::size_of_val(&address) as _,
        )
    } < 0
    {
        return Err(io::Error::last_os_error()).context("connect guest agent");
    }
    Ok(File::from(fd))
}

pub(crate) fn request(cid: u32, command: serde_json::Value) -> Result<serde_json::Value> {
    let mut stream = connect(cid)?;
    let (value, _) = exchange(&mut stream, &crate::api::random_id()?, &command)?;
    Ok(value)
}

/// Only read-only statistics may be replayed after a guest closes a connection.
pub(crate) enum Metric {
    Memory,
    Processes,
}

#[derive(Default)]
pub(crate) struct Metrics {
    stream: Option<(u32, File)>,
}

impl Metrics {
    pub(crate) fn request(&mut self, cid: u32, metric: Metric) -> Result<serde_json::Value> {
        self.request_with(cid, metric, connect)
    }

    fn request_with(
        &mut self,
        cid: u32,
        metric: Metric,
        open: impl FnOnce(u32) -> Result<File>,
    ) -> Result<serde_json::Value> {
        let kind = match metric {
            Metric::Memory => "memory",
            Metric::Processes => "processes",
        };
        let command = serde_json::json!({"type":kind});
        let id = crate::api::random_id()?;
        let reused = if let Some((previous_cid, mut stream)) = self.stream.take()
            && previous_cid == cid
            && let Ok((result, keep_alive)) = exchange(&mut stream, &id, &command)
        {
            Some((stream, result, keep_alive))
        } else {
            None
        };
        let (stream, result, keep_alive) = if let Some(reused) = reused {
            reused
        } else {
            let mut stream = open(cid)?;
            let (result, keep_alive) = exchange(&mut stream, &id, &command)?;
            (stream, result, keep_alive)
        };
        if keep_alive {
            self.stream = Some((cid, stream));
        }
        Ok(result)
    }
}

fn exchange(
    stream: &mut (impl Read + Write),
    id: &str,
    command: &serde_json::Value,
) -> Result<(serde_json::Value, bool)> {
    let mut body = vec![0; 4];
    serde_json::to_writer(&mut body, &serde_json::json!({"id":id,"command":command}))?;
    let size = body.len() - 4;
    ensure!(size <= MAX_MESSAGE, "guest agent request too large");
    body[..4].copy_from_slice(&(size as u32).to_be_bytes());
    stream.write_all(&body)?;
    let mut length = [0; 4];
    stream.read_exact(&mut length)?;
    let length = u32::from_be_bytes(length) as usize;
    let limit = if command["type"] == "processes" {
        1024 * 1024
    } else {
        MAX_MESSAGE
    };
    ensure!(
        length > 0 && length <= limit,
        "invalid agent response length"
    );
    let mut response = vec![0; length];
    stream.read_exact(&mut response)?;
    let mut response: serde_json::Value = serde_json::from_slice(&response)?;
    ensure!(response["id"] == id, "guest agent response ID mismatch");
    ensure!(response["ok"] == true, "guest agent: {}", response["error"]);
    let keep_alive = response["keep_alive"] == true;
    Ok((response["result"].take(), keep_alive))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn modern_pci_transport_has_distinct_bar_and_capabilities() {
        let config = pci_config();
        assert_eq!(&config[..4], &[0xf4, 0x1a, 0x53, 0x10]);
        assert_eq!(config[0x34], 0x40);
        assert_eq!(config[0x75], 0);
        assert_eq!(ioctl_number(1, 0x60, 8), 0x4008af60);
    }

    #[test]
    fn metrics_reuse_and_reconnect_with_legacy_fallback() -> Result<()> {
        use std::os::unix::net::UnixStream;
        fn peer(replies: &'static [bool]) -> Result<File> {
            let (client, mut server) = UnixStream::pair()?;
            std::thread::spawn(move || {
                for &keep in replies {
                    let mut length = [0; 4];
                    server.read_exact(&mut length).unwrap();
                    let mut body = vec![0; u32::from_be_bytes(length) as usize];
                    server.read_exact(&mut body).unwrap();
                    let req: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    let mut reply = serde_json::json!({
                        "id":req["id"],"ok":true,"result":req["command"]["type"]
                    });
                    if keep {
                        reply["keep_alive"] = true.into();
                    }
                    let data = serde_json::to_vec(&reply).unwrap();
                    server
                        .write_all(&(data.len() as u32).to_be_bytes())
                        .unwrap();
                    server.write_all(&data).unwrap();
                }
            });
            Ok(File::from(OwnedFd::from(client)))
        }
        let mut client = Metrics::default();
        assert_eq!(
            client.request_with(3, Metric::Memory, |_| peer(&[true, true]))?,
            "memory"
        );
        assert_eq!(
            client.request_with(3, Metric::Processes, |_| panic!(
                "unexpected new connection"
            ))?,
            "processes"
        );
        // The previous peer closed its socket. A legacy agent omits keep_alive.
        assert_eq!(
            client.request_with(3, Metric::Memory, |_| peer(&[false]))?,
            "memory"
        );
        assert!(client.stream.is_none());
        client.request_with(3, Metric::Memory, |_| peer(&[true]))?;
        client.request_with(4, Metric::Processes, |_| peer(&[true]))?;
        assert_eq!(client.stream.as_ref().unwrap().0, 4);
        Ok(())
    }

    #[test]
    fn client_validates_response_id_and_frame_size() -> Result<()> {
        use std::os::unix::net::UnixStream;
        let (mut host, mut guest) = UnixStream::pair()?;
        let worker = std::thread::spawn(move || {
            let mut length = [0; 4];
            guest.read_exact(&mut length).unwrap();
            let mut payload = vec![0; u32::from_be_bytes(length) as usize];
            guest.read_exact(&mut payload).unwrap();
            let request: serde_json::Value = serde_json::from_slice(&payload).unwrap();
            assert_eq!(request["command"]["type"], "hello");
            let response =
                serde_json::to_vec(&serde_json::json!({"id":"other-id","ok":true,"result":{}}))
                    .unwrap();
            guest
                .write_all(&(response.len() as u32).to_be_bytes())
                .unwrap();
            guest.write_all(&response).unwrap();
        });
        assert!(
            exchange(
                &mut host,
                "request-id",
                &serde_json::json!({"type":"hello"})
            )
            .is_err()
        );
        worker.join().unwrap();
        Ok(())
    }
}
