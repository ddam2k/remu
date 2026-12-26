use anyhow::{Context, Result, bail, ensure};
use axum::{
    Json,
    http::header,
    response::{IntoResponse, Response},
};
use flate2::{Compression, bufread::GzDecoder, write::GzEncoder};
use lzma_rust2::{CheckType, XzOptions, XzReader, XzWriter};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    io::{Read, Write},
    ops::Range,
};

const LIMIT: usize = 512 << 20;
pub(crate) const MAX_PATCH: u64 = 32 << 20;
const MAX_FILE: usize = 16 << 20;
const MAX_ENTRIES: usize = 100_000;
const LZ4_BLOCK: usize = 8 << 20;
const LZ4_MAGIC: &[u8] = b"\x02\x21\x4c\x18";

#[derive(Clone, Copy, Serialize)]
enum Format {
    Cpio,
    Gzip,
    Xz,
    Zstd,
    Lz4,
}

impl Format {
    fn detect(bytes: &[u8]) -> Result<Self> {
        if bytes.starts_with(b"070701") || bytes.starts_with(b"070702") {
            Ok(Self::Cpio)
        } else if bytes.starts_with(b"\x1f\x8b") {
            Ok(Self::Gzip)
        } else if bytes.starts_with(b"\xfd7zXZ\0") {
            Ok(Self::Xz)
        } else if bytes.starts_with(b"\x28\xb5\x2f\xfd") {
            Ok(Self::Zstd)
        } else if bytes.starts_with(LZ4_MAGIC) {
            Ok(Self::Lz4)
        } else {
            bail!("unsupported initrd format")
        }
    }

    // A Linux initramfs may concatenate independently compressed archives.
    // Keep the unread suffix for the next segment.
    fn decode(self, bytes: &[u8], limit: usize) -> Result<(Vec<u8>, usize)> {
        let mut data = Vec::new();
        let mut input = bytes;
        match self {
            Self::Cpio => unreachable!(),
            Self::Gzip => {
                GzDecoder::new(&mut input)
                    .take(limit as u64 + 1)
                    .read_to_end(&mut data)?;
            }
            Self::Xz => {
                XzReader::new_mem_limit(&mut input, false, 128 << 10)
                    .take(limit as u64 + 1)
                    .read_to_end(&mut data)?;
            }
            Self::Zstd => {
                let mut decoder =
                    zstd::stream::read::Decoder::with_buffer(&mut input)?.single_frame();
                decoder.window_log_max(27)?;
                decoder.take(limit as u64 + 1).read_to_end(&mut data)?;
            }
            Self::Lz4 => {
                input = &input[4..];
                let mut block = vec![0; LZ4_BLOCK];
                while !input.is_empty() {
                    let Some(header) = input.get(..4) else { break };
                    let size = u32::from_le_bytes(header.try_into()?) as usize;
                    if size == 0 {
                        input = &input[4..];
                        break;
                    }
                    if size > lz4_flex::block::get_maximum_output_size(LZ4_BLOCK) {
                        break;
                    }
                    let compressed = input.get(4..4 + size).context("truncated LZ4 block")?;
                    let n = lz4_flex::block::decompress_into(compressed, &mut block)?;
                    ensure!(data.len() + n <= limit, "initrd expansion limit");
                    data.extend_from_slice(&block[..n]);
                    input = &input[4 + size..];
                }
            }
        }
        ensure!(
            !data.is_empty() && data.len() <= limit,
            "initrd expansion limit"
        );
        Ok((data, bytes.len() - input.len()))
    }

    fn encode(self, data: &[u8], output: &mut Vec<u8>) -> Result<()> {
        match self {
            Self::Cpio => output.extend_from_slice(data),
            Self::Gzip => {
                let mut writer = GzEncoder::new(output, Compression::default());
                writer.write_all(data)?;
                writer.finish()?;
            }
            Self::Xz => {
                let mut options = XzOptions::with_preset(6);
                options.check_type = CheckType::Crc32;
                let mut writer = XzWriter::new(output, options)?;
                writer.write_all(data)?;
                writer.finish()?;
            }
            Self::Zstd => zstd::stream::copy_encode(data, output, 3)?,
            Self::Lz4 => {
                output.extend_from_slice(LZ4_MAGIC);
                for block in data.chunks(LZ4_BLOCK) {
                    let compressed = lz4_flex::block::compress(block);
                    output.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
                    output.extend_from_slice(&compressed);
                }
            }
        }
        Ok(())
    }
}

