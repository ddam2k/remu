use crate::{
    api::Boot,
    machine::{FIRST_DATA_DISK, FIRST_EXTRA_NIC, NIC_IRQ, SHARE_SLOT, TRANSFER_SLOT},
    memory::{HIGH_RAM, LOW_LIMIT, Memory},
};
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

pub(crate) mod cloud_init;
pub(crate) mod guest_agent;
pub(crate) mod offline;

pub const OVMF: &[u8] = include_bytes!("../firmware/edk2-x86_64-code.fd");
pub const VARS: &[u8] = include_bytes!("../firmware/edk2-i386-vars.fd");
pub const OVMF_LICENSES: &str = include_str!("../firmware/edk2-licenses.txt");
pub const UEFI_VAR_BASE: u64 = HIGH_RAM - (OVMF.len() + VARS.len()) as u64;
const RSDP: u32 = 0xe0000;
const PARAMS: usize = 0x90000;
const CMDLINE: usize = 0x20000;
pub(crate) const FW_CFG_CONSOLE_SIZE: u16 = 0x100;
const FW_CFG_CONSOLE_RESIZE: u16 = 0x101;

pub(crate) fn validate_gpu_config(
    gpu_devices: &[String],
    dxg_proxy: bool,
    dxg_vram_max_mib: u32,
    dxg_vram_fixed_mib: u32,
    free_page_reporting: bool,
) -> Result<()> {
    crate::gpu::validate(gpu_devices)?;
    if dxg_proxy {
        ensure!(gpu_devices.is_empty() && !free_page_reporting,
            "DXG proxy is incompatible with VFIO GPUs and free page reporting");
    }
    ensure!(dxg_proxy || (dxg_vram_max_mib == 0 && dxg_vram_fixed_mib == 0),
        "GPU VRAM limits require the DXG proxy");
    ensure!(dxg_vram_max_mib == 0 || dxg_vram_fixed_mib <= dxg_vram_max_mib,
        "fixed GPU VRAM must not exceed maximum GPU VRAM");
    ensure!(gpu_devices.is_empty() || !free_page_reporting,
        "GPU DMA requires pinned guest memory; disable free page reporting");
    Ok(())
}

