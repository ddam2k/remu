//! Standalone QCOW2 conversion based on the published on-disk specification.
//! https://www.qemu.org/docs/master/interop/qcow2.html

use crate::disk::MAX_DISK;
use anyhow::{Context, Result, ensure};
use std::{
    fs::File,
    io::{self, Read},
    os::{fd::AsRawFd, unix::fs::FileExt},
};

const MAGIC: &[u8; 4] = b"QFI\xfb";
const COMPRESSED: u64 = 1 << 62;
const UNIQUE: u64 = 1 << 63;
const HOST_OFFSET: u64 = ((1 << 56) - 1) & !511;
const HEADER_V3_SIZE: usize = 104;

#[derive(Clone, Copy)]
enum Compression {
    Deflate,
    Zstd,
}

struct Header {
    version: u32,
    size: u64,
    cluster_bits: u32,
    l1_offset: u64,
    l1_entries: u64,
    entry_size: usize,
    compression: Compression,
}

fn get_u32(bytes: &[u8]) -> u32 {
    u32::from_be_bytes(bytes[..4].try_into().unwrap())
}

fn get_u64(bytes: &[u8]) -> u64 {
    u64::from_be_bytes(bytes[..8].try_into().unwrap())
}

fn valid_disk_size(size: u64) -> bool {
    (512..=MAX_DISK).contains(&size) && size % 512 == 0
}

impl Header {
    fn read(source: &File, file_size: u64) -> Result<Self> {
        let mut bytes = [0; HEADER_V3_SIZE + 8];
        source
            .read_exact_at(&mut bytes, 0)
            .context("incomplete QCOW2 header")?;
        let version = get_u32(&bytes[4..]);
        ensure!(
            &bytes[..4] == MAGIC && matches!(version, 2 | 3),
            "expected a QCOW2 version 2 or 3 image"
        );
        let features = if version == 3 {
            get_u64(&bytes[72..])
        } else {
            0
        };
        ensure!(
            bytes[8..20] == [0; 12] && features & (1 << 2) == 0,
            "QCOW2 backing files and external data files are unsupported"
        );
        ensure!(
            bytes[32..36] == [0; 4],
            "encrypted QCOW2 images are unsupported"
        );
        ensure!(
            features & !0b1_1001 == 0,
            "unsupported QCOW2 incompatible features or corrupt image"
        );

        let cluster_bits = get_u32(&bytes[20..]);
        let extended = features & (1 << 4) != 0;
        let min_bits = if extended { 14 } else { 9 };
        ensure!(
            (min_bits..=21).contains(&cluster_bits),
            "invalid QCOW2 cluster size"
        );
        let cluster_size = 1_u64 << cluster_bits;
        ensure!(file_size >= cluster_size, "incomplete QCOW2 header cluster");

        let size = get_u64(&bytes[24..]);
        ensure!(valid_disk_size(size), "invalid QCOW2 virtual disk size");
        let entry_size = if extended { 16 } else { 8 };
        let l1_entries = size.div_ceil(cluster_size * (cluster_size / entry_size as u64));
        let table_len = u64::from(get_u32(&bytes[36..])) * 8;
        let l1_offset = get_u64(&bytes[40..]);
        ensure!(
            table_len >= l1_entries * 8
                && table_len <= (32 << 20)
                && l1_offset >= cluster_size
                && l1_offset % cluster_size == 0
                && l1_offset <= file_size
                && table_len <= file_size - l1_offset,
            "invalid QCOW2 L1 table"
        );

        let mut compression = Compression::Deflate;
        if version == 3 {
            let header_len = get_u32(&bytes[100..]);
            ensure!(
                header_len as usize >= HEADER_V3_SIZE
                    && u64::from(header_len) <= cluster_size
                    && header_len % 8 == 0,
                "invalid QCOW2 header length"
            );
            if features & (1 << 3) != 0 {
                ensure!(
                    header_len as usize > HEADER_V3_SIZE && bytes[HEADER_V3_SIZE] == 1,
                    "unsupported QCOW2 compression type"
                );
                compression = Compression::Zstd;
            }
        }
        Ok(Self {
            version,
            size,
            cluster_bits,
            l1_offset,
            l1_entries,
            entry_size,
            compression,
        })
    }
}

