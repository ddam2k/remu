use crate::{
    boot::{le16, le32, le64, p32, p64},
    disk::Disk,
    memory::{Memory, PAGE},
    net::Network,
    share::{self, Share},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    sync::atomic::{Ordering, fence},
    time::{Duration, Instant},
};

const SIZE: u16 = 256;
const AVAIL: u64 = 4096;
const USED: u64 = 8192;
const USED_EVENT: u64 = AVAIL + 4 + 2 * SIZE as u64;
const AVAIL_EVENT: u64 = USED + 4 + 8 * SIZE as u64;
const RING_LEN: usize = AVAIL_EVENT as usize + 2;
const MAX_FRAME: usize = 1518;
const NET_HEADER: usize = 10;
const BALLOON_STATS: u32 = 1 << 1;
const REPORTING: u32 = 1 << 5;
const STAT_SIZE: usize = 10;
const STAT_MEMTOTAL: u16 = 5;
const STAT_MEMAVAILABLE: u16 = 6;
const POISON: u32 = 1 << 4;
const FLUSH: u32 = 1 << 9;
const EVENT_IDX: u32 = 1 << 29;

fn share_error(tag: u16) -> [u8; 11] {
    let mut error = [11, 0, 0, 0, 7, 0, 0, 5, 0, 0, 0];
    error[5..7].copy_from_slice(&tag.to_le_bytes());
    error
}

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

struct SharePending {
    head: u16,
    output: Vec<Descriptor>,
    capacity: usize,
    flush_oldtag: Option<u16>,
    submitted: Instant,
}

impl Queue {
    fn base(self) -> u64 {
        u64::from(self.page) * PAGE as u64
    }

    fn available(self, memory: &Memory) -> u16 {
        self.available_at(memory, self.last)
    }

    fn available_at(self, memory: &Memory, index: u16) -> u16 {
        if self.page == 0 || memory.offset(self.base(), RING_LEN).is_none() {
            return 0;
        }
        let word = memory.load_ring(self.base() + AVAIL).unwrap_or(0);
        let count = ((word >> 16) as u16).wrapping_sub(index);
        if count <= SIZE { count } else { 0 }
    }

    fn head(self, memory: &Memory) -> u16 {
        self.head_at(memory, self.last)
    }

