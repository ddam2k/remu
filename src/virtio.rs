use crate::{
    boot::{le16, le32, le64, p32, p64},
    disk::Disk,
    memory::{Memory, PAGE},
    net::Network,
};
use serde::{Deserialize, Serialize};

const SIZE: u16 = 256;
const AVAIL: u64 = 4096;
const USED: u64 = 8192;
const RING_LEN: usize = USED as usize + 4 + 8 * SIZE as usize;
const MAX_FRAME: usize = 1518;
const NET_HEADER: usize = 10;
const REPORTING: u32 = 1 << 5;
const POISON: u32 = 1 << 4;
const FLUSH: u32 = 1 << 9;

#[derive(Clone, Copy, Default, Serialize, Deserialize)]
struct Queue {
    page: u32,
    last: u16,
}

#[derive(Clone, Copy)]
struct Descriptor {
    addr: u64,
    len: usize,
    write: bool,
}

impl Queue {
    fn base(self) -> u64 {
        u64::from(self.page) * PAGE as u64
    }

    fn available(self, memory: &Memory) -> u16 {
        if self.page == 0 || memory.offset(self.base(), RING_LEN).is_none() {
            return 0;
        }
        let word = memory.load_ring(self.base() + AVAIL).unwrap_or(0);
        let count = ((word >> 16) as u16).wrapping_sub(self.last);
        if count <= SIZE { count } else { 0 }
    }

    fn head(self, memory: &Memory) -> u16 {
        let mut head = [0; 2];
        memory.read(
            self.base() + AVAIL + 4 + 2 * u64::from(self.last % SIZE),
            &mut head,
        );
        u16::from_le_bytes(head)
    }

    fn descriptors(self, memory: &Memory, mut head: u16, max: usize) -> Option<Vec<Descriptor>> {
        let mut chain = Vec::new();
        let mut seen = [false; SIZE as usize];
        for _ in 0..max {
            if head >= SIZE || seen[head as usize] {
                return None;
            }
            seen[head as usize] = true;
            let mut raw = [0; 16];
            if !memory.read(self.base() + 16 * u64::from(head), &mut raw) {
                return None;
            }
            let flags = le16(&raw, 12);
            let len = le32(&raw, 8) as usize;
            let addr = le64(&raw, 0);
            if flags & !3 != 0 || (len != 0 && memory.offset(addr, len).is_none()) {
                return None;
            }
            chain.push(Descriptor {
                addr,
                len,
                write: flags & 2 != 0,
            });
            if flags & 1 == 0 {
                return Some(chain);
            }
            head = le16(&raw, 14);
        }
        None
    }

    fn complete(&mut self, memory: &mut Memory, head: u16, len: u32) -> bool {
        let mut entry = [0; 8];
        p32(&mut entry, 0, u32::from(head));
        p32(&mut entry, 4, len);
        memory.write(
            self.base() + USED + 4 + 8 * u64::from(self.last % SIZE),
            &entry,
        );
        self.last = self.last.wrapping_add(1);
        memory.store_ring(self.base() + USED, u32::from(self.last) << 16);
        memory
            .load_ring(self.base() + AVAIL)
            .is_some_and(|word| word & 1 == 0)
    }
}

#[derive(Clone, Copy)]
pub enum Kind {
    Block,
    Network,
    Balloon,
}

#[derive(Default, Serialize, Deserialize)]
pub struct Virtio {
    queues: [Queue; 3],
    selected: u16,
    features: u32,
    status: u8,
    pub interrupt: u8,
    balloon: [u8; 16],
    pub reported_pages: u64,
}