pub fn validate(b: &Boot) -> Result<()> {
    if b.guest_agent_install {
        ensure!(
            b.guest_agent && b.architecture == crate::api::Architecture::X86_64
                && b.order == "disk" && !b.disk.is_empty() && b.create_disk_gib == 0
                && b.seed.is_empty(),
            "automatic Guest Agent installation needs an x86-64 boot disk, vsock and a free seed slot"
        );
    }
    if b.architecture == crate::api::Architecture::Aarch64 {
        ensure!(
            (1..=8).contains(&b.cpus) && (!b.kernel.is_empty()
                || (b.firmware == "uefi" && !b.disk.is_empty() && b.initrd.is_empty())),
            "ARM64 KVM requires 1–8 vCPUs (GICv2) and a kernel or UEFI disk"
        );
        ensure!(
            b.bios.is_empty() && b.cdrom.is_empty() && b.seed.is_empty()
                && b.cloud_init.is_none() && !b.fast_boot && b.order == "disk"
                && b.overlay_base.is_empty() && b.overlay_size_bytes.is_none()
                && b.data_disks.is_empty() && !crate::rbd::is_uri(&b.disk)
                && (b.disk.is_empty() || b.disk_controller == "virtio-blk")
                && (b.no_network || b.nic == "virtio-net")
                && b.autostart.is_none() && b.container_env.is_none()
                && b.gpu_devices.is_empty() && b.shared_folder.is_empty()
                && !b.file_transfer && !b.graphics && !b.serial_log
                && !b.free_page_reporting && (!b.memory_stats || b.guest_agent) && !b.debug_firmware,
            "ARM64 supports Linux direct boot or UEFI RAW disk boot, virtio-net and serial console"
        );
        ensure!(!b.dxg_proxy || (b.dxg_vram_max_mib == 0 && b.dxg_vram_fixed_mib == 0),
            "ARM64 CUDA proxy does not support DXG VRAM reservation/limits");
    }
    validate_gpu_config(
        &b.gpu_devices, b.dxg_proxy, b.dxg_vram_max_mib, b.dxg_vram_fixed_mib,
        b.free_page_reporting,
    )?;
    if let Some(startup) = &b.autostart {
        startup.validate()?;
        ensure!(
            !startup.enabled || !b.disk.is_empty(),
            "autostart requires a boot disk"
        );
        if startup.container {
            ensure!(
                !b.disk.is_empty()
                    && !crate::rbd::is_uri(&b.disk)
                    && b.create_disk_gib == 0
                    && b.order == "disk"
                    && b.disk_controller == "virtio-blk"
                    && b.kernel.is_empty(),
                "Docker autostart requires an existing Docker RAW image booting from virtio-blk with its original kernel"
            );
        }
    }
    if let Some(env) = &b.container_env {
        env.validate()?;
        ensure!(
            !b.disk.is_empty()
                && !crate::rbd::is_uri(&b.disk)
                && b.create_disk_gib == 0
                && b.order == "disk"
                && b.disk_controller == "virtio-blk"
                && b.kernel.is_empty(),
            "container environment requires an existing Docker RAW image booting from virtio-blk with its original kernel"
        );
    }
    ensure!(
        crate::machine::video::valid_display(b.vram_mib, b.max_width, b.max_height),
        "display requires 16/32/64 MiB VRAM and a supported maximum resolution"
    );
    ensure!(
        b.shared_folder.is_empty() || crate::cephfs::CephFs::valid_export(&b.shared_folder),
        "shared_folder must be remu-share or remu-share/NAME"
    );
    if !b.shared_mount_path.is_empty() {
        ensure!(
            !b.shared_folder.is_empty() && !b.disk.is_empty() && b.seed.is_empty(),
            "automatic shared folder mounting requires an export and a boot disk, and uses the seed slot"
        );
        let path = &b.shared_mount_path;
        ensure!(
            path.len() <= 1024
                && path.strip_prefix('/').is_some_and(|path| {
                    path.split('/').all(|part| {
                        !matches!(part, "" | "." | "..")
                            && part.len() <= 255
                            && !part.chars().any(char::is_control)
                    })
                })
                && !matches!(
                    path.split('/').nth(1),
                    Some("dev" | "proc" | "sys" | "run" | ".remu-container")
                ),
            "shared_mount_path must be an absolute directory path such as /mnt/share"
        );
    }
    ensure!(
        b.shared_group_users.is_empty() || !b.shared_mount_path.is_empty(),
        "shared_group_users requires automatic shared folder mounting"
    );
    ensure!(
        b.shared_group_users.len() <= 32
            && b.shared_group_users.iter().all(|user| {
                let name = user.strip_suffix('$').unwrap_or(user);
                !name.is_empty()
                    && name.len() <= 63
                    && !name.starts_with('-')
                    && !user.bytes().all(|byte| byte.is_ascii_digit())
                    && name
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
            }),
        "shared_group_users must contain at most 32 Linux account names"
    );
    ensure!(
        b.data_disks.len() <= 7,
        "a VM supports at most seven data disks"
    );
    if !b.data_disks.is_empty() {
        ensure!(
            crate::rbd::is_uri(&b.disk),
            "data disks require an RBD boot disk"
        );
    }
    let mut disk_names = std::collections::HashSet::new();
    for uri in std::iter::once(&b.disk).chain(&b.data_disks) {
        if crate::rbd::is_uri(uri) {
            crate::rbd::parse(uri)?;
            ensure!(disk_names.insert(uri), "a disk is attached more than once");
        } else if uri != &b.disk {
            bail!("data disks must be RBD images");
        }
    }
    ensure!(
        b.create_disk_gib == 0 || !crate::rbd::is_uri(&b.disk),
        "create RBD images with remu disk create before starting the VM"
    );
    ensure!((1..=16).contains(&b.cpus), "cpus must be 1–16");
    ensure!(
        (256..=65536).contains(&b.memory_mib),
        "memory_mib must be 256–65536"
    );
    ensure!(
        b.create_disk_gib <= 128 && (b.create_disk_gib == 0 || !b.disk.is_empty()),
        "creating a disk requires a path and size of 1–128 GiB"
    );
    ensure!(
        b.overlay_base.is_empty()
            || (crate::cluster::valid_name(&b.overlay_base)
                && Path::new(&b.disk).is_absolute()
                && b.disk.ends_with(".raw")
                && b.create_disk_gib == 0
                && !b.fast_boot),
        "an overlay requires a managed RAW base, a new RAW path and firmware or explicit kernel boot"
    );
    if let Some(size) = b.overlay_size_bytes {
        ensure!(
            !b.overlay_base.is_empty(),
            "overlay size requires an overlay base"
        );
        ensure!(
            (512..=crate::disk::MAX_DISK).contains(&size) && size % 512 == 0,
            "overlay size must be a multiple of 512 bytes and at most 128 GiB"
        );
    }
    ensure!(
        matches!(b.firmware.as_str(), "bios" | "uefi"),
        "firmware must be bios or uefi"
    );
    ensure!(
        matches!(b.order.as_str(), "disk" | "cdrom"),
        "boot order must be disk or cdrom"
    );
    ensure!(
        matches!(b.disk_controller.as_str(), "ide" | "virtio-blk"),
        "invalid disk controller"
    );
    ensure!(
        !crate::rbd::is_uri(&b.disk) || b.disk_controller == "virtio-blk",
        "RBD disks require virtio-blk"
    );
    ensure!(
        matches!(b.nic.as_str(), "rtl8139" | "virtio-net"),
        "invalid NIC"
    );
    ensure!(
        b.bios.is_empty() || b.firmware == "bios",
        "custom BIOS requires bios firmware"
    );
    ensure!(
        b.seed.is_empty() || !b.cdrom.is_empty(),
        "seed requires cdrom"
    );
    if let Some(config) = &b.cloud_init {
        ensure!(
            !b.disk.is_empty() && b.seed.is_empty(),
            "cloud-init requires a boot disk and uses the seed CD-ROM slot"
        );
        cloud_init::validate(config)?;
    }
    if b.fast_boot {
        ensure!(
            !crate::rbd::is_uri(&b.disk),
            "RBD fast boot profiles are not supported"
        );
        ensure!(
            !b.disk.is_empty()
                && b.create_disk_gib == 0
                && b.order == "disk"
                && b.kernel.is_empty()
                && b.initrd.is_empty(),
            "fast boot requires an existing disk and a boot profile"
        );
    } else if b.kernel.is_empty() {
        ensure!(
            b.initrd.is_empty() && b.append.is_empty(),
            "initrd and append require a kernel"
        );
    }
    if b.kernel.is_empty() {
        ensure!(
            !b.disk.is_empty() || !b.cdrom.is_empty(),
            "provide a disk, ISO or kernel"
        );
        ensure!(
            b.order != "cdrom" || !b.cdrom.is_empty(),
            "cdrom boot requires an ISO"
        );
    } else {
        ensure!(
            b.bios.is_empty() && b.order == "disk",
            "explicit kernel cannot use custom BIOS or cdrom boot order"
        );
    }
    Ok(())
}