#[derive(Serialize)]
struct Entry {
    id: usize,
    path: String,
    kind: &'static str,
    size: usize,
    mode: String,
    target: Option<String>,
    editable: bool,
    #[serde(skip)]
    data: Range<usize>,
    #[serde(skip)]
    header: usize,
}

#[derive(Default, Serialize)]
pub(crate) struct Listing {
    entries: Vec<Entry>,
    formats: Vec<Format>,
}

fn field(header: &[u8], index: usize) -> Result<usize> {
    let offset = 6 + 8 * index;
    let digits = &header[offset..offset + 8];
    ensure!(
        digits.iter().all(u8::is_ascii_hexdigit),
        "invalid CPIO field"
    );
    Ok(usize::from_str_radix(std::str::from_utf8(digits)?, 16)?)
}

fn checksum(data: &[u8]) -> u32 {
    data.iter()
        .fold(0u32, |sum, &byte| sum.wrapping_add(byte.into()))
}

// Paths are labels only. No archive entry is extracted to a host path or
// followed through a symlink. The entry number also distinguishes duplicates.
fn parse_cpio(bytes: &[u8], entries: &mut Vec<Entry>) -> Result<usize> {
    let mut offset = 0;
    loop {
        let record = offset;
        let header = bytes
            .get(offset..offset + 110)
            .context("truncated CPIO header")?;
        let crc = &header[..6] == b"070702";
        ensure!(crc || &header[..6] == b"070701", "invalid CPIO magic");
        let mode = field(header, 1)?;
        let links = field(header, 4)?;
        let size = field(header, 6)?;
        let name_len = field(header, 11)?;
        ensure!((1..=4096).contains(&name_len), "invalid CPIO filename");
        let end = offset + 110 + name_len;
        let name = bytes
            .get(offset + 110..end)
            .context("truncated CPIO name")?;
        let name = name.strip_suffix(b"\0").context("invalid CPIO filename")?;
        ensure!(!name.contains(&0), "invalid CPIO filename");
        let start = end.next_multiple_of(4);
        let data = bytes
            .get(start..start + size)
            .context("truncated CPIO data")?;
        offset = (start + size).next_multiple_of(4);
        ensure!(offset <= bytes.len(), "truncated CPIO padding");
        if crc {
            ensure!(
                checksum(data) as usize == field(header, 12)?,
                "invalid CPIO checksum"
            );
        }
        if name == b"TRAILER!!!" {
            ensure!(size == 0, "invalid CPIO trailer");
            return Ok(offset);
        }
        ensure!(entries.len() < MAX_ENTRIES, "too many initrd entries");
        let name = String::from_utf8_lossy(name);
        let path = name.trim_start_matches("./").trim_end_matches('/');
        if path == "." || path.is_empty() {
            continue;
        }
        let kind = match mode & 0o170000 {
            0o100000 => "file",
            0o040000 => "directory",
            0o120000 => "link",
            _ => "special",
        };
        let editable = kind == "file"
            && links == 1
            && size <= MAX_FILE
            && crate::disk::files::valid_path(path);
        entries.push(Entry {
            id: entries.len(),
            path: path.to_owned(),
            kind,
            size,
            mode: format!("{:04o}", mode & 0o7777),
            target: (kind == "link" && size <= 4096)
                .then(|| String::from_utf8_lossy(data).into_owned()),
            editable,
            data: start..start + size,
            header: record,
        });
    }
}

fn rewrite(
    bytes: &[u8],
    entries: &[Entry],
    changes: &mut BTreeMap<usize, Vec<u8>>,
) -> Result<Option<Vec<u8>>> {
    let mut output = Vec::new();
    let mut cursor = 0;
    for entry in entries {
        let Some(content) = changes.remove(&entry.id) else {
            continue;
        };
        ensure!(entry.editable, "initrd entry is read-only");
        let start = entry.data.start;
        let end = entry.data.end.next_multiple_of(4);
        let header = entry.header;
        output.extend_from_slice(&bytes[cursor..start]);
        let position = output.len() - (start - header);
        output[position + 54..position + 62]
            .copy_from_slice(format!("{:08x}", content.len()).as_bytes());
        if &bytes[header..header + 6] == b"070702" {
            output[position + 102..position + 110]
                .copy_from_slice(format!("{:08x}", checksum(&content)).as_bytes());
        }
        output.extend_from_slice(&content);
        output.resize(output.len().next_multiple_of(4), 0);
        cursor = end;
    }
    if cursor == 0 {
        return Ok(None);
    }
    output.extend_from_slice(&bytes[cursor..]);
    Ok(Some(output))
}

