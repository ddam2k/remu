use crate::{
    boot::{le16, le32, le64, p32, p64},
    disk::{BLOCK, Disk},
    memory::{Memory, PAGE},
    net::Network,
};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{Ordering, fence};

const SIZE: u16 = 256;
pub(crate) const BLOCK_SEGMENTS: usize = SIZE as usize - 2;
const MAX_FRAME: usize = 1518;
const NET_HEADER: usize = 10;
const BALLOON_STATS: u32 = 1 << 1;
const REPORTING: u32 = 1 << 5;
const STAT_SIZE: usize = 10;
const STAT_MEMTOTAL: u16 = 5;
const STAT_MEMAVAILABLE: u16 = 6;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct MemoryUsage {
    pub used_bytes: u64,
    pub total_bytes: u64,
}

impl MemoryUsage {
    pub fn percent(self) -> f64 {
        self.used_bytes as f64 * 100.0 / self.total_bytes as f64
    }
}
const POISON: u32 = 1 << 4;
const FLUSH: u32 = 1 << 9;
const DISCARD: u32 = 1 << 13;
const EVENT_IDX: u32 = 1 << 29;
const DISCARD_REQUEST: u32 = 11;
const MAX_DISCARD_SECTORS: u32 = (32 << 20) / 512;
const DISCARD_SEGMENT_SIZE: usize = 16;

#[derive(Clone, Copy, Default, Serialize, Deserialize)]
struct Queue {
    page: u32,
    last: u16,
    #[cfg_attr(
        target_arch = "aarch64",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    #[cfg_attr(not(target_arch = "aarch64"), serde(skip))]
    layout: Option<QueueLayout>,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
struct QueueLayout {
    size: u16,
    align: u32,
    page_size: u32,
}

#[cfg(target_arch = "aarch64")]
impl QueueLayout {
    fn valid(self) -> bool {
        self.size.is_power_of_two()
            && self.size <= SIZE
            && self.align.is_power_of_two()
            && (4..=65536).contains(&self.align)
            && self.page_size.is_power_of_two()
            && (4096..=65536).contains(&self.page_size)
    }
}

#[derive(Clone, Copy)]
struct Descriptor {
    addr: u64,
    len: usize,
    write: bool,
}

impl Queue {
    fn size(self) -> u16 {
        self.layout.map_or(SIZE, |layout| layout.size)
    }

    fn base(self) -> u64 {
        u64::from(self.page)
            * self
                .layout
                .map_or(PAGE as u64, |layout| u64::from(layout.page_size))
    }

    fn avail(self) -> u64 {
        16 * u64::from(self.size())
    }

    fn used_event(self) -> u64 {
        self.avail() + 4 + 2 * u64::from(self.size())
    }

    fn used(self) -> u64 {
        let align = self
            .layout
            .map_or(PAGE as u64, |layout| u64::from(layout.align));
        (self.used_event() + 2).div_ceil(align) * align
    }

    fn avail_event(self) -> u64 {
        self.used() + 4 + 8 * u64::from(self.size())
    }

    fn ring_len(self) -> usize {
        self.avail_event() as usize + 2
    }

    fn available(self, memory: &Memory) -> u16 {
        self.available_at(memory, self.last)
    }

    fn available_at(self, memory: &Memory, index: u16) -> u16 {
        if self.page == 0 || memory.offset(self.base(), self.ring_len()).is_none() {
            return 0;
        }
        let word = memory.load_ring(self.base() + self.avail()).unwrap_or(0);
        let count = ((word >> 16) as u16).wrapping_sub(index);
        if count <= self.size() { count } else { 0 }
    }

    fn head(self, memory: &Memory) -> u16 {
        self.head_at(memory, self.last)
    }

    fn head_at(self, memory: &Memory, index: u16) -> u16 {
        let mut head = [0; 2];
        memory.read(
            self.base() + self.avail() + 4 + 2 * u64::from(index % self.size()),
            &mut head,
        );
        u16::from_le_bytes(head)
    }

    fn descriptors(self, memory: &Memory, head: u16, max: usize) -> Option<Vec<Descriptor>> {
        let mut chain = Vec::new();
        self.read_descriptors(memory, head, max, &mut chain)
            .then_some(chain)
    }