pub(super) fn import(source: &File, raw: &File) -> Result<()> {
    let file_size = source.metadata()?.len();
    let header = Header::read(source, file_size)?;
    let cluster_size = 1_usize << header.cluster_bits;
    let l1_span = (cluster_size * (cluster_size / header.entry_size)) as u64;
    raw.set_len(header.size)?;
    let mut l2 = vec![0; cluster_size];
    let mut data = vec![0; cluster_size];
    let mut compressed = Vec::new();
    let mut pointer = [0; 8];
    for index in 0..header.l1_entries {
        source.read_exact_at(&mut pointer, header.l1_offset + index * 8)?;
        let entry = get_u64(&pointer);
        if entry == 0 {
            continue;
        }
        let table = entry & HOST_OFFSET;
        ensure!(
            entry & !(HOST_OFFSET | UNIQUE) == 0 && table != 0 && table % cluster_size as u64 == 0,
            "invalid QCOW2 L2 table offset"
        );
        source
            .read_exact_at(&mut l2, table)
            .context("incomplete QCOW2 L2 table")?;

        for (i, descriptor) in l2.chunks_exact(header.entry_size).enumerate() {
            let offset = index * l1_span + (i * cluster_size) as u64;
            if offset >= header.size {
                break;
            }
            let entry = get_u64(descriptor);
            let subclusters = if header.entry_size == 16 {
                Some(get_u64(&descriptor[8..]))
            } else {
                None
            };
            let count = ((header.size - offset).min(cluster_size as u64)) as usize;
            if entry & COMPRESSED != 0 {
                ensure!(
                    entry & UNIQUE == 0 && subclusters.unwrap_or(0) == 0,
                    "invalid QCOW2 compressed cluster descriptor"
                );
                let size_shift = 62 - (header.cluster_bits - 8);
                let host = entry & ((1 << size_shift) - 1);
                let sectors = ((entry & !COMPRESSED) >> size_shift) + 1;
                ensure!(
                    host >= cluster_size as u64 && host < file_size && host < (1 << 56),
                    "invalid QCOW2 compressed cluster offset"
                );
                let compressed_size = sectors * 512 - host % 512;
                compressed.resize(compressed_size.min(file_size - host) as usize, 0);
                source.read_exact_at(&mut compressed, host)?;
                decompress(header.compression, &compressed, &mut data)?;
                write_nonzero(raw, &data[..count], offset)?;
            } else {
                let zero_flag = u64::from(header.version == 3 && subclusters.is_none());
                ensure!(
                    entry & !(HOST_OFFSET | UNIQUE | zero_flag) == 0,
                    "invalid QCOW2 standard cluster descriptor"
                );
                let host = entry & HOST_OFFSET;
                ensure!(
                    host % cluster_size as u64 == 0,
                    "unaligned QCOW2 data cluster"
                );
                if let Some(bitmap) = subclusters {
                    let allocated = bitmap as u32;
                    ensure!(
                        allocated & (bitmap >> 32) as u32 == 0 && (allocated == 0 || host != 0),
                        "invalid QCOW2 subcluster allocation"
                    );
                    if allocated != 0 {
                        let subcluster_size = cluster_size / 32;
                        for (index, bytes) in data[..count].chunks_mut(subcluster_size).enumerate()
                        {
                            if allocated & (1 << index) != 0 {
                                let start = (index * subcluster_size) as u64;
                                source.read_exact_at(bytes, host + start)?;
                                write_nonzero(raw, bytes, offset + start)?;
                            }
                        }
                    }
                } else if host != 0 && entry & zero_flag == 0 {
                    source.read_exact_at(&mut data[..count], host)?;
                    write_nonzero(raw, &data[..count], offset)?;
                }
            }
        }
    }
    Ok(())
}

fn decompress(compression: Compression, input: &[u8], output: &mut [u8]) -> Result<()> {
    fn read_cluster(mut reader: impl Read, output: &mut [u8]) -> Result<()> {
        reader
            .read_exact(output)
            .context("incomplete compressed QCOW2 cluster")?;
        ensure!(
            reader.read(&mut [0])? == 0,
            "compressed QCOW2 data exceeds one cluster"
        );
        Ok(())
    }
    match compression {
        Compression::Deflate => read_cluster(flate2::read::DeflateDecoder::new(input), output),
        Compression::Zstd => {
            let reader =
                ruzstd::decoding::StreamingDecoder::new_with_max_window_size(input, 2 << 20)?;
            read_cluster(reader, output)
        }
    }
}