pub(crate) enum Request {
    List,
    Read(usize),
    Save(BTreeMap<usize, Vec<u8>>),
}

pub(crate) enum Reply {
    List(Listing),
    Data(Vec<u8>),
}

impl Reply {
    pub fn response(self, tag: &str) -> Result<Response> {
        let mut response = match self {
            Self::List(listing) => Json(listing).into_response(),
            Self::Data(data) => {
                ([(header::CONTENT_TYPE, "application/octet-stream")], data).into_response()
            }
        };
        response.headers_mut().insert(header::ETAG, tag.parse()?);
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, "no-store".parse()?);
        Ok(response)
    }
}

impl Request {
    pub fn read(mode: &str) -> Result<Self> {
        if mode == "list" {
            Ok(Self::List)
        } else {
            Ok(Self::Read(mode.parse::<u32>()? as usize))
        }
    }

    // Each record is a big-endian entry number, length and replacement bytes.
    pub fn changes(reader: &mut dyn Read, mut remaining: u64) -> Result<Self> {
        let mut changes = BTreeMap::new();
        while remaining > 0 {
            ensure!(
                remaining >= 8 && changes.len() < 1024,
                "invalid initrd changes"
            );
            let mut header = [0; 8];
            reader.read_exact(&mut header)?;
            let id = u32::from_be_bytes(header[..4].try_into()?) as usize;
            let size = u32::from_be_bytes(header[4..].try_into()?) as usize;
            ensure!(
                size <= MAX_FILE && size as u64 <= remaining - 8,
                "invalid initrd file size"
            );
            let mut data = vec![0; size];
            reader.read_exact(&mut data)?;
            ensure!(changes.insert(id, data).is_none(), "duplicate initrd entry");
            remaining -= 8 + size as u64;
        }
        ensure!(!changes.is_empty(), "empty initrd changes");
        Ok(Self::Save(changes))
    }