    fn read_descriptors(
        self,
        memory: &Memory,
        mut head: u16,
        max: usize,
        chain: &mut Vec<Descriptor>,
    ) -> bool {
        chain.clear();
        let mut seen = [false; SIZE as usize];
        for _ in 0..max {
            if head >= self.size() || seen[head as usize] {
                return false;
            }
            seen[head as usize] = true;
            let mut raw = [0; 16];
            if !memory.read(self.base() + 16 * u64::from(head), &mut raw) {
                return false;
            }
            let flags = le16(&raw, 12);
            let len = le32(&raw, 8) as usize;
            let addr = le64(&raw, 0);
            if flags & !3 != 0 || (len != 0 && memory.offset(addr, len).is_none()) {
                return false;
            }
            chain.push(Descriptor {
                addr,
                len,
                write: flags & 2 != 0,
            });
            if flags & 1 == 0 {
                return true;
            }
            head = le16(&raw, 14);
        }
        false
    }

    fn complete(&mut self, memory: &mut Memory, head: u16, len: u32) -> bool {
        self.write_used(memory, head, len);
        self.publish_used(memory);
        self.interrupt_allowed(memory)
    }

    fn write_used(&mut self, memory: &mut Memory, head: u16, len: u32) {
        let mut entry = [0; 8];
        p32(&mut entry, 0, u32::from(head));
        p32(&mut entry, 4, len);
        memory.write(
            self.base() + self.used() + 4 + 8 * u64::from(self.last % self.size()),
            &entry,
        );
        self.last = self.last.wrapping_add(1);
    }

    fn publish_used(self, memory: &mut Memory) {
        memory.store_ring(self.base() + self.used(), u32::from(self.last) << 16);
    }

