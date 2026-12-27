use super::{CONSOLE, DockerArchitecture, INIT, INITTAB, START, WORKLOAD, default_quiet};
use crate::boot::offline::uki::{cpio_entry, cpio_range};
use anyhow::{Context, Result, ensure};
use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use object::{LittleEndian as LE, Object, ObjectSection, pe, read::pe::PeFile64};
use std::{
    io::{Read, Write},
    mem::{offset_of, size_of},
};

const MAX_INITRD: u64 = 32 << 20;

fn parse(data: &[u8], arch: DockerArchitecture) -> Result<PeFile64<'_>> {
    let pe = PeFile64::parse(data)?;
    let expected = match arch {
        DockerArchitecture::Amd64 => object::Architecture::X86_64,
        DockerArchitecture::Arm64 => object::Architecture::Aarch64,
    };
    ensure!(
        pe.architecture() == expected
            && pe.nt_headers().optional_header.subsystem.get(LE)
                == pe::IMAGE_SUBSYSTEM_EFI_APPLICATION,
        "expected a {} EFI application",
        arch.platform()
    );
    ensure!(
        pe.section_by_name(".linux").is_some(),
        "container UKI has no kernel"
    );
    Ok(pe)
}

fn archive(pe: &PeFile64<'_>) -> Result<Vec<u8>> {
    let initrd = pe
        .section_by_name(".initrd")
        .context("container UKI has no initramfs")?;
    let mut data = Vec::new();
    GzDecoder::new(initrd.data()?)
        .take(MAX_INITRD + 1)
        .read_to_end(&mut data)?;
    ensure!(
        data.len() as u64 <= MAX_INITRD,
        "base initramfs exceeds 32 MiB"
    );
    Ok(data)
}

fn member<'a>(archive: &'a [u8], name: &str) -> Result<&'a [u8]> {
    Ok(cpio_range(archive, name)?.map_or(&[], |range| &archive[range]))
}

pub(super) fn validate(data: &[u8], arch: DockerArchitecture) -> Result<()> {
    validated_archive(&parse(data, arch)?)?;
    Ok(())
}

fn validated_archive(pe: &PeFile64<'_>) -> Result<Vec<u8>> {
    let initrd = archive(pe)?;
    let init = member(&initrd, "init")?;
    ensure!(
        init.windows(b"REMU_CONTAINER_BOOT_FAILED".len())
            .any(|part| part == b"REMU_CONTAINER_BOOT_FAILED")
            && !member(&initrd, "bin/remu-workload")?.is_empty(),
        "container base has no REmu container runtime"
    );
    Ok(initrd)
}

pub(crate) struct Runtime {
    pub kernel: Vec<u8>,
    pub initrd: Vec<u8>,
    pub args: String,
}

// Older ARM KVM hosts can boot Linux directly even when EDK II cannot run.
// Only use the embedded runtime for a REmu container UKI.
pub(super) fn arm64_runtime(data: &[u8]) -> Result<Option<Runtime>> {
    let arch = DockerArchitecture::Arm64;
    let Ok(pe) = parse(data, arch) else {
        return Ok(None);
    };
    let Ok(archive) = validated_archive(&pe) else {
        return Ok(None);
    };
    let section = |name: &str| -> Result<&[u8]> {
        Ok(pe.section_by_name(name).context("missing UKI section")?.data()?)
    };
    let command = std::str::from_utf8(section(".cmdline")?)?.trim_end_matches('\0');
    ensure!(!command.contains('\0') && command.len() <= 4096, "invalid UKI command line");
    // Direct boot supplies ttyS0 instead of ttyAMA0. Keep early kernel messages
    // visible on older ARM KVM hosts, including random pool initialization.
    let args = command
        .split_whitespace()
        .filter(|argument| !argument.starts_with("console=") && *argument != "quiet")
        .collect::<Vec<_>>()
        .join(" ");
    let mut initrd = section(".initrd")?.to_vec();
    // Older bases still contain the one-shot launcher. Overlay the script
    // for direct boot without changing the disk or its ARM64 binaries.
    if member(&archive, "bin/remu-start")? != START {
        let mut extra = Vec::new();
        cpio_entry(&mut extra, "bin/remu-start", 0o100755, START);
        cpio_entry(&mut extra, "TRAILER!!!", 0, &[]);
        let mut encoder = GzEncoder::new(&mut initrd, Compression::fast());
        encoder.write_all(&extra)?;
        encoder.finish()?;
    }
    Ok(Some(Runtime {
        kernel: section(".linux")?.to_vec(),
        initrd,
        args,
    }))
}