pub fn can_snapshot(b: &Boot) -> bool {
    if b.architecture == crate::api::Architecture::Aarch64 {
        return !b.kernel.is_empty() && !b.disk.is_empty() && (b.no_network || b.nic == "virtio-net") && !b.guest_agent
            && !b.dxg_proxy && b.disk_controller == "virtio-blk" && b.overlay_base.is_empty()
            && !crate::rbd::is_uri(&b.disk);
    }
    b.architecture == crate::api::Architecture::X86_64
        && b.gpu_devices.is_empty()
        && (!b.dxg_proxy || crate::dxg::snapshot_available())
        && b.shared_folder.is_empty()
        && !b.file_transfer
        && !b.guest_agent
        && !b.kernel.is_empty()
        && !crate::rbd::is_uri(&b.disk)
        && b.data_disks.is_empty()
        && !b.disk.is_empty()
        && b.cdrom.is_empty()
        && b.disk_controller == "virtio-blk"
        && (b.no_network || b.nic == "virtio-net")
}

#[derive(Deserialize)]
struct Profile {
    kernel: String,
    initrd: String,
    args: String,
}

pub fn profile(b: &Boot) -> Result<Boot> {
    let path = offline::profile_path(Path::new(&b.disk));
    let profile: Profile = serde_json::from_slice(&image(&path, 64 << 10)?)?;
    ensure!(
        !profile.kernel.is_empty() && !profile.initrd.is_empty() && !profile.args.trim().is_empty(),
        "boot profile requires kernel, initrd and args"
    );
    let parent = path.parent().unwrap_or(Path::new("."));
    let mut active = b.clone();
    active.kernel = parent.join(profile.kernel).to_string_lossy().into_owned();
    active.initrd = parent.join(profile.initrd).to_string_lossy().into_owned();
    active.append = format!("{} {}", profile.args, b.append).trim().into();
    Ok(active)
}

fn image(path: &Path, limit: usize) -> Result<Vec<u8>> {
    let info = fs::metadata(path).with_context(|| format!("open {}", path.display()))?;
    ensure!(
        info.is_file() && info.len() > 0 && info.len() <= limit as u64,
        "invalid image size for {}",
        path.display()
    );
    use std::io::Read;
    let mut data = Vec::new();
    fs::File::open(path)?
        .take(limit as u64 + 1)
        .read_to_end(&mut data)?;
    ensure!(
        data.len() <= limit,
        "image grew while reading {}",
        path.display()
    );
    Ok(data)
}

pub fn rom(b: &Boot) -> Result<Vec<u8>> {
    if !b.kernel.is_empty() {
        return Ok(Vec::new());
    }
    if b.firmware == "uefi" {
        return Ok(OVMF.to_vec());
    }
    let path = if b.bios.is_empty() {
        let exe = std::env::current_exe()?;
        let name = if b.disk_controller == "virtio-blk" {
            "bios-256k.bin"
        } else {
            "bios.bin"
        };
        [
            exe.parent().unwrap_or(Path::new(".")),
            Path::new("/usr/share/seabios"),
        ]
        .into_iter()
        .map(|dir| dir.join(name))
        .find(|path| path.is_file())
        .context("SeaBIOS ROM missing; install SeaBIOS or set --bios")?
    } else {
        PathBuf::from(&b.bios)
    };
    let code = image(&path, 256 << 10)?;
    ensure!(
        matches!(code.len(), 131072 | 262144),
        "SeaBIOS ROM must be 128 or 256 KiB"
    );
    Ok(code)
}

pub fn le16(data: &[u8], i: usize) -> u16 {
    u16::from_le_bytes(data[i..i + 2].try_into().unwrap())
}
pub fn le32(data: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(data[i..i + 4].try_into().unwrap())
}
pub fn le64(data: &[u8], i: usize) -> u64 {
    u64::from_le_bytes(data[i..i + 8].try_into().unwrap())
}
pub fn p16(data: &mut [u8], i: usize, n: u16) {
    data[i..i + 2].copy_from_slice(&n.to_le_bytes());
}
pub fn p32(data: &mut [u8], i: usize, n: u32) {
    data[i..i + 4].copy_from_slice(&n.to_le_bytes());
}
pub fn p64(data: &mut [u8], i: usize, n: u64) {
    data[i..i + 8].copy_from_slice(&n.to_le_bytes());
}

pub fn linux(memory: &mut Memory, config: &Boot) -> Result<(u64, u64)> {
    linux_with_nics(memory, config, 0)
}