    fn interrupt_allowed(self, memory: &Memory) -> bool {
        memory
            .load_ring(self.base() + self.avail())
            .is_some_and(|word| word & 1 == 0)
    }
}

#[derive(Clone, Copy)]
pub enum Kind {
    Block,
    Network,
    Balloon { reporting: bool, stats: bool },
    Dxg,
}

#[derive(Default, Serialize, Deserialize)]
pub struct Virtio {
    queues: [Queue; 3],
    selected: u16,
    features: u32,
    status: u8,
    pub interrupt: u8,
    balloon: [u8; 16],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stats_queue: Option<Queue>,
    pub reported_pages: u64,
    #[serde(skip)]
    block_chain: Vec<Descriptor>,
    #[serde(skip)]
    block_scratch: Vec<u8>,
}

impl Virtio {
    #[cfg(target_arch = "aarch64")]
    pub(crate) fn validate_mmio_snapshot(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.queues
                .iter()
                .all(|queue| queue.layout.is_none_or(QueueLayout::valid)),
            "invalid saved VirtIO queue layout"
        );
        Ok(())
    }
    #[cfg(target_arch = "aarch64")]
    pub(crate) fn configure_mmio_queue(
        &mut self,
        index: usize,
        page: u32,
        size: u32,
        align: u32,
        page_size: u32,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            index < self.queues.len()
                && size.is_power_of_two()
                && size <= u32::from(SIZE)
                && align.is_power_of_two()
                && (4..=65536).contains(&align)
                && page_size.is_power_of_two()
                && (4096..=65536).contains(&page_size),
            "invalid virtio MMIO queue geometry: index={index}, size={size}, align={align}, page_size={page_size}"
        );
        self.queues[index] = Queue {
            page,
            last: 0,
            layout: Some(QueueLayout {
                size: size as u16,
                align,
                page_size,
            }),
        };
        Ok(())
    }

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
            let mut config = [0; 48];
            let bytes = match kind {
                Kind::Block => {
                    if let Some(disk) = disk {
                        p64(&mut config, 0, disk.len / 512);
                        if disk.supports_discard() || self.features & DISCARD != 0 {
                            p32(&mut config, 36, MAX_DISCARD_SECTORS);
                            p32(&mut config, 40, 1); // One range per request.
                            p32(&mut config, 44, (BLOCK / 512) as u32);
                        }
                    }
                    p32(&mut config, 8, 128 << 10);
                    p32(&mut config, 12, BLOCK_SEGMENTS as u32);
                    &mut config[..]
                }
                Kind::Network => &mut mac[..],
                Kind::Balloon { .. } => &mut self.balloon[..],
                Kind::Dxg => &mut config[..0],
            };
            let mut output = [0; 4];
            for (i, out) in output[..width].iter_mut().enumerate() {
                let index = offset - 20 + i;
                if let Some(byte) = bytes.get_mut(index) {
                    if write
                        && (matches!(kind, Kind::Network)
                            || matches!(kind, Kind::Balloon { .. })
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
            Kind::Block => {
                let discard = disk.as_deref().is_some_and(Disk::supports_discard);
                (1 << 1) | (1 << 2) | FLUSH | EVENT_IDX | if discard { DISCARD } else { 0 }
            }
            Kind::Network => 1 << 5,
            Kind::Balloon { reporting, stats } => {
                (if reporting { POISON | REPORTING } else { 0 })
                    | (if stats { BALLOON_STATS } else { 0 })
            }
            Kind::Dxg => 0,
        };
        let nr = match kind {
            Kind::Block => 1,
            Kind::Network => 2,
            Kind::Balloon { .. } => {
                2 + u16::from(self.features & REPORTING != 0)
                    + u16::from(self.features & BALLOON_STATS != 0)
            }
            Kind::Dxg => 1,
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
                let queue = if matches!(kind, Kind::Balloon { .. })
                    && self.selected == 2
                    && self.features & BALLOON_STATS != 0
                {
                    self.stats_queue.get_or_insert_with(Queue::default)
                } else {
                    &mut self.queues[usize::from(self.selected.min(2))]
                };
                if write {
                    *queue = Queue {
                        page: value,
                        last: 0,
                        layout: None,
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
                                self.block(memory, disk, command, false);
                            }
                        }
                        Kind::Network => {
                            if value == 1
                                && let Some(net) = net
                            {
                                self.tx(memory, net);
                            }
                        }
                        Kind::Balloon { .. } => {
                            // The guest publishes the stats buffer via a kick.
                            // Keep it until the next host sample requests an update.
                            if value != 2 || self.features & BALLOON_STATS == 0 {
                                self.report(memory, (value as usize).min(2));
                            }
                        }
                        Kind::Dxg => {}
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

    pub(crate) fn dxg_requests(
        &mut self,
        memory: &mut Memory,
        command: u8,
        proxy: &mut crate::dxg::Backend,
    ) {
        if !self.ready(command) {
            return;
        }
        let queue = &mut self.queues[0];
        for _ in 0..queue.available(memory) {
            let head = queue.head(memory);
            let mut written = 0;
            if let Some(chain) = queue.descriptors(memory, head, 2)
                && let [request, response] = chain.as_slice()
                && !request.write
                && response.write
                && (crate::dxg::HEADER..=crate::dxg::MAX_MESSAGE).contains(&request.len)
                && response.len >= request.len
            {
                let mut packet = vec![0; request.len];
                if memory.read(request.addr, &mut packet) {
                    proxy.request(&mut packet, memory);
                    if memory.write(response.addr, &packet) {
                        written = packet.len() as u32;
                    }
                }
            }
            self.interrupt |= u8::from(queue.complete(memory, head, written));
        }
    }

    pub(crate) fn can_defer_block(&self, command: u8) -> bool {
        self.features & EVENT_IDX != 0 && self.ready(command)
    }

    pub(crate) fn block(
        &mut self,
        memory: &mut Memory,
        disk: &mut Disk,
        command: u8,
        try_single_read: bool,
    ) -> bool {
        if !self.ready(command) {
            return false;
        }
        let event_idx = self.features & EVENT_IDX != 0;
        let queue = &mut self.queues[0];
        if queue.page == 0 || memory.offset(queue.base(), queue.ring_len()).is_none() {
            return false;
        }

        let old = queue.last;
        let mut remaining = queue.size();
        if try_single_read {
            match queue.available(memory) {
                0 => return false,
                1 => remaining = 1,
                _ => return true,
            }
        }
        loop {
            let n = queue.available(memory).min(remaining);
            for _ in 0..n {
                let head = queue.head(memory);
                let length =
                    if queue.read_descriptors(memory, head, SIZE as usize, &mut self.block_chain) {
                        let Some(length) = block_request(
                            memory,
                            disk,
                            self.features,
                            &self.block_chain,
                            &mut self.block_scratch,
                            try_single_read,
                        ) else {
                            return true;
                        };
                        length
                    } else {
                        0
                    };
                queue.write_used(memory, head, length);
            }
            if n != 0 {
                queue.publish_used(memory);
            }
            if !event_idx {
                break;
            }
            // Arm the next kick before looking for submissions that raced with
            // the update. The guest pairs this with a barrier in its kick path.
            memory.store_event_index(queue.base() + queue.avail_event(), queue.last);
            fence(Ordering::SeqCst);
            remaining -= n;
            if remaining == 0 || queue.available(memory) == 0 {
                break;
            }
        }

        if queue.last != old {
            fence(Ordering::SeqCst);
            let notify = if event_idx {
                let event = memory
                    .load_event_index(queue.base() + queue.used_event())
                    .unwrap_or(old);
                needs_event(event, queue.last, old)
            } else {
                queue.interrupt_allowed(memory)
            };
            self.interrupt |= u8::from(notify);
        }
        event_idx && remaining == 0 && queue.available(memory) != 0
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

    pub(crate) fn can_receive(&self, memory: &Memory, command: u8) -> bool {
        self.ready(command) && self.queues[0].available(memory) != 0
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

    pub(crate) fn poll_memory_stats(
        &mut self,
        memory: &mut Memory,
        command: u8,
    ) -> Option<Option<MemoryUsage>> {
        if !self.ready(command) || self.features & BALLOON_STATS == 0 {
            return None;
        }
        let queue = self.stats_queue.as_mut()?;
        if queue.available(memory) == 0 {
            return None;
        }
        let head = queue.head(memory);
        let usage = queue
            .descriptors(memory, head, SIZE as usize)
            .and_then(|chain| {
                let mut stats = [0; 1024];
                let mut len = 0;
                for item in chain {
                    if item.write
                        || item.len > stats.len() - len
                        || !memory.read(item.addr, &mut stats[len..len + item.len])
                    {
                        return None;
                    }
                    len += item.len;
                }
                let mut total = None;
                let mut available = None;
                let (records, trailing) = stats[..len].as_chunks::<STAT_SIZE>();
                if !trailing.is_empty() {
                    return None;
                }
                for stat in records {
                    match le16(stat, 0) {
                        STAT_MEMTOTAL => total = Some(le64(stat, 2)),
                        STAT_MEMAVAILABLE => available = Some(le64(stat, 2)),
                        _ => {}
                    }
                }
                let total = total?;
                let available = available?;
                (total != 0 && available <= total).then_some(MemoryUsage {
                    used_bytes: total.saturating_sub(available),
                    total_bytes: total,
                })
            });
        self.interrupt |= u8::from(queue.complete(memory, head, 0));
        Some(usage)
    }

    fn report(&mut self, memory: &mut Memory, index: usize) {
        let rings = self.queues;
        let stats_queue = self.stats_queue;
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
                        && rings.iter().copied().chain(stats_queue).all(|ring| {
                            ring.page == 0
                                || item.addr + item.len as u64 <= ring.base()
                                || ring.base() + ring.ring_len() as u64 <= item.addr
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

fn needs_event(event: u16, new: u16, old: u16) -> bool {
    new.wrapping_sub(event).wrapping_sub(1) < new.wrapping_sub(old)
}

fn block_request(
    memory: &mut Memory,
    disk: &mut Disk,
    features: u32,
    entries: &[Descriptor],
    scratch: &mut Vec<u8>,
    try_single_read: bool,
) -> Option<u32> {
    let [header, body @ .., status] = entries else {
        return Some(0);
    };
    if !status.write || status.len == 0 {
        return Some(0);
    }
    let mut request = [0; 16];
    if header.write || header.len != 16 || !memory.read(header.addr, &mut request) {
        memory.write(status.addr, &[1]);
        return Some(1);
    }
    let operation = le32(&request, 0);
    // Boot frequently waits for one read at a time. Avoid a handoff in
    // that case while keeping other disk operations off the vCPU.
    if try_single_read && operation != 0 {
        return None;
    }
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
                let ranges = body
                    .iter()
                    .map(|descriptor| (descriptor.addr, descriptor.len));
                let transferred = disk
                    .guest_io(memory, offset.unwrap(), ranges, read, scratch)
                    .unwrap_or(0);
                if read {
                    used += transferred as u32;
                }
                u8::from(
                    transferred != total || !read && features & FLUSH == 0 && disk.flush().is_err(),
                )
            }
        }
        4 => u8::from(!body.is_empty() || disk.flush().is_err()),
        8 if body.len() == 1 && body[0].write && body[0].len >= 20 => {
            memory.write(body[0].addr, disk.serial());
            used += 20;
            0
        }
        8 => 1,
        DISCARD_REQUEST => discard_request(memory, disk, features, body),
        _ => 2,
    };
    memory.write(status.addr, &[result]);
    Some(used)
}

fn discard_request(memory: &Memory, disk: &mut Disk, features: u32, body: &[Descriptor]) -> u8 {
    if features & DISCARD == 0 || !disk.supports_discard() {
        return 2;
    }
    let mut range = [0; DISCARD_SEGMENT_SIZE];
    let mut filled = 0;
    for descriptor in body {
        if descriptor.write || descriptor.len > range.len() - filled {
            return 1;
        }
        let end = filled + descriptor.len;
        if descriptor.len != 0 && !memory.read(descriptor.addr, &mut range[filled..end]) {
            return 1;
        }
        filled = end;
    }
    if filled != range.len() {
        return 1;
    }
    if le32(&range, 12) != 0 {
        return 2;
    }
    let sectors = le32(&range, 8);
    let Some(offset) = le64(&range, 0).checked_mul(512) else {
        return 1;
    };
    if sectors > MAX_DISCARD_SECTORS {
        return 1;
    }
    match disk.discard(offset, sectors as usize * 512) {
        Ok(()) => u8::from(features & FLUSH == 0 && disk.flush().is_err()),
        Err(error) if error.kind() == std::io::ErrorKind::Unsupported => 2,
        Err(_) => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::{apply_delta, create};
    use anyhow::Result;
    use std::fs::File;
    use std::os::unix::fs::FileExt;

    #[test]
    fn split_ring_uses_negotiated_size_and_preserves_legacy_snapshot_layout() -> Result<()> {
        let legacy: Queue = serde_json::from_str(r#"{"page":1,"last":0}"#)?;
        assert_eq!(
            (legacy.avail(), legacy.used(), legacy.ring_len()),
            (4096, 8192, 10246)
        );
        let mut queue = Queue {
            page: 1,
            last: 127,
            layout: Some(QueueLayout {
                size: 128,
                align: 4096,
                page_size: 4096,
            }),
        };
        assert_eq!(
            (queue.base(), queue.avail(), queue.used()),
            (4096, 2048, 4096)
        );
        assert_eq!((queue.used_event(), queue.avail_event()), (2308, 5124));
        let mut memory = Memory::new(2 << 20, &[], None)?;
        assert!(memory.write(queue.base() + queue.avail(), &[0, 0, 129, 0]));
        assert!(memory.write(queue.base() + queue.avail() + 4 + 254, &[7, 0]));
        assert!(memory.write(queue.base() + queue.avail() + 4, &[8, 0]));
        assert_eq!(queue.available(&memory), 2);
        assert_eq!(queue.head(&memory), 7);
        queue.complete(&mut memory, 7, 16);
        assert_eq!(queue.head(&memory), 8);
        queue.complete(&mut memory, 8, 32);
        let mut entry = [0; 8];
        assert!(memory.read(queue.base() + queue.used() + 4, &mut entry));
        assert_eq!((le32(&entry, 0), le32(&entry, 4)), (8, 32));
        assert_eq!(queue.available(&memory), 0);
        Ok(())
    }

    #[test]
    fn event_index_checks_the_completed_batch_and_wraps() {
        assert!(needs_event(3, 5, 2));
        assert!(!needs_event(5, 5, 2));
        assert!(needs_event(u16::MAX, 1, u16::MAX));
        assert!(!needs_event(1, 1, u16::MAX));
    }

    #[test]
    fn discard_reclaims_raw_blocks_and_records_snapshot_changes() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("disk.raw");
        create(&path, 1)?;
        let mut disk = Disk::open(&path, 0)?;
        assert!(disk.supports_discard());
        let start = BLOCK as u64;
        disk.write(0, &[0x5a; 3 * BLOCK])?;
        disk.flush()?;
        let previous = tempfile::tempfile()?;
        disk.full_image(&previous)?;
        disk.set_tracking(true);
        let before = disk.allocated_bytes()?.unwrap();

        let mut memory = Memory::new(2 << 20, &[], None)?;
        let mut header = [0; 16];
        p32(&mut header, 0, DISCARD_REQUEST);
        assert!(memory.write(0x1000, &header));
        let mut range = [0; DISCARD_SEGMENT_SIZE];
        let chain = [
            Descriptor {
                addr: 0x1000,
                len: 16,
                write: false,
            },
            Descriptor {
                addr: 0x2000,
                len: 8,
                write: false,
            },
            Descriptor {
                addr: 0x3000,
                len: 8,
                write: false,
            },
            Descriptor {
                addr: 0x4000,
                len: 1,
                write: true,
            },
        ];
        let mut submit = |disk: &mut Disk, sector, sectors, flags, features| {
            p64(&mut range, 0, sector);
            p32(&mut range, 8, sectors);
            p32(&mut range, 12, flags);
            assert!(memory.write(0x2000, &range[..8]));
            assert!(memory.write(0x3000, &range[8..]));
            assert_eq!(
                block_request(&mut memory, disk, features, &chain, &mut Vec::new(), false),
                Some(1)
            );
            let mut status = [0xff];
            assert!(memory.read(0x4000, &mut status));
            status[0]
        };
        let sectors = (BLOCK / 512) as u32;
        let start_sector = start / 512;
        assert_eq!(submit(&mut disk, start_sector, sectors, 0, FLUSH), 2);
        assert_eq!(submit(&mut disk, start_sector, sectors, 1, DISCARD), 2);
        assert_eq!(
            submit(&mut disk, start_sector, MAX_DISCARD_SECTORS + 1, 0, DISCARD),
            1
        );
        assert_eq!(submit(&mut disk, u64::MAX, sectors, 0, DISCARD), 1);
        let end = disk.len;
        assert_eq!(submit(&mut disk, end / 512 - 1, sectors, 0, DISCARD), 1);
        assert_eq!(disk.allocated_bytes()?, Some(before));
        assert!(disk.dirty.is_empty());

        assert_eq!(submit(&mut disk, start_sector, sectors, 0, DISCARD), 0);
        assert_eq!(submit(&mut disk, start_sector, sectors, 0, DISCARD), 0);
        assert_eq!(disk.dirty.iter().copied().collect::<Vec<_>>(), [1]);
        assert_eq!(disk.allocated_bytes()?, Some(before - BLOCK as u64));
        assert_eq!(File::open(path)?.metadata()?.len(), end);

        let delta = tempfile::tempfile()?;
        disk.delta(delta.try_clone()?)?;
        use std::io::{Seek, SeekFrom};
        (&delta).seek(SeekFrom::Start(0))?;
        apply_delta(delta, &previous)?;
        let mut expected = [0x5a; 3 * BLOCK];
        expected[BLOCK..2 * BLOCK].fill(0);
        let mut actual = [0; 3 * BLOCK];
        disk.read(0, &mut actual)?;
        assert_eq!(actual, expected);
        previous.read_exact_at(&mut actual, 0)?;
        assert_eq!(actual, expected);
        let mut restored = Disk::private(previous)?;
        assert!(!restored.supports_discard());
        assert_eq!(submit(&mut restored, 0, sectors, 0, DISCARD), 2);
        Ok(())
    }
}