    fn head_at(self, memory: &Memory, index: u16) -> u16 {
        let mut head = [0; 2];
        memory.read(
            self.base() + AVAIL + 4 + 2 * u64::from(index % SIZE),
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
            if head >= SIZE || seen[head as usize] {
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
            self.base() + USED + 4 + 8 * u64::from(self.last % SIZE),
            &entry,
        );
        self.last = self.last.wrapping_add(1);
    }

    fn publish_used(self, memory: &mut Memory) {
        memory.store_ring(self.base() + USED, u32::from(self.last) << 16);
    }

    fn interrupt_allowed(self, memory: &Memory) -> bool {
        memory
            .load_ring(self.base() + AVAIL)
            .is_some_and(|word| word & 1 == 0)
    }
}

#[derive(Clone, Copy)]
pub enum Kind {
    Block,
    Network,
    Balloon { reporting: bool, stats: bool },
    Share,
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
    #[serde(skip)]
    share_next: u16,
    #[serde(skip)]
    share_pending: HashMap<u16, SharePending>,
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
        share: Option<&mut Share>,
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
                Kind::Balloon { .. } => &mut self.balloon[..],
                Kind::Share => {
                    config[..2].copy_from_slice(&(share::NAME.len() as u16).to_le_bytes());
                    config[2..2 + share::NAME.len()].copy_from_slice(share::NAME.as_bytes());
                    &mut config[..2 + share::NAME.len()]
                }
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
            Kind::Block => (1 << 1) | (1 << 2) | FLUSH | EVENT_IDX,
            Kind::Network => 1 << 5,
            Kind::Balloon { reporting, stats } => {
                (if reporting { POISON | REPORTING } else { 0 })
                    | (if stats { BALLOON_STATS } else { 0 })
            }
            Kind::Share => 1,
        };
        let nr = match kind {
            Kind::Block => 1,
            Kind::Network => 2,
            Kind::Balloon { .. } => {
                2 + u16::from(self.features & REPORTING != 0)
                    + u16::from(self.features & BALLOON_STATS != 0)
            }
            Kind::Share => 1,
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
                        Kind::Share => {
                            if let Some(share) = share {
                                self.share(memory, share);
                            }
                        }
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

    fn share(&mut self, memory: &mut Memory, share: &mut Share) {
        let queue = &mut self.queues[0];
        for _ in 0..queue.available_at(memory, self.share_next) {
            let head = queue.head_at(memory, self.share_next);
            self.share_next = self.share_next.wrapping_add(1);
            let mut deferred = false;
            if let Some(chain) = queue.descriptors(memory, head, SIZE as usize) {
                let mut request = Vec::new();
                let mut output = Vec::new();
                let mut valid = true;
                for descriptor in &chain {
                    if descriptor.write {
                        output.push(*descriptor);
                    } else if !output.is_empty()
                        || descriptor.len > share::MAX_PDU.saturating_sub(request.len())
                    {
                        valid = false;
                        break;
                    } else {
                        let offset = request.len();
                        request.resize(offset + descriptor.len, 0);
                        valid &= memory.read(descriptor.addr, &mut request[offset..]);
                    }
                }
                let capacity = output.iter().try_fold(0usize, |n, d| n.checked_add(d.len));
                if valid
                    && !output.is_empty()
                    && capacity.is_some_and(|n| n >= 11)
                    && request.len() >= 7
                {
                    let tag = le16(&request, 5);
                    let flush_oldtag =
                        (request[4] == 108 && request.len() >= 9).then(|| le16(&request, 7));
                    if !self.share_pending.contains_key(&tag) && share.submit(request) {
                        self.share_pending.insert(
                            tag,
                            SharePending {
                                head,
                                output,
                                capacity: capacity.unwrap(),
                                flush_oldtag,
                                submitted: Instant::now(),
                            },
                        );
                        deferred = true;
                    }
                }
            }
            if !deferred {
                self.interrupt |= u8::from(queue.complete(memory, head, 0));
            }
        }
    }

    pub(crate) fn poll_share(&mut self, memory: &mut Memory, share: &Share) {
        if self
            .share_pending
            .values()
            .any(|pending| pending.submitted.elapsed() >= Duration::from_secs(30))
        {
            share.fail();
            self.fail_share(memory);
            return;
        }
        loop {
            match share.try_reply() {
                Ok(Some(share::Reply::Packet(reply))) if reply.len() >= 7 => {
                    self.receive_share(memory, &reply)
                }
                Ok(Some(share::Reply::Packet(_))) | Ok(Some(share::Reply::Failed)) | Err(_) => {
                    share.fail();
                    self.fail_share(memory);
                    break;
                }
                Ok(None) => break,
            }
        }
    }

    pub(crate) fn share_timeout(&self) -> Option<Duration> {
        self.share_pending
            .values()
            .map(|pending| {
                (pending.submitted + Duration::from_secs(30))
                    .saturating_duration_since(Instant::now())
            })
            .min()
    }

    fn fail_share(&mut self, memory: &mut Memory) {
        for (tag, pending) in self.share_pending.drain().collect::<Vec<_>>() {
            self.complete_share(memory, pending, &share_error(tag));
        }
    }

    fn receive_share(&mut self, memory: &mut Memory, reply: &[u8]) {
        let tag = le16(reply, 5);
        let Some(pending) = self.share_pending.remove(&tag) else {
            return;
        };
        if reply[4] == 109
            && let Some(oldtag) = pending.flush_oldtag
            && let Some(old) = self.share_pending.remove(&oldtag)
        {
            self.complete_share(memory, old, &share_error(oldtag));
        }
        self.complete_share(memory, pending, reply);
    }

    fn complete_share(&mut self, memory: &mut Memory, pending: SharePending, reply: &[u8]) {
        let fallback = share_error(le16(reply, 5));
        let reply = if reply.len() <= pending.capacity {
            reply
        } else {
            &fallback
        };
        let mut written = 0;
        for descriptor in &pending.output {
            let len = descriptor.len.min(reply.len() - written);
            if len == 0 {
                break;
            }
            memory.write(descriptor.addr, &reply[written..written + len]);
            written += len;
        }
        self.interrupt |= u8::from(self.queues[0].complete(memory, pending.head, written as u32));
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
        if queue.page == 0 || memory.offset(queue.base(), RING_LEN).is_none() {
            return false;
        }

        let old = queue.last;
        let mut remaining = SIZE;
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
                let length = if queue.read_descriptors(memory, head, 128, &mut self.block_chain) {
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
            memory.store_event_index(queue.base() + AVAIL_EVENT, queue.last);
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
                    .load_event_index(queue.base() + USED_EVENT)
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
    ) -> Option<Option<f64>> {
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
                (total != 0 && available <= total)
                    .then(|| (total - available) as f64 * 100.0 / total as f64)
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
    // that case while keeping writes and flushes off the vCPU.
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
            memory.write(body[0].addr, b"remu-virtio-disk\0\0\0\0");
            used += 20;
            0
        }
        8 => 1,
        _ => 2,
    };
    memory.write(status.addr, &[result]);
    Some(used)
}

#[cfg(test)]
mod tests {
    use super::{Descriptor, SharePending, Virtio, needs_event};
    use crate::memory::Memory;
    use std::time::Instant;

    #[test]
    fn event_index_checks_the_completed_batch_and_wraps() {
        assert!(needs_event(3, 5, 2));
        assert!(!needs_event(5, 5, 2));
        assert!(needs_event(u16::MAX, 1, u16::MAX));
        assert!(!needs_event(1, 1, u16::MAX));
    }

    #[test]
    fn share_replies_complete_the_matching_tag_even_when_reordered() {
        let mut memory = Memory::new(4 << 20, &[], None).unwrap();
        let mut device = Virtio::default();
        device.queues[0].page = 256;
        for (tag, head, addr) in [(7, 1, 0x200000), (8, 2, 0x201000)] {
            device.share_pending.insert(
                tag,
                SharePending {
                    head,
                    output: vec![Descriptor {
                        addr,
                        len: 11,
                        write: true,
                    }],
                    capacity: 11,
                    flush_oldtag: None,
                    submitted: Instant::now(),
                },
            );
        }
        let second = [11, 0, 0, 0, 7, 8, 0, 5, 0, 0, 0];
        let first = [11, 0, 0, 0, 7, 7, 0, 5, 0, 0, 0];
        device.receive_share(&mut memory, &second);
        device.receive_share(&mut memory, &first);
        let mut actual = [0; 11];
        assert!(memory.read(0x200000, &mut actual));
        assert_eq!(actual, first);
        assert!(memory.read(0x201000, &mut actual));
        assert_eq!(actual, second);
        let mut used = [0; 20];
        assert!(memory.read(0x100000 + super::USED, &mut used));
        assert_eq!(u16::from_le_bytes(used[2..4].try_into().unwrap()), 2);
        assert_eq!(u32::from_le_bytes(used[4..8].try_into().unwrap()), 2);
        assert_eq!(u32::from_le_bytes(used[12..16].try_into().unwrap()), 1);
        assert!(device.share_pending.is_empty());
    }
}