fn linux_cmdline(kernel: &[u8], append: &str) -> Result<String> {
    ensure!(
        kernel.len() >= 0x268
            && le16(kernel, 0x1fe) == 0xaa55
            && &kernel[0x202..0x206] == b"HdrS"
            && le16(kernel, 0x206) >= 0x20c
            && kernel[0x211] & 1 != 0
            && le16(kernel, 0x236) & 1 != 0,
        "expected a 64-bit Linux bzImage"
    );
    let args = format!("console=ttyS0,115200n8 {}\0", append.trim());
    ensure!(
        !append.contains('\0')
            && args.len() <= (le32(kernel, 0x238) as usize).min(PARAMS - CMDLINE),
        "invalid kernel command line"
    );
    Ok(args)
}

pub(crate) fn linux_with_nics(
    memory: &mut Memory,
    config: &Boot,
    extra_nics: usize,
) -> Result<(u64, u64)> {
    let max = memory.len.min(LOW_LIMIT);
    let kernel = image(Path::new(&config.kernel), max)?;
    let initrd = if config.initrd.is_empty() {
        Vec::new()
    } else {
        image(Path::new(&config.initrd), max)?
    };
    let args = linux_cmdline(&kernel, &config.append)?;
    let setup = if kernel[0x1f1] == 0 {
        4
    } else {
        usize::from(kernel[0x1f1])
    };
    let payload = (setup + 1) * 512;
    let end = usize::from(kernel[0x201]) + 0x202;
    ensure!(
        end >= 0x268 && end <= payload && payload < kernel.len(),
        "invalid bzImage setup header"
    );
    let load = if kernel[0x234] != 0 {
        let addr = le64(&kernel, 0x258);
        let align = u64::from(le32(&kernel, 0x230));
        ensure!(
            align.is_power_of_two() && addr >= 0x100000 && addr.is_multiple_of(align),
            "invalid Linux kernel alignment"
        );
        addr
    } else {
        0x100000
    };
    let work = (le32(&kernel, 0x260) as usize).max(kernel.len() - payload);
    ensure!(
        load <= max as u64 && work <= max - load as usize,
        "insufficient guest memory for kernel"
    );
    let mut initrd_addr = 0;
    if !initrd.is_empty() {
        let limit = max.min(le32(&kernel, 0x22c) as usize + 1);
        initrd_addr = limit
            .checked_sub(initrd.len())
            .context("initrd is too large")?
            & !4095;
        ensure!(
            initrd_addr >= load as usize + work,
            "initrd overlaps kernel"
        );
        ensure!(
            memory.write(initrd_addr as u64, &initrd),
            "invalid initrd mapping"
        );
    }
    let mut params = [0; 4096];
    params[0x1f1..end].copy_from_slice(&kernel[0x1f1..end]);
    params[0x210] = 0xff;
    params[0x211] &= !0x80;
    p32(&mut params, 0x214, load as u32);
    p32(&mut params, 0x218, initrd_addr as u32);
    p32(&mut params, 0x21c, initrd.len() as u32);
    p32(&mut params, 0x228, CMDLINE as u32);
    p64(&mut params, 0x70, RSDP as u64);
    let ranges = e820(memory, false);
    params[0x1e8] = (ranges.len() / 20) as u8;
    params[0x2d0..0x2d0 + ranges.len()].copy_from_slice(&ranges);
    let (mut root, mut tables, pointers, offsets) = tables(config, extra_nics);
    let base = RSDP + 64;
    relocate(&mut root, 16, 4, base + offsets[0]);
    relocate(&mut root, 24, 8, base + offsets[1]);
    checksum(&mut root[..20], 8);
    checksum(&mut root, 32);
    for &(offset, target, size) in &pointers {
        relocate(&mut tables, offset, size, base + offsets[target]);
    }
    for &offset in &offsets {
        let index = offset as usize;
        if &tables[index..index + 4] != b"FACS" {
            let len = le32(&tables, index + 4) as usize;
            checksum(&mut tables[index..index + len], 9);
        }
    }
    for (address, bytes) in [
        (RSDP as u64, root.as_slice()),
        (base as u64, &tables),
        (PARAMS as u64, &params),
        (CMDLINE as u64, args.as_bytes()),
        (load, &kernel[payload..]),
    ] {
        ensure!(
            memory.write(address, bytes),
            "invalid boot image mapping at {address:#x}"
        );
    }
    Ok((load, PARAMS as u64))
}

fn e820(memory: &Memory, firmware: bool) -> Vec<u8> {
    let mut data = Vec::new();
    let mut add = |addr: u64, len: u64, kind: u32| {
        data.extend_from_slice(&addr.to_le_bytes());
        data.extend_from_slice(&len.to_le_bytes());
        data.extend_from_slice(&kind.to_le_bytes());
    };
    if firmware {
        add(0, memory.low as u64, 1);
    } else {
        add(0, 0x9fc00, 1);
        add(0x9fc00, 0x60400, 2);
        add(0x100000, (memory.low - 0x100000) as u64, 1);
    }
    if memory.len > memory.low {
        add(HIGH_RAM, (memory.len - memory.low) as u64, 1);
    }
    data
}

fn checksum(data: &mut [u8], index: usize) {
    data[index] = 0;
    data[index] = 0u8.wrapping_sub(data.iter().copied().fold(0, u8::wrapping_add));
}

fn header(signature: &[u8; 4], len: usize, revision: u8) -> Vec<u8> {
    let mut acpi = vec![0; len];
    acpi[..4].copy_from_slice(signature);
    p32(&mut acpi, 4, len as u32);
    acpi[8] = revision;
    acpi[10..16].copy_from_slice(b"REMU  ");
    acpi[16..24].copy_from_slice(b"REMU PC ");
    p32(&mut acpi, 24, 1);
    acpi[28..32].copy_from_slice(b"REMU");
    acpi
}

