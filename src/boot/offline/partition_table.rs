use super::DiskImage;
use anyhow::{Result, ensure};
use crc::{CRC_32_ISO_HDLC, Crc};

const SECTOR: u64 = 512;
const MAX_PARTITIONS: usize = 128;
const CRC: Crc<u32> = Crc::<u32>::new(&CRC_32_ISO_HDLC);

pub(super) fn read(disk: &DiskImage, len: u64) -> Result<Vec<(u64, u64)>> {
    let mut mbr = [0; SECTOR as usize];
    disk.read_at(0, &mut mbr)?;
    let entries = &mbr[446..510];
    let signed = mbr[510..] == [0x55, 0xaa];
    if signed && entries.chunks_exact(16).any(|entry| entry[4] == 0xee) {
        return gpt(disk, len, 1)
            .or_else(|primary| gpt(disk, len, len / SECTOR - 1).map_err(|_| primary));
    }
    if !signed {
        return Ok(Vec::new());
    }

    let mut ranges = Vec::new();
    for entry in entries.chunks_exact(16).filter(|entry| entry[4] != 0) {
        let (start, count) = mbr_range(entry);
        if extended(entry[4]) {
            let mut next = start;
            for _ in 0..MAX_PARTITIONS {
                let Some((offset, _)) = range(next, 1, len) else {
                    break;
                };
                if next < start || next - start >= count {
                    break;
                }
                let mut ebr = [0; SECTOR as usize];
                disk.read_at(offset, &mut ebr)?;
                if ebr[510..] != [0x55, 0xaa] {
                    break;
                }
                if ebr[450] != 0 {
                    let (relative, size) = mbr_range(&ebr[446..462]);
                    ranges.extend(range(next + relative, size, len));
                }
                let following = mbr_range(&ebr[462..478]).0;
                if !extended(ebr[466]) || following == 0 || start + following == next {
                    break;
                }
                next = start + following;
            }
        } else {
            ranges.extend(range(start, count, len));
        }
        ensure!(ranges.len() <= MAX_PARTITIONS, "too many disk partitions");
    }
    Ok(ranges)
}

fn extended(kind: u8) -> bool {
    matches!(kind, 0x05 | 0x0f | 0x85)
}

fn mbr_range(entry: &[u8]) -> (u64, u64) {
    (u32_at(entry, 8).into(), u32_at(entry, 12).into())
}

fn range(start: u64, count: u64, len: u64) -> Option<(u64, u64)> {
    (start != 0 && count != 0 && start < len / SECTOR && count <= len / SECTOR - start)
        .then(|| (start * SECTOR, count * SECTOR))
}

fn gpt(disk: &DiskImage, len: u64, lba: u64) -> Result<Vec<(u64, u64)>> {
    ensure!(lba > 0 && lba < len / SECTOR, "invalid GPT header location");
    let mut header = [0; SECTOR as usize];
    disk.read_at(lba * SECTOR, &mut header)?;
    let header_size = u32_at(&header, 12) as usize;
    ensure!(
        &header[..8] == b"EFI PART" && (92..=header.len()).contains(&header_size),
        "invalid GPT header"
    );
    let header_crc = u32_at(&header, 16);
    header[16..20].fill(0);
    ensure!(
        CRC.checksum(&header[..header_size]) == header_crc && u64_at(&header, 24) == lba,
        "invalid GPT header checksum or location"
    );
    let first = u64_at(&header, 40);
    let last = u64_at(&header, 48);
    let table_lba = u64_at(&header, 72);
    let count = u32_at(&header, 80) as usize;
    let entry_size = u32_at(&header, 84) as usize;
    ensure!(
        first > 1
            && first <= last
            && last < len / SECTOR
            && (1..=MAX_PARTITIONS).contains(&count)
            && matches!(entry_size, 128 | 256 | 512),
        "unsupported GPT layout"
    );
    let mut table = vec![0; count * entry_size];
    let (offset, _) = range(table_lba, (table.len() as u64).div_ceil(SECTOR), len)
        .ok_or_else(|| anyhow::anyhow!("invalid GPT partition table location"))?;
    disk.read_at(offset, &mut table)?;
    ensure!(
        CRC.checksum(&table) == u32_at(&header, 88),
        "invalid GPT partition table checksum"
    );
    let mut ranges = Vec::new();
    for entry in table
        .chunks_exact(entry_size)
        .filter(|entry| entry[..16] != [0; 16])
    {
        let start = u64_at(entry, 32);
        let end = u64_at(entry, 40);
        ensure!(
            first <= start && start <= end && end <= last,
            "invalid GPT partition extent"
        );
        ranges.push((start * SECTOR, (end - start + 1) * SECTOR));
    }
    Ok(ranges)
}

fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn u64_at(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}