pub(super) fn build(data: &[u8], arch: DockerArchitecture) -> Result<Vec<u8>> {
    let pe = parse(data, arch)?;
    let original = archive(&pe)?;
    let busybox = member(&original, "bin/busybox")?;
    ensure!(
        !busybox.is_empty(),
        "busybox is missing from the base initramfs"
    );
    let workload = if arch.guest() == crate::api::Architecture::native() {
        WORKLOAD
    } else {
        let embedded = member(&original, "bin/remu-workload")?;
        if embedded.is_empty() {
            include_bytes!(concat!(env!("OUT_DIR"), "/remu-workload-cross"))
        } else {
            embedded
        }
    };
    ensure!(
        !workload.is_empty(),
        "use a registered {} container base or build REMu with its cross compiler",
        arch.platform()
    );

    let mut runtime = Vec::new();
    for name in ["bin", "etc", "dev", "proc", "sys", "guest"] {
        cpio_entry(&mut runtime, name, 0o040755, &[]);
    }
    for (name, contents) in [
        ("init", INIT),
        ("bin/busybox", busybox),
        ("bin/remu-dhcp", include_bytes!("dhcp.sh").as_slice()),
        ("bin/remu-start", START),
        ("bin/remu-console", CONSOLE),
        ("bin/remu-workload", workload),
    ] {
        cpio_entry(&mut runtime, name, 0o100755, contents);
    }
    cpio_entry(&mut runtime, "etc/inittab", 0o100644, INITTAB);
    let virtiofs = member(&original, "remu-virtiofs.ko")?;
    if !virtiofs.is_empty() {
        cpio_entry(&mut runtime, "remu-virtiofs.ko", 0o100644, virtiofs);
    }
    cpio_entry(&mut runtime, "TRAILER!!!", 0, &[]);
    let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
    encoder.write_all(&runtime)?;
    let initrd = encoder.finish()?;
    let cmdline = pe
        .section_by_name(".cmdline")
        .context("container UKI has no command line")?;
    let mut args = std::str::from_utf8(cmdline.data()?)?
        .trim_end_matches('\0')
        .trim()
        .to_owned();
    ensure!(
        !args.is_empty() && !args.contains('\0'),
        "invalid UKI command line"
    );
    default_quiet(&mut args);
    args.push('\0');
    update_sections(data, &pe, args.as_bytes(), &initrd)
}

fn put(data: &mut [u8], at: usize, value: usize) -> Result<()> {
    data.get_mut(at..at + 4)
        .context("truncated PE header")?
        .copy_from_slice(&u32::try_from(value)?.to_le_bytes());
    Ok(())
}

// Preserve the EFI stub, kernel and other sections. Only the two payloads and
// their PE directory entries change. A signed UKI must be signed again.
fn update_sections(data: &[u8], pe: &PeFile64<'_>, args: &[u8], initrd: &[u8]) -> Result<Vec<u8>> {
    use pe::{ImageFileHeader, ImageNtHeaders64, ImageOptionalHeader64, ImageSectionHeader};
    let nt = pe.nt_headers();
    let opt = &nt.optional_header;
    let section_align = opt.section_alignment.get(LE) as usize;
    let file_align = opt.file_alignment.get(LE) as usize;
    ensure!(
        section_align.is_power_of_two()
            && section_align <= 1 << 20
            && file_align.is_power_of_two()
            && file_align <= section_align,
        "invalid PE section alignment"
    );
    let nt_offset = pe.dos_header().nt_headers_offset() as usize;
    let optional = nt_offset + offset_of!(ImageNtHeaders64, optional_header);
    let table = optional + nt.file_header.size_of_optional_header.get(LE) as usize;
    let mut result = data.to_vec();
    let mut virtual_end = opt.size_of_image.get(LE) as usize;
    let mut initialized = opt.size_of_initialized_data.get(LE) as usize;
    for (name, content) in [(".cmdline", args), (".initrd", initrd)] {
        let section = pe.section_by_name(name).context("missing UKI section")?;
        let index = section
            .index()
            .0
            .checked_sub(1)
            .context("invalid PE section index")?;
        let at = table + index * size_of::<ImageSectionHeader>();
        let old_size = section.pe_section().size_of_raw_data.get(LE) as usize;
        let raw_size = content.len().next_multiple_of(file_align);
        let offset = result.len().next_multiple_of(file_align);
        let address = virtual_end.next_multiple_of(section_align);
        virtual_end = (address + content.len()).next_multiple_of(section_align);
        ensure!(
            virtual_end <= u32::MAX as usize,
            "UKI virtual image is too large"
        );
        result.resize(offset + raw_size, 0);
        result[offset..offset + content.len()].copy_from_slice(content);
        put(
            &mut result,
            at + offset_of!(ImageSectionHeader, virtual_size),
            content.len(),
        )?;
        put(
            &mut result,
            at + offset_of!(ImageSectionHeader, virtual_address),
            address,
        )?;
        put(
            &mut result,
            at + offset_of!(ImageSectionHeader, pointer_to_raw_data),
            offset,
        )?;
        put(
            &mut result,
            at + offset_of!(ImageSectionHeader, size_of_raw_data),
            raw_size,
        )?;
        initialized = initialized.saturating_sub(old_size) + raw_size;
    }
    put(
        &mut result,
        optional + offset_of!(ImageOptionalHeader64, size_of_image),
        virtual_end,
    )?;
    put(
        &mut result,
        optional + offset_of!(ImageOptionalHeader64, size_of_initialized_data),
        initialized,
    )?;
    put(
        &mut result,
        optional + offset_of!(ImageOptionalHeader64, check_sum),
        0,
    )?;
    let header = nt_offset + offset_of!(ImageNtHeaders64, file_header);
    put(
        &mut result,
        header + offset_of!(ImageFileHeader, pointer_to_symbol_table),
        0,
    )?;
    put(
        &mut result,
        header + offset_of!(ImageFileHeader, number_of_symbols),
        0,
    )?;
    if pe
        .data_directory(pe::IMAGE_DIRECTORY_ENTRY_SECURITY)
        .is_some()
    {
        let entry = optional
            + size_of::<ImageOptionalHeader64>()
            + pe::IMAGE_DIRECTORY_ENTRY_SECURITY * size_of::<pe::ImageDataDirectory>();
        result[entry..entry + 8].fill(0);
    }
    Ok(result)
}