type Pointer = (usize, usize, u8);
fn tables(b: &Boot, extra_nics: usize) -> (Vec<u8>, Vec<u8>, Vec<Pointer>, [u32; 6]) {
    let mut root = vec![0; 36];
    root[..8].copy_from_slice(b"RSD PTR ");
    root[9..15].copy_from_slice(b"REMU  ");
    root[15] = 2;
    p32(&mut root, 20, 36);
    let mut fadt = header(b"FACP", 244, 3);
    p16(&mut fadt, 46, 9);
    for (offset, port) in [(56, 0x600), (64, 0x604), (76, 0x608)] {
        p32(&mut fadt, offset, port);
    }
    fadt[88] = 4;
    fadt[89] = 2;
    fadt[91] = 4;
    p16(&mut fadt, 96, 0xffff);
    p16(&mut fadt, 98, 0xffff);
    fadt[108] = 0x32;
    p16(&mut fadt, 109, 5);
    p32(&mut fadt, 112, 0x401);
    for (offset, width, port) in [
        (116, 8, 0xcf9),
        (148, 32, 0x600),
        (172, 16, 0x604),
        (208, 32, 0x608),
    ] {
        fadt[offset] = 1;
        fadt[offset + 1] = width;
        p64(&mut fadt, offset + 4, port);
    }
    fadt[128] = 6;
    let mut facs = vec![0; 64];
    facs[..4].copy_from_slice(b"FACS");
    p32(&mut facs, 4, 64);
    facs[32] = 1;
    let mut aml = vec![
        8, b'_', b'S', b'5', b'_', 0x12, 8, 4, 0x0a, 5, 0x0a, 5, 0, 0,
    ];
    aml.extend(devices(b, extra_nics));
    let mut dsdt = header(b"DSDT", 36 + aml.len(), 2);
    dsdt[36..].copy_from_slice(&aml);
    let count = usize::from(b.cpus);
    let mut madt = header(b"APIC", 44 + 8 * count + 28, 1);
    p32(&mut madt, 36, 0xfee00000);
    p32(&mut madt, 40, 1);
    for i in 0..b.cpus {
        let offset = 44 + usize::from(i) * 8;
        madt[offset..offset + 8].copy_from_slice(&[0, 8, i, i, 1, 0, 0, 0]);
    }
    madt[44 + 8 * count..].copy_from_slice(&[
        1, 12, b.cpus, 0, 0, 0, 0xc0, 0xfe, 0, 0, 0, 0, 2, 10, 0, 0, 2, 0, 0, 0, 0, 0, 4, 6, 0xff,
        0, 0, 1,
    ]);
    let mut packed = Vec::new();
    let mut offsets = [0; 6];
    for (i, table) in [
        header(b"RSDT", 44, 1),
        header(b"XSDT", 52, 1),
        fadt,
        facs,
        dsdt,
        madt,
    ]
    .into_iter()
    .enumerate()
    {
        packed.resize(packed.len().next_multiple_of(64), 0);
        offsets[i] = packed.len() as u32;
        packed.extend(table);
    }
    let pointers = [
        (0, 36, 2, 4),
        (0, 40, 5, 4),
        (1, 36, 2, 8),
        (1, 44, 5, 8),
        (2, 36, 3, 4),
        (2, 40, 4, 4),
        (2, 132, 3, 8),
        (2, 140, 4, 8),
    ]
    .into_iter()
    .map(|(from, offset, to, width)| (offset + offsets[from] as usize, to, width))
    .collect();
    (root, packed, pointers, offsets)
}

fn relocate(data: &mut [u8], offset: usize, size: u8, addr: u32) {
    if size == 4 {
        p32(data, offset, addr);
    } else {
        p64(data, offset, u64::from(addr));
    }
}

fn package(op: &[u8], body: &[u8]) -> Vec<u8> {
    let mut data = op.to_vec();
    if body.len() < 63 {
        data.push((body.len() + 1) as u8);
    } else {
        let len = body.len() + 2;
        data.extend([0x40 | (len & 15) as u8, (len >> 4) as u8]);
    }
    data.extend(body);
    data
}

fn integer(value: u32) -> Vec<u8> {
    match value {
        0..=1 => vec![value as u8],
        2..=255 => vec![10, value as u8],
        _ => [&[12][..], &value.to_le_bytes()].concat(),
    }
}

