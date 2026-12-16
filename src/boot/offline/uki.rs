use super::{MAX_INITRD, MAX_KERNEL, Partition};
use anyhow::{Context, Result, bail, ensure};
use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use object::{Architecture, LittleEndian, Object, ObjectSection, pe, read::pe::PeFile64};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    ops::Range,
};

const MAX_UKI: u64 = MAX_KERNEL + MAX_INITRD + (8 << 20);
const MAX_OCI_RAMFS: u64 = 32 << 20;
const FALLBACK: &str = "EFI/BOOT/BOOTX64.EFI";
const OCI_RELEASE: &str = "PRETTY_NAME=\"REmu Ubuntu OCI\"";
const LEGACY_EFI_CHECK: &str = "[ -d /sys/firmware/efi ]\n";
const DIRECT_INIT: &str = "remu-direct-init";

struct FatReader {
    partition: Partition,
    position: u64,
    budget: u64,
}

impl Read for FatReader {
    fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
        let count = data
            .len()
            .min(self.partition.len.saturating_sub(self.position) as usize);
        if count as u64 > self.budget {
            return Err(io::Error::other("EFI partition read limit exceeded"));
        }
        if count > 0 {
            self.partition.read_at(self.position, &mut data[..count])?;
            self.position += count as u64;
            self.budget -= count as u64;
        }
        Ok(count)
    }
}

impl Seek for FatReader {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let next = match from {
            SeekFrom::Start(position) => Some(position),
            SeekFrom::End(offset) => self.partition.len.checked_add_signed(offset),
            SeekFrom::Current(offset) => self.position.checked_add_signed(offset),
        };
        self.position = next
            .filter(|&next| next <= self.partition.len)
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "seek outside EFI partition")
            })?;
        Ok(self.position)
    }
}

impl Write for FatReader {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "EFI partition is read-only",
        ))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(super) struct Image {
    data: Vec<u8>,
    kernel: Range<usize>,
    initrd: Range<usize>,
    microcode: Range<usize>,
    legacy_init: Vec<u8>,
    pub args: String,
}

impl Image {
    pub(super) fn write(
        &self,
        kernel: &mut File,
        initrd: &mut File,
        hash: &mut Sha256,
    ) -> Result<()> {
        let kernel_data = &self.data[self.kernel.clone()];
        hash.update((kernel_data.len() as u64).to_le_bytes());
        hash.update(kernel_data);
        kernel.write_all(kernel_data)?;
        let segments = [
            &self.data[self.microcode.clone()],
            &self.data[self.initrd.clone()],
            &self.legacy_init,
        ];
        hash.update(
            (segments.iter().map(|segment| segment.len()).sum::<usize>() as u64).to_le_bytes(),
        );
        for segment in segments {
            hash.update(segment);
            initrd.write_all(segment)?;
        }
        Ok(())
    }
}

pub(super) fn load(partition: Partition) -> Result<Option<Image>> {
    let budget = partition.len.min(MAX_UKI).saturating_add(8 << 20);
    let reader = FatReader {
        partition,
        position: 0,
        budget,
    };
    let fs = fatfs::FileSystem::new(reader, fatfs::FsOptions::new())?;
    let file = match fs.root_dir().open_file(FALLBACK) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let mut data = Vec::new();
    file.take(MAX_UKI + 1).read_to_end(&mut data)?;
    ensure!(data.len() as u64 <= MAX_UKI, "UKI exceeds the size limit");
    parse(data)
}

fn parse(data: Vec<u8>) -> Result<Option<Image>> {
    let pe = PeFile64::parse(data.as_slice()).context("invalid x86-64 EFI application")?;
    let Some(kernel) = section(&pe, ".linux")? else {
        return Ok(None);
    };
    ensure!(
        pe.architecture() == Architecture::X86_64
            && pe.nt_headers().optional_header.subsystem.get(LittleEndian)
                == pe::IMAGE_SUBSYSTEM_EFI_APPLICATION,
        "the UKI must be an x86-64 EFI application"
    );
    ensure!(
        pe.section_by_name(".profile").is_none(),
        "multi-profile UKIs require firmware boot"
    );
    ensure!(
        kernel.len() as u64 <= MAX_KERNEL,
        "UKI kernel exceeds the size limit"
    );
    let initrd = section(&pe, ".initrd")?.context("UKI has no embedded initramfs")?;
    let microcode = section(&pe, ".ucode")?.unwrap_or(0..0);
    let cmdline = section(&pe, ".cmdline")?.context("UKI has no embedded kernel command line")?;
    let args = std::str::from_utf8(&data[cmdline])?
        .trim_end_matches('\0')
        .trim();
    ensure!(
        !args.is_empty() && !args.contains('\0'),
        "invalid UKI kernel command line"
    );
    let mut args = args.to_owned();
    let mut legacy_init = Vec::new();
    if let Some(osrel) = section(&pe, ".osrel")?
        && std::str::from_utf8(&data[osrel])?
            .lines()
            .any(|line| line == OCI_RELEASE)
    {
        legacy_init = adapt_oci_init(&data[initrd.clone()], &mut args)?;
    }
    ensure!(
        (initrd.len() as u64) + (microcode.len() as u64) + (legacy_init.len() as u64) <= MAX_INITRD,
        "UKI initramfs exceeds the size limit"
    );
    Ok(Some(Image {
        data,
        kernel,
        initrd,
        microcode,
        legacy_init,
        args,
    }))
}