    pub fn process(mut self, image: &[u8]) -> Result<Reply> {
        let mut listing = Listing::default();
        let mut input = image;
        let mut remaining = LIMIT;
        let mut output = Vec::new();
        while !input.is_empty() {
            let padding = input.iter().take_while(|&&b| b == 0).count();
            if matches!(self, Self::Save(_)) {
                output.extend_from_slice(&input[..padding]);
            }
            input = &input[padding..];
            if input.is_empty() {
                break;
            }
            ensure!(listing.formats.len() < 128, "too many initrd segments");
            let format = Format::detect(input)?;
            // A changed compressed length can shift the next raw archive.
            // The kernel expects its CPIO header on a four-byte boundary.
            if matches!(format, Format::Cpio) && matches!(self, Self::Save(_)) {
                output.resize(output.len().next_multiple_of(4), 0);
            }
            listing.formats.push(format);
            let first = listing.entries.len();
            let decoded;
            let (bytes, consumed) = if matches!(format, Format::Cpio) {
                let size = parse_cpio(input, &mut listing.entries)?;
                (&input[..size], size)
            } else {
                let (data, size) = format
                    .decode(input, remaining)
                    .context("invalid compressed initrd")?;
                decoded = data;
                let mut cursor = 0;
                while cursor < decoded.len() {
                    if decoded[cursor] == 0 {
                        cursor += 1;
                        continue;
                    }
                    ensure!(cursor % 4 == 0, "unaligned CPIO archive");
                    let start = listing.entries.len();
                    let base = cursor;
                    cursor += parse_cpio(&decoded[cursor..], &mut listing.entries)?;
                    for entry in &mut listing.entries[start..] {
                        entry.header += base;
                        entry.data.start += base;
                        entry.data.end += base;
                    }
                }
                (decoded.as_slice(), size)
            };
            remaining = remaining
                .checked_sub(bytes.len())
                .context("initrd expansion limit")?;
            let entries = &listing.entries[first..];
            match &mut self {
                Self::Read(id) => {
                    if let Some(entry) = entries.iter().find(|entry| entry.id == *id) {
                        ensure!(
                            entry.kind == "file" && entry.size <= MAX_FILE,
                            "initrd file unavailable"
                        );
                        return Ok(Reply::Data(bytes[entry.data.clone()].to_vec()));
                    }
                }
                Self::Save(changes) => {
                    if let Some(rebuilt) = rewrite(bytes, entries, changes)? {
                        remaining = (remaining + bytes.len())
                            .checked_sub(rebuilt.len())
                            .context("initrd expansion limit")?;
                        format.encode(&rebuilt, &mut output)?;
                    } else {
                        output.extend_from_slice(&input[..consumed]);
                    }
                }
                Self::List => {}
            }
            input = &input[consumed..];
        }
        ensure!(!listing.entries.is_empty(), "empty initrd");
        match self {
            Self::List => Ok(Reply::List(listing)),
            Self::Read(_) => bail!("initrd entry not found"),
            Self::Save(changes) => {
                ensure!(changes.is_empty(), "initrd entry not found");
                ensure!(output.len() <= LIMIT, "initrd size limit");
                Ok(Reply::Data(output))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, mode: u32, bytes: &[u8]) -> Vec<u8> {
        let mut output = b"070702".to_vec();
        for field in [
            9,
            mode,
            42,
            63,
            1,
            123,
            bytes.len() as u32,
            0,
            0,
            0,
            0,
            name.len() as u32 + 1,
            checksum(bytes),
        ] {
            output.extend_from_slice(format!("{field:08x}").as_bytes());
        }
        output.extend_from_slice(name.as_bytes());
        output.resize((output.len() + 1).next_multiple_of(4), 0);
        output.extend_from_slice(bytes);
        output.resize(output.len().next_multiple_of(4), 0);
        output
    }

    #[test]
    fn preserves_prefix_and_metadata_across_compression_formats() -> Result<()> {
        let mut prefix = entry("kernel/x86/microcode/early.bin", 0o100644, b"early");
        prefix.extend(entry("TRAILER!!!", 0, b""));
        prefix.resize(512, 0);
        let mut archive = entry("./init", 0o100755, b"old");
        archive.extend(entry("sbin/init", 0o120777, b"/init"));
        archive.extend(entry("TRAILER!!!", 0, b""));
        archive.extend(entry("etc/config", 0o100600, b"abc"));
        archive.extend(entry("TRAILER!!!", 0, b""));
        for format in [
            Format::Cpio,
            Format::Gzip,
            Format::Zstd,
            Format::Xz,
            Format::Lz4,
        ] {
            let mut image = prefix.clone();
            format.encode(&archive, &mut image)?;
            let changes = BTreeMap::from([(1, b"#!/bin/sh\n".to_vec()), (3, Vec::new())]);
            let Reply::Data(repacked) = Request::Save(changes).process(&image)? else {
                unreachable!()
            };
            assert!(repacked.starts_with(&prefix));
            let Reply::List(listing) = Request::List.process(&repacked)? else {
                unreachable!()
            };
            assert_eq!(listing.entries[1].mode, "0755");
            assert_eq!(listing.entries[2].target.as_deref(), Some("/init"));
            assert_eq!(listing.entries[3].size, 0);
            let Reply::Data(content) = Request::Read(1).process(&repacked)? else {
                unreachable!()
            };
            assert_eq!(content, b"#!/bin/sh\n");
            assert!(
                Request::Save(BTreeMap::from([(2, Vec::new())]))
                    .process(&image)
                    .is_err()
            );
        }
        Ok(())
    }

    #[test]
    fn rejects_corrupt_and_oversized_archives() {
        let mut archive = entry("init", 0o100755, b"old");
        assert!(Request::List.process(&archive).is_err());
        archive.extend(entry("TRAILER!!!", 0, b""));
        assert!(Request::List.process(&archive).is_ok());
        archive[102] = b'1';
        assert!(Request::List.process(&archive).is_err());
        let mut compressed = Vec::new();
        Format::Gzip.encode(&archive, &mut compressed).unwrap();
        assert!(Format::Gzip.decode(&compressed, 10).is_err());
        assert!(Request::changes(&mut &[0u8; 16][..], 16).is_err());
    }
}