fn name(key: &[u8; 4], value: &[u8]) -> Vec<u8> {
    [&[8][..], key, value].concat()
}
fn device(key: &[u8; 4], body: &[u8]) -> Vec<u8> {
    package(&[0x5b, 0x82], &[&key[..], body].concat())
}
fn resources(mut raw: Vec<u8>) -> Vec<u8> {
    raw.extend([0x79, 0]);
    name(
        b"_CRS",
        &package(&[0x11], &[integer(raw.len() as u32), raw].concat()),
    )
}
fn devices(b: &Boot, extra_nics: usize) -> Vec<u8> {
    let mut body = name(b"_HID", &integer(0x030ad041));
    for key in [b"_UID", b"_BBN", b"_SEG"] {
        body.extend(name(key, &[0]));
    }
    let mut raw = vec![0x88, 13, 0, 2, 0x0c, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0];
    for (kind, flags, lo, hi) in [(1, 3, 0u32, 0xffffu32), (0, 1, 0x80000000, 0xfebfffff)] {
        raw.extend([0x87, 23, 0, kind, 0x0c, flags]);
        for v in [0, lo, hi, 0, hi - lo + 1] {
            raw.extend(v.to_le_bytes());
        }
    }
    if !b.gpu_devices.is_empty() {
        let lo = crate::gpu::MMIO64_START;
        let hi = crate::gpu::MMIO64_END - 1;
        // QWordMemory, producer, fixed bounds, prefetchable memory.
        raw.extend([0x8a, 43, 0, 0, 0x0c, 0x07]);
        for value in [0, lo, hi, 0, hi - lo + 1] {
            raw.extend(value.to_le_bytes());
        }
    }
    body.extend(resources(raw));
    let mut routes = vec![0];
    for (enabled, slot, irq) in [
        (!b.no_network, 3, u32::from(NIC_IRQ)),
        (
            !b.disk.is_empty() && b.disk_controller == "virtio-blk",
            4,
            10,
        ),
        (b.free_page_reporting, 5, 5),
    ]
    .into_iter()
    .chain((0..extra_nics).map(|i| {
        (
            true,
            u32::from(FIRST_EXTRA_NIC) + i as u32,
            u32::from(NIC_IRQ),
        )
    }))
    .chain((0..if b.guest_agent { 7 } else { b.data_disks.len() }).map(|i| (true, u32::from(FIRST_DATA_DISK) + i as u32, 10)))
    .chain(std::iter::once((
        !b.shared_folder.is_empty(),
        u32::from(SHARE_SLOT),
        10,
    )))
    .chain(std::iter::once((
        b.file_transfer,
        u32::from(TRANSFER_SLOT),
        10,
    )))
    .chain(std::iter::once((b.guest_agent, u32::from(crate::vsock::SLOT), 10)))
    .chain(std::iter::once((b.dxg_proxy, u32::from(crate::dxg::PCI_ID >> 3), 10))) {
        if enabled {
            routes[0] += 1;
            routes.extend(package(
                &[0x12],
                &[
                    vec![4],
                    integer(slot << 16 | 0xffff),
                    vec![0, 0],
                    integer(irq),
                ]
                .concat(),
            ));
        }
    }
    if routes[0] != 0 {
        body.extend(name(b"_PRT", &package(&[0x12], &routes)));
    }
    let mut isa = name(b"_ADR", &integer(0x10000));
    for (key, id, res) in [
        (b"COM1", 0x0105d041, &[0x4b, 0xf8, 3, 8, 0x22, 0x10, 0][..]),
        (b"RTC0", 0x000bd041, &[0x4b, 0x70, 0, 2, 0x22, 0, 1]),
        (
            b"PIC0",
            0x0000d041,
            &[0x4b, 0x20, 0, 2, 0x4b, 0xa0, 0, 2, 0x22, 4, 0],
        ),
        (b"PIT0", 0x0001d041, &[0x4b, 0x40, 0, 4, 0x22, 1, 0]),
    ] {
        isa.extend(device(
            key,
            &[name(b"_HID", &integer(id)), resources(res.to_vec())].concat(),
        ));
    }
    if b.serial_log {
        isa.extend(device(
            b"COM2",
            &[
                name(b"_HID", &integer(0x0105d041)),
                resources(vec![0x4b, 0xf8, 2, 8, 0x22, 0x08, 0]),
            ]
            .concat(),
        ));
    }
    isa.extend(device(
        b"FWCF",
        &[
            name(b"_HID", b"\x0dQEMU0002\0"),
            resources(vec![0x4b, 0x10, 5, 2]),
        ]
        .concat(),
    ));
    if b.graphics {
        for (key, id, res) in [
            (
                b"KBD0",
                0x0303d041,
                &[0x4b, 0x60, 0, 1, 0x4b, 0x64, 0, 1, 0x22, 2, 0][..],
            ),
            (b"MOU0", 0x130fd041, &[0x22, 0, 0x10][..]),
        ] {
            isa.extend(device(
                key,
                &[name(b"_HID", &integer(id)), resources(res.to_vec())].concat(),
            ));
        }
    }
    body.extend(device(b"ISA0", &isa));
    package(
        &[0x10],
        &[b"\\_SB_".to_vec(), device(b"PCI0", &body)].concat(),
    )
}

pub fn firmware_data(b: &Boot, mem: &Memory) -> BTreeMap<u16, Vec<u8>> {
    firmware_data_with_nics(b, mem, 0)
}