fn section(pe: &PeFile64<'_>, name: &str) -> Result<Option<Range<usize>>> {
    let mut sections = pe
        .sections()
        .filter(|section| section.name().ok() == Some(name));
    let Some(section) = sections.next() else {
        return Ok(None);
    };
    ensure!(sections.next().is_none(), "duplicate UKI section {name}");
    let (offset, len) = section
        .file_range()
        .with_context(|| format!("empty UKI section {name}"))?;
    ensure!(
        len == section.size() && section.data().is_ok(),
        "invalid UKI section {name}"
    );
    Ok(Some(offset as usize..(offset + len) as usize))
}

fn adapt_oci_init(initrd: &[u8], args: &mut String) -> Result<Vec<u8>> {
    // The original REmu OCI /init required EFI. Direct boot can run the same
    // init with that one check removed, using a second initramfs archive.
    let mut archive = Vec::new();
    GzDecoder::new(initrd)
        .take(MAX_OCI_RAMFS + 1)
        .read_to_end(&mut archive)?;
    ensure!(
        archive.len() as u64 <= MAX_OCI_RAMFS,
        "REmu OCI initramfs exceeds the size limit"
    );
    let init = std::str::from_utf8(cpio_init(&archive)?)?;
    if !init.lines().any(|line| line == LEGACY_EFI_CHECK.trim_end()) {
        return Ok(Vec::new());
    }
    ensure!(
        init.matches(LEGACY_EFI_CHECK).count() == 1
            && args
                .split_whitespace()
                .filter(|arg| arg.starts_with("rdinit="))
                .eq(["rdinit=/init"]),
        "unexpected EFI check in REmu OCI initramfs"
    );
    *args = args
        .split_whitespace()
        .map(|arg| {
            if arg == "rdinit=/init" {
                "rdinit=/remu-direct-init"
            } else {
                arg
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    let mut extra = Vec::new();
    let init = init.replace(LEGACY_EFI_CHECK, "");
    cpio_entry(&mut extra, DIRECT_INIT, 0o100755, init.as_bytes());
    cpio_entry(&mut extra, "TRAILER!!!", 0, &[]);
    let mut gzip = GzEncoder::new(Vec::new(), Compression::fast());
    gzip.write_all(&extra)?;
    Ok(gzip.finish()?)
}

fn cpio_init(mut data: &[u8]) -> Result<&[u8]> {
    loop {
        let header = data.get(..110).context("truncated REmu OCI initramfs")?;
        ensure!(
            &header[..6] == b"070701",
            "REmu OCI initramfs must use newc"
        );
        let name_len = usize::from_str_radix(std::str::from_utf8(&header[94..102])?, 16)?;
        let file_len = usize::from_str_radix(std::str::from_utf8(&header[54..62])?, 16)?;
        let name_end = 110 + name_len;
        let name = data
            .get(110..name_end)
            .context("truncated initramfs entry name")?;
        let start = name_end.next_multiple_of(4);
        let end = start + file_len;
        match name {
            b"init\0" | b"./init\0" => {
                return data.get(start..end).context("truncated REmu OCI /init");
            }
            b"TRAILER!!!\0" => bail!("REmu OCI initramfs has no /init"),
            _ => {
                data = data
                    .get(end.next_multiple_of(4)..)
                    .context("truncated REmu OCI initramfs entry")?
            }
        }
    }
}

fn cpio_entry(archive: &mut Vec<u8>, name: &str, mode: u32, content: &[u8]) {
    archive.extend_from_slice(b"070701");
    for field in [
        0,
        mode,
        0,
        0,
        1,
        0,
        content.len() as u32,
        0,
        0,
        0,
        0,
        (name.len() + 1) as u32,
        0,
    ] {
        archive.extend_from_slice(format!("{field:08x}").as_bytes());
    }
    archive.extend_from_slice(name.as_bytes());
    archive.push(0);
    archive.resize(archive.len().next_multiple_of(4), 0);
    archive.extend_from_slice(content);
    archive.resize(archive.len().next_multiple_of(4), 0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adapts_only_the_legacy_efi_check() -> Result<()> {
        for init in [
            "#!/bin/busybox sh\necho ready\n",
            "#!/bin/busybox sh\n[ -d /sys/firmware/efi ]\necho ready\n",
        ] {
            let mut archive = Vec::new();
            cpio_entry(&mut archive, "init", 0o100755, init.as_bytes());
            cpio_entry(&mut archive, "TRAILER!!!", 0, &[]);
            let mut gzip = GzEncoder::new(Vec::new(), Compression::fast());
            gzip.write_all(&archive)?;
            let mut args = "console=ttyS0 rdinit=/init".into();
            let appended = adapt_oci_init(&gzip.finish()?, &mut args)?;
            if init.contains(LEGACY_EFI_CHECK) {
                assert_eq!(args, "console=ttyS0 rdinit=/remu-direct-init");
                let mut data = Vec::new();
                GzDecoder::new(&appended[..]).read_to_end(&mut data)?;
                assert!(
                    !data
                        .windows(LEGACY_EFI_CHECK.len())
                        .any(|w| w == LEGACY_EFI_CHECK.as_bytes())
                );
                assert!(
                    data.windows(DIRECT_INIT.len())
                        .any(|w| w == DIRECT_INIT.as_bytes())
                );
            } else {
                assert_eq!(args, "console=ttyS0 rdinit=/init");
                assert!(appended.is_empty());
            }
        }
        Ok(())
    }
}