fn write_nonzero(raw: &File, data: &[u8], offset: u64) -> io::Result<()> {
    // A guest cluster can be much larger than the host's filesystem blocks.
    let mut start = 0;
    for (index, block) in data.chunks(4096).enumerate() {
        if block.iter().all(|&byte| byte == 0) {
            let end = index * 4096;
            if start < end {
                raw.write_all_at(&data[start..end], offset + start as u64)?;
            }
            start = end + block.len();
        }
    }
    if start < data.len() {
        raw.write_all_at(&data[start..], offset + start as u64)?;
    }
    Ok(())
}

const EXPORT_CLUSTER: usize = 1 << 16;

pub(super) fn export(raw: &File, output: &File) -> Result<()> {
    let size = raw.metadata()?.len();
    ensure!(valid_disk_size(size), "invalid managed RAW disk size");
    let cluster = EXPORT_CLUSTER as u64;
    let l1_span = cluster * (cluster / 8);
    let l1_entries = size.div_ceil(l1_span);
    let mut l1 = vec![0; (l1_entries * 8) as usize];
    let mut l2 = vec![0; EXPORT_CLUSTER];
    let mut data = vec![0; EXPORT_CLUSTER];
    let mut host = cluster + (l1.len() as u64).next_multiple_of(cluster);
    let mut guest = next_raw_cluster(raw, 0, size)?;

    for (index, pointer) in l1.chunks_exact_mut(8).enumerate() {
        let start = index as u64 * l1_span;
        if guest >= size.min(start + l1_span) {
            continue;
        }
        l2.fill(0);
        let mut table = 0;
        while guest < size.min(start + l1_span) {
            let count = (size - guest).min(cluster) as usize;
            raw.read_exact_at(&mut data[..count], guest)?;
            if data[..count].iter().any(|&byte| byte != 0) {
                if table == 0 {
                    table = host;
                    host += cluster;
                }
                let i = ((guest - start) / cluster * 8) as usize;
                l2[i..i + 8].copy_from_slice(&(host | UNIQUE).to_be_bytes());
                output.write_all_at(&data[..count], host)?;
                host += cluster;
            }
            guest = next_raw_cluster(raw, guest + cluster, size)?;
        }
        if table != 0 {
            pointer.copy_from_slice(&(table | UNIQUE).to_be_bytes());
            output.write_all_at(&l2, table)?;
        }
    }
    output.write_all_at(&l1, cluster)?;
    write_refcounts(output, host)?;

    let mut header = [0; HEADER_V3_SIZE];
    header[..4].copy_from_slice(MAGIC);
    header[4..8].copy_from_slice(&3_u32.to_be_bytes());
    header[20..24].copy_from_slice(&cluster.trailing_zeros().to_be_bytes());
    header[24..32].copy_from_slice(&size.to_be_bytes());
    header[36..40].copy_from_slice(&(l1_entries as u32).to_be_bytes());
    header[40..48].copy_from_slice(&cluster.to_be_bytes());
    header[48..56].copy_from_slice(&host.to_be_bytes());
    header[56..60].copy_from_slice(&1_u32.to_be_bytes()); // One refcount table cluster.
    header[96..100].copy_from_slice(&4_u32.to_be_bytes()); // 16-bit refcounts.
    header[100..104].copy_from_slice(&(HEADER_V3_SIZE as u32).to_be_bytes());
    output.write_all_at(&header, 0)?;
    Ok(())
}

fn next_raw_cluster(raw: &File, offset: u64, size: u64) -> io::Result<u64> {
    if offset >= size {
        return Ok(size);
    }
    let data = unsafe { libc::lseek(raw.as_raw_fd(), offset as libc::off_t, libc::SEEK_DATA) };
    if data >= 0 {
        let cluster = EXPORT_CLUSTER as u64;
        return Ok((data as u64 / cluster * cluster).min(size));
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ENXIO) => Ok(size),
        Some(libc::EINVAL | libc::EOPNOTSUPP) => Ok(offset),
        _ => Err(error),
    }
}