pub(crate) fn firmware_data_with_nics(
    b: &Boot,
    mem: &Memory,
    extra_nics: usize,
) -> BTreeMap<u16, Vec<u8>> {
    const R: &str = "etc/acpi/rsdp";
    const T: &str = "etc/acpi/tables";
    let (mut root, mut tables, pointers, offsets) = tables(b, extra_nics);
    let mut loader = Vec::new();
    let mut command = |op: u32, filename: &str, second: Option<&str>, fields: &[u8]| {
        let mut record = [0; 128];
        p32(&mut record, 0, op);
        record[4..4 + filename.len()].copy_from_slice(filename.as_bytes());
        let start = if let Some(second) = second {
            record[60..60 + second.len()].copy_from_slice(second.as_bytes());
            116
        } else {
            60
        };
        record[start..start + fields.len()].copy_from_slice(fields);
        loader.extend(record);
    };
    command(1, T, None, &[64, 0, 0, 0, 1]);
    command(1, R, None, &[16, 0, 0, 0, 2]);
    for (filename, data, links) in [
        (R, &mut root, vec![(16, 0, 4), (24, 1, 8)]),
        (T, &mut tables, pointers),
    ] {
        for (offset, target, size) in links {
            relocate(data, offset, size, offsets[target]);
            command(
                2,
                filename,
                Some(T),
                &[&(offset as u32).to_le_bytes()[..], &[size]].concat(),
            );
        }
    }
    for (file, index, start, len) in [(R, 8, 0, 20), (R, 32, 0, 36)].into_iter().chain(
        offsets
            .into_iter()
            .filter(|&offset| &tables[offset as usize..offset as usize + 4] != b"FACS")
            .map(|offset| (T, offset + 9, offset, le32(&tables, offset as usize + 4))),
    ) {
        command(
            3,
            file,
            None,
            &[index.to_le_bytes(), start.to_le_bytes(), len.to_le_bytes()].concat(),
        );
    }
    let mut files = vec![
        ("etc/e820", e820(mem, true)),
        (R, root),
        (T, tables),
        ("etc/table-loader", loader),
        ("etc/boot-menu-wait", vec![0, 0]),
        ("etc/boot-fail-wait", vec![255; 4]),
    ];
    if !b.graphics {
        files.push(("etc/sercon-port", vec![0xf8, 3]));
    }
    if b.firmware == "uefi" {
        let mut order = Vec::new();
        let cd = "/pci@i0cf8/ide@1,1/drive@1/disk@0";
        if b.order == "cdrom" && !b.cdrom.is_empty() {
            order.push(cd);
        }
        if !b.disk.is_empty() {
            order.push(if b.disk_controller == "virtio-blk" {
                "/pci@i0cf8/scsi@4/disk@0,0"
            } else {
                "/pci@i0cf8/ide@1,1/drive@0/disk@0"
            });
        }
        if b.order != "cdrom" && !b.cdrom.is_empty() {
            order.push(cd);
        }
        if !order.is_empty() {
            files.push((
                "bootorder",
                format!("{}\n\0", order.join("\n")).into_bytes(),
            ));
        }
    }
    let mut result = BTreeMap::from([
        (0, b"QEMU".to_vec()),
        (1, vec![1, 0, 0, 0]),
        (4, vec![1, 0]),
        (5, vec![b.cpus, 0]),
        (15, vec![b.cpus, 0]),
        (0x8002, vec![1]),
    ]);
    let mut console_files = vec![
        (
            FW_CFG_CONSOLE_SIZE,
            "opt/remu/console-size",
            console_size_data(0, 0),
        ),
        (
            FW_CFG_CONSOLE_RESIZE,
            "opt/remu/console-resize.sh",
            include_bytes!("../scripts/remu-console-resize.sh").to_vec(),
        ),
    ];
    if let Some(startup) = &b.autostart
        && !startup.container
        && startup.enabled
    {
        console_files.push((
            0x102,
            "opt/remu/autostart-install.sh",
            include_bytes!("../scripts/remu-autostart-install.sh").to_vec(),
        ));
        console_files.push((
            0x103,
            "opt/remu/autostart.sh",
            startup.linux_script().into_bytes(),
        ));
    }
    if b.file_transfer {
        console_files.push((
            0x104,
            "opt/remu/transfer-install.sh",
            include_bytes!("../scripts/remu-transfer-install.sh").to_vec(),
        ));
    }
    let mut dir = ((files.len() + console_files.len()) as u32)
        .to_be_bytes()
        .to_vec();
    for (key, filename, data) in files
        .into_iter()
        .enumerate()
        .map(|(i, (filename, data))| (0x20 + i as u16, filename, data))
        .chain(console_files)
    {
        let mut row = [0; 64];
        row[..4].copy_from_slice(&(data.len() as u32).to_be_bytes());
        row[4..6].copy_from_slice(&key.to_be_bytes());
        row[8..8 + filename.len()].copy_from_slice(filename.as_bytes());
        dir.extend(row);
        result.insert(key, data);
    }
    result.insert(0x19, dir);
    result
}

pub(crate) fn console_size_data(rows: u16, cols: u16) -> Vec<u8> {
    // The Linux fw_cfg driver caches the length from the file directory.
    format!("{rows:>5} {cols:>5}\n").into_bytes()
}

pub fn fast_boot_failure(data: &str) -> bool {
    data.contains("Kernel panic - not syncing:")
        || data.trim() == "Launching initramfs emergency recovery shell."
        || (data.trim_start().starts_with("ALERT!")
            && data.contains("does not exist.")
            && data.contains("Dropping to a shell!"))
}

pub fn vars_path(b: &Boot) -> Option<PathBuf> {
    (!b.disk.is_empty() && !crate::rbd::is_uri(&b.disk)).then(|| {
        let path = Path::new(&b.disk);
        if path.is_dir() {
            path.join("uefi-vars.fd")
        } else {
            PathBuf::from(format!("{}.uefi-vars.fd", b.disk))
        }
    })
}