impl Virtio {
    #[allow(clippy::too_many_arguments)]
    pub fn io(
        &mut self,
        kind: Kind,
        offset: usize,
        width: usize,
        value: u32,
        write: bool,
        memory: &mut Memory,
        disk: Option<&mut Disk>,
        net: Option<&mut Network>,
        mac: &mut [u8; 6],
        command: u8,
    ) -> u32 {
        if offset >= 20 {
            let mut config = [0; 16];
            let bytes = match kind {
                Kind::Block => {
                    if let Some(disk) = disk {
                        p64(&mut config, 0, disk.len / 512);
                    }
                    p32(&mut config, 8, 128 << 10);
                    p32(&mut config, 12, 126);
                    &mut config[..]
                }
                Kind::Network => &mut mac[..],
                Kind::Balloon => &mut self.balloon[..],
            };
            let mut output = [0; 4];
            for (i, out) in output[..width].iter_mut().enumerate() {
                let index = offset - 20 + i;
                if let Some(byte) = bytes.get_mut(index) {
                    if write
                        && (matches!(kind, Kind::Network)
                            || matches!(kind, Kind::Balloon)
                                && ((4..8).contains(&index)
                                    || index >= 12 && self.features & POISON != 0))
                    {
                        *byte = value.to_le_bytes()[i];
                    }
                    *out = *byte;
                }
            }
            return u32::from_le_bytes(output);
        }
        let features = match kind {
            Kind::Block => (1 << 1) | (1 << 2) | FLUSH,
            Kind::Network => 1 << 5,
            Kind::Balloon => POISON | REPORTING,
        };
        let nr = match kind {
            Kind::Block => 1,
            Kind::Network => 2,
            Kind::Balloon => {
                if self.features & REPORTING != 0 {
                    3
                } else {
                    2
                }
            }
        };
        match (offset, width) {
            (0, 4) => features,
            (4, 4) => {
                if write {
                    self.features = value & features;
                }
                self.features
            }
            (8, 4) if self.selected < nr => {
                let queue = &mut self.queues[self.selected as usize];
                if write {
                    *queue = Queue {
                        page: value,
                        last: 0,
                    };
                }
                queue.page
            }
            (12, 2) if self.selected < nr => u32::from(SIZE),
            (14, 2) => {
                if write {
                    self.selected = value as u16;
                }
                u32::from(self.selected)
            }
            (16, 2) if write => {
                if value < u32::from(nr) && self.ready(command) {
                    match kind {
                        Kind::Block => {
                            if let Some(disk) = disk {
                                self.block(memory, disk);
                            }
                        }
                        Kind::Network => {
                            if value == 1
                                && let Some(net) = net
                            {
                                self.tx(memory, net);
                            }
                        }
                        Kind::Balloon => self.report(memory, value as usize),
                    }
                }
                0
            }
            (18, 1) => {
                if write {
                    if value == 0 {
                        *self = Self {
                            reported_pages: self.reported_pages,
                            ..Self::default()
                        };
                    } else {
                        self.status = value as u8;
                    }
                }
                u32::from(self.status)
            }
            (19, 1) if !write => u32::from(std::mem::take(&mut self.interrupt)),
            _ => 0,
        }
    }

    fn ready(&self, command: u8) -> bool {
        self.status & 0xc4 == 4 && command & 4 != 0
    }

    fn block(&mut self, memory: &mut Memory, disk: &mut Disk) {
        let queue = &mut self.queues[0];
        for _ in 0..queue.available(memory) {
            let head = queue.head(memory);
            let length = queue.descriptors(memory, head, 128).map_or(0, |entries| {
                block_request(memory, disk, self.features, &entries)
            });
            self.interrupt |= u8::from(queue.complete(memory, head, length));
        }
    }

    fn tx(&mut self, memory: &mut Memory, network: &mut Network) {
        let queue = &mut self.queues[1];
        for _ in 0..queue.available(memory) {
            let head = queue.head(memory);
            if let Some(chain) = queue.descriptors(memory, head, SIZE as usize)
                && chain.iter().all(|d| !d.write)
            {
                let len: usize = chain.iter().map(|d| d.len).sum();
                if (NET_HEADER + 14..=NET_HEADER + MAX_FRAME).contains(&len) {
                    let mut packet = [0; MAX_FRAME + NET_HEADER];
                    let mut offset = 0;
                    for descriptor in &chain {
                        memory.read(
                            descriptor.addr,
                            &mut packet[offset..offset + descriptor.len],
                        );
                        offset += descriptor.len;
                    }
                    network.send(&packet[NET_HEADER..len]);
                }
            }
            self.interrupt |= u8::from(queue.complete(memory, head, 0));
        }
    }