fn write_refcounts(output: &File, table_offset: u64) -> Result<()> {
    let cluster = EXPORT_CLUSTER as u64;
    let refs_per_block = cluster / 2;
    // The table and its blocks are themselves allocated, with refcount one.
    let before_blocks = table_offset / cluster + 1;
    let blocks = before_blocks.div_ceil(refs_per_block - 1);
    ensure!(
        blocks <= cluster / 8,
        "QCOW2 refcount table exceeds one cluster"
    );
    let mut table = vec![0; EXPORT_CLUSTER];
    let mut block = vec![0; EXPORT_CLUSTER];
    let mut remaining = before_blocks + blocks;
    for (index, pointer) in table.chunks_exact_mut(8).take(blocks as usize).enumerate() {
        let offset = table_offset + (index as u64 + 1) * cluster;
        pointer.copy_from_slice(&offset.to_be_bytes());
        let count = remaining.min(refs_per_block);
        for (i, entry) in block.chunks_exact_mut(2).enumerate() {
            entry[1] = u8::from((i as u64) < count);
        }
        output.write_all_at(&block, offset)?;
        remaining -= count;
    }
    output.write_all_at(&table, table_offset)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Write, os::unix::fs::MetadataExt};

    #[test]
    fn round_trip_preserves_sparse_data_across_l2_tables_and_partial_cluster() {
        let raw = tempfile::tempfile().unwrap();
        let qcow2 = tempfile::tempfile().unwrap();
        let restored = tempfile::tempfile().unwrap();
        let size = MAX_DISK - 512;
        raw.set_len(size).unwrap();
        let locations = [0, (512 << 20) + 4096, size - 512];
        for offset in locations {
            raw.write_all_at(&[0x85; 512], offset).unwrap();
        }
        export(&raw, &qcow2).unwrap();
        assert!(qcow2.metadata().unwrap().len() < 1 << 20);
        import(&qcow2, &restored).unwrap();
        assert_eq!(restored.metadata().unwrap().len(), size);
        assert!(restored.metadata().unwrap().blocks() * 512 < 1 << 20);
        for offset in locations {
            let mut block = [0; 512];
            restored.read_exact_at(&mut block, offset).unwrap();
            assert_eq!(block, [0x85; 512]);
        }
        let mut hole = [0xff; 512];
        restored.read_exact_at(&mut hole, 1 << 20).unwrap();
        assert_eq!(hole, [0; 512]);
    }

    #[test]
    fn import_rejects_external_dependencies_and_truncated_mappings() {
        let raw = tempfile::tempfile().unwrap();
        raw.set_len(512).unwrap();
        raw.write_all_at(&[1], 0).unwrap();
        let qcow2 = tempfile::tempfile().unwrap();
        export(&raw, &qcow2).unwrap();
        let target = tempfile::tempfile().unwrap();

        qcow2.write_all_at(&80_u64.to_be_bytes(), 8).unwrap();
        assert!(
            import(&qcow2, &target)
                .unwrap_err()
                .to_string()
                .contains("backing files")
        );
        qcow2.write_all_at(&0_u64.to_be_bytes(), 8).unwrap();
        qcow2.write_all_at(&(1_u64 << 2).to_be_bytes(), 72).unwrap();
        assert!(
            import(&qcow2, &target)
                .unwrap_err()
                .to_string()
                .contains("external data files")
        );
        qcow2.write_all_at(&0_u64.to_be_bytes(), 72).unwrap();

        qcow2.set_len((2 * EXPORT_CLUSTER) as u64).unwrap();
        assert!(
            import(&qcow2, &target)
                .unwrap_err()
                .to_string()
                .contains("L2 table")
        );
    }

    #[test]
    fn deflate_must_produce_exactly_one_cluster() {
        let mut compressor =
            flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
        compressor.write_all(&[42; 512]).unwrap();
        let compressed = compressor.finish().unwrap();
        let mut result = [0; 512];
        decompress(Compression::Deflate, &compressed, &mut result).unwrap();
        assert_eq!(result, [42; 512]);
        assert!(decompress(Compression::Deflate, &compressed, &mut result[..511]).is_err());
        assert!(decompress(Compression::Deflate, &compressed[..2], &mut result).is_err());
    }
}