pub fn read_vars(b: &Boot) -> Result<Vec<u8>> {
    if crate::rbd::is_uri(&b.disk) {
        let (pool, _) = crate::rbd::parse(&b.disk)?;
        return Ok(crate::rbd::Pool::open(pool)?
            .read_object(&rbd_vars_key(&b.disk), VARS.len())?
            .unwrap_or_else(|| VARS.to_vec()));
    }
    if let Some(path) = vars_path(b) {
        match fs::read(path) {
            Ok(bytes) if bytes.len() == VARS.len() => return Ok(bytes),
            Ok(_) => bail!("invalid UEFI variable file size"),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
    }
    Ok(VARS.to_vec())
}

pub(crate) fn rbd_vars_key(uri: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(uri.as_bytes());
    format!(
        "remu.uefi-vars.{}",
        digest
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    )
}

pub fn write_rbd_vars(b: &Boot, vars: &[u8]) -> Result<()> {
    let (pool, _) = crate::rbd::parse(&b.disk)?;
    crate::rbd::Pool::open(pool)?.write_object(&rbd_vars_key(&b.disk), vars)
}

#[cfg(test)]
mod rbd_tests {
    use super::*;

    #[test]
    fn dxg_vram_limits_require_gpu_and_valid_reservation() {
        let mut boot = Boot {
            disk: "test.raw".into(),
            dxg_proxy: true,
            no_network: true,
            ..Boot::default()
        };
        assert!(validate(&boot).is_ok());
        assert!(serde_json::to_value(&boot).unwrap().get("dxg_vram_max_mib").is_none());
        boot.dxg_vram_fixed_mib = 1024;
        assert!(validate(&boot).is_ok());
        boot.dxg_vram_max_mib = 512;
        assert!(validate(&boot).is_err());
        boot.dxg_vram_max_mib = 2048;
        assert!(validate(&boot).is_ok());
        boot.dxg_proxy = false;
        assert!(validate(&boot).is_err());
    }

    #[test]
    fn arm64_cuda_proxy_accepts_shared_ram_without_gpu_snapshots_or_vram_limits() {
        let mut boot = Boot {
            architecture: crate::api::Architecture::Aarch64,
            kernel: "vmlinuz".into(),
            disk: "test.raw".into(),
            disk_controller: "virtio-blk".into(),
            no_network: true,
            dxg_proxy: true,
            ..Boot::default()
        };
        validate(&boot).unwrap();
        assert!(!can_snapshot(&boot));
        boot.dxg_vram_max_mib = 32;
        assert!(validate(&boot).is_err());
    }

    #[test]
    fn multi_disk_boot_requires_distinct_rbd_images_and_virtio() {
        let mut boot = Boot {
            disk: "rbd:remu-vm/root".into(),
            data_disks: vec!["rbd:remu-vm/data1".into(), "rbd:remu-vm/data2".into()],
            disk_controller: "virtio-blk".into(),
            ..Boot::default()
        };
        validate(&boot).unwrap();
        assert!(!can_snapshot(&boot));
        boot.data_disks.push(boot.disk.clone());
        assert!(validate(&boot).is_err());
        boot.data_disks.pop();
        boot.disk_controller = "ide".into();
        assert!(validate(&boot).is_err());
    }

    #[test]
    fn shared_folder_accepts_only_the_fixed_export_and_disables_snapshots() {
        let mut boot = Boot {
            disk: "test.raw".into(),
            kernel: "vmlinuz".into(),
            disk_controller: "virtio-blk".into(),
            no_network: true,
            ..Boot::default()
        };
        assert!(can_snapshot(&boot));
        boot.shared_folder = "remu-share".into();
        validate(&boot).unwrap();
        assert!(!can_snapshot(&boot));
        boot.shared_folder = "remu-share/app_01".into();
        validate(&boot).unwrap();
        boot.shared_folder = "/tmp/arbitrary-export".into();
        assert!(validate(&boot).is_err());
    }

    #[test]
    fn shared_mount_requires_a_share_and_an_absolute_guest_directory() {
        let mut boot = Boot {
            disk: "test.raw".into(),
            shared_folder: "remu-share/team".into(),
            shared_mount_path: "/data/team share".into(),
            ..Boot::default()
        };
        assert!(validate(&boot).is_ok());
        for path in [
            "relative",
            "/",
            "/mnt/../data",
            "/mnt//data",
            "/dev/data",
            "/.remu-container",
            "/mnt/new\nline",
        ] {
            boot.shared_mount_path = path.into();
            assert!(validate(&boot).is_err(), "accepted {path:?}");
        }
        boot.shared_mount_path = "/data/team".into();
        boot.shared_folder.clear();
        assert!(validate(&boot).is_err());
    }

    #[test]
    fn share_group_users_are_names_and_require_an_automatic_mount() {
        let mut boot = Boot {
            disk: "test.raw".into(),
            shared_folder: "remu-share/team".into(),
            shared_mount_path: "/mnt/team".into(),
            shared_group_users: vec!["nginx".into(), "service-account$".into()],
            ..Boot::default()
        };
        validate(&boot).unwrap();
        for name in ["", "42", "nginx:root", "guest\nroot", "-g"] {
            boot.shared_group_users = vec![name.into()];
            assert!(validate(&boot).is_err(), "accepted {name:?}");
        }
        boot.shared_group_users = vec!["nginx".into()];
        boot.shared_mount_path.clear();
        assert!(validate(&boot).is_err());
    }
}