    pub fn rx(&mut self, memory: &mut Memory, network: &mut Network, command: u8) {
        if !self.ready(command) {
            return;
        }
        let queue = &mut self.queues[0];
        let mut packet = [0; NET_HEADER + MAX_FRAME];
        for _ in 0..queue.available(memory).min(64) {
            let head = queue.head(memory);
            let mut written = 0;
            if let Some(chain) = queue.descriptors(memory, head, SIZE as usize)
                && chain.iter().all(|d| d.write)
            {
                let capacity: usize = chain.iter().map(|d| d.len).sum();
                if capacity >= NET_HEADER + 14 {
                    let Some(length) = network.receive(&mut packet[NET_HEADER..]) else {
                        break;
                    };
                    if NET_HEADER + length <= capacity {
                        let len = NET_HEADER + length;
                        for descriptor in &chain {
                            let count = (len - written).min(descriptor.len);
                            if count == 0 {
                                continue;
                            }
                            memory.write(descriptor.addr, &packet[written..written + count]);
                            written += count;
                        }
                    }
                }
            }
            self.interrupt |= u8::from(queue.complete(memory, head, written as u32));
        }
    }

    fn report(&mut self, memory: &mut Memory, index: usize) {
        let rings = self.queues;
        let queue = &mut self.queues[index];
        for _ in 0..queue.available(memory) {
            let head = queue.head(memory);
            if index == 2
                && self.features & REPORTING != 0
                && le32(&self.balloon, 12) == 0
                && let Some(chain) = queue.descriptors(memory, head, SIZE as usize)
                && chain.iter().all(|item| {
                    item.write
                        && item.addr >= 0x100000
                        && item.addr.is_multiple_of(PAGE as u64)
                        && item.len != 0
                        && item.len.is_multiple_of(PAGE)
                        && rings.iter().all(|ring| {
                            ring.page == 0
                                || item.addr + item.len as u64 <= ring.base()
                                || ring.base() + RING_LEN as u64 <= item.addr
                        })
                })
            {
                for item in chain {
                    if memory.reclaim(item.addr, item.len).is_ok() {
                        self.reported_pages += (item.len / PAGE) as u64;
                    }
                }
            }
            self.interrupt |= u8::from(queue.complete(memory, head, 0));
        }
    }
}

fn block_request(
    memory: &mut Memory,
    disk: &mut Disk,
    features: u32,
    entries: &[Descriptor],
) -> u32 {
    let [header, body @ .., status] = entries else {
        return 0;
    };
    if !status.write || status.len == 0 {
        return 0;
    }
    let mut request = [0; 16];
    if header.write || header.len != 16 || !memory.read(header.addr, &mut request) {
        memory.write(status.addr, &[1]);
        return 1;
    }
    let operation = le32(&request, 0);
    let mut used = 1;
    let result = match operation {
        0 | 1 => {
            let read = operation == 0;
            let total: usize = body.iter().map(|d| d.len).sum();
            let offset = le64(&request, 8).checked_mul(512);
            if !body.iter().all(|d| d.write == read)
                || total == 0
                || !total.is_multiple_of(512)
                || total > 32 << 20
                || !offset.is_some_and(|n| n <= disk.len && total as u64 <= disk.len - n)
            {
                1
            } else {
                let mut offset = offset.unwrap();
                let mut buffer = vec![0; body.iter().map(|d| d.len).max().unwrap_or(0)];
                let mut failed = false;
                for descriptor in body {
                    let data = &mut buffer[..descriptor.len];
                    if read {
                        if disk.read(offset, data).is_err() || !memory.write(descriptor.addr, data)
                        {
                            failed = true;
                            break;
                        }
                        used += descriptor.len as u32;
                    } else if !memory.read(descriptor.addr, data)
                        || disk.write(offset, data).is_err()
                    {
                        failed = true;
                        break;
                    }
                    offset += descriptor.len as u64;
                }
                u8::from(failed || !read && features & FLUSH == 0 && disk.flush().is_err())
            }
        }
        4 => u8::from(!body.is_empty() || disk.flush().is_err()),
        8 if body.len() == 1 && body[0].write && body[0].len >= 20 => {
            memory.write(body[0].addr, b"remu-virtio-disk\0\0\0\0");
            used += 20;
            0
        }
        8 => 1,
        _ => 2,
    };
    memory.write(status.addr, &[result]);
    used
}
