mod bls;
mod filesystem;
mod partition_table;
pub(crate) mod uki;

use crate::{
    api::{Autostart, Boot, ContainerEnv},
    disk::{self, Disk, MAX_DISK},
};
use anyhow::{Context, Result, bail, ensure};
use ext4_view::Ext4Read;
use filesystem::BootFs;
use partition_table::Region;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    os::{fd::AsRawFd, unix::fs::{FileExt, OpenOptionsExt}},
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
};

const MAX_GRUB: u64 = 1 << 20;
const MAX_KERNEL: u64 = 128 << 20;
const MAX_INITRD: u64 = 512 << 20;

enum DiskImage {
    Raw(File),
    Overlay(Box<Disk>),
}

impl DiskImage {
    fn read_at(&self, start: u64, bytes: &mut [u8]) -> io::Result<()> {
        match self {
            Self::Raw(file) => file.read_exact_at(bytes, start),
            Self::Overlay(disk) => disk.read(start, bytes),
        }
    }
}

#[derive(Clone)]
struct Partition {
    disk: Arc<DiskImage>,
    offset: u64,
    len: u64,
}

impl Partition {
    fn read_at(&self, start: u64, bytes: &mut [u8]) -> io::Result<()> {
        if start > self.len || bytes.len() as u64 > self.len - start {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "read outside partition",
            ));
        }
        self.disk.read_at(self.offset + start, bytes)
    }
}

impl lamxfs::BlockRead for Partition {
    type Error = io::Error;

    fn read_at(&mut self, start: u64, bytes: &mut [u8]) -> io::Result<()> {
        Partition::read_at(self, start, bytes)
    }
}

impl Ext4Read for Partition {
    fn read(
        &mut self,
        start: u64,
        bytes: &mut [u8],
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        Ok(self.read_at(start, bytes)?)
    }
}

/// A storage node can hold EFI disks for a different CPU than its own.
pub(crate) fn efi_architectures(file: File, len: u64) -> Vec<crate::api::Architecture> {
    let disk = Arc::new(DiskImage::Raw(file));
    let Ok(regions) = partition_table::read(&disk, len) else {
        return Vec::new();
    };
    for region in regions.into_iter().filter(|region| region.esp) {
        let partition = Partition {
            disk: disk.clone(),
            offset: region.offset,
            len: region.len,
        };
        if let Ok(architectures) = uki::boot_architectures(partition)
            && !architectures.is_empty()
        {
            return architectures;
        }
    }
    Vec::new()
}

#[derive(Deserialize)]
struct PartitionTable {
    sectorsize: u64,
    partitions: Vec<DiskPartition>,
}

#[derive(Deserialize)]
struct DiskPartition {
    start: u64,
    size: u64,
    #[serde(rename = "type", default)]
    kind: String,
}

#[derive(Deserialize)]
struct PartitionList {
    partitiontable: PartitionTable,
}

fn raw_partitions(disk: &File, len: u64) -> Result<Vec<Region>> {
    let mut partitions = Vec::new();
    let disk_path = format!("/proc/{}/fd/{}", std::process::id(), disk.as_raw_fd());
    let output = Command::new("sfdisk")
        .args(["--json", "--", &disk_path])
        .output()
        .context("run sfdisk to read the RAW partition table")?;
    if output.status.success() {
        let table: PartitionList = serde_json::from_slice(&output.stdout)?;
        let table = table.partitiontable;
        ensure!(table.partitions.len() <= 128, "too many disk partitions");
        for part in table.partitions {
            let Some(offset) = part.start.checked_mul(table.sectorsize) else {
                continue;
            };
            let Some(size) = part.size.checked_mul(table.sectorsize) else {
                continue;
            };
            if size != 0 && offset != 0 && offset <= len && size <= len - offset {
                partitions.push(Region {
                    offset,
                    len: size,
                    esp: part
                        .kind
                        .eq_ignore_ascii_case("c12a7328-f81f-11d2-ba4b-00a0c93ec93b")
                        || part.kind.eq_ignore_ascii_case("ef"),
                });
            }
        }
    }
    Ok(partitions)
}

#[derive(Default)]
struct GrubEntry {
    kernel: String,
    initrds: Vec<String>,
    args: String,
}

fn grubenv<'a>(env: &'a str, key: &str) -> Option<&'a str> {
    env.lines()
        .filter_map(|line| line.split_once('='))
        .find_map(|(name, value)| (name == key && !value.is_empty()).then_some(value))
}

fn persistent_entry(env: &str) -> Result<()> {
    ensure!(
        grubenv(env, "next_entry").is_none(),
        "GRUB has a one-time boot entry; use firmware boot"
    );
    Ok(())
}

fn grub_entry(config: &str, env: &str) -> Result<GrubEntry> {
    persistent_entry(env)?;
    let mut index = 0;
    for line in config.lines().map(str::trim) {
        if let Some(value) = line.strip_prefix("set default=") {
            let value = value.trim().trim_matches(['"', '\'']);
            if value != "${next_entry}" {
                let selection = if value == "${saved_entry}" {
                    env.lines()
                        .find_map(|line| line.strip_prefix("saved_entry="))
                        .unwrap_or("")
                } else {
                    value
                };
                index = selection
                    .parse::<usize>()
                    .context("GRUB default is not a numeric menu entry")?;
            }
        }
    }
    let lines = config
        .lines()
        .skip_while(|line| !line.starts_with("menuentry ") && !line.starts_with("submenu "));
    let mut ordinal = 0;
    let mut selected = false;
    let mut entry = GrubEntry::default();
    for line in lines {
        if line.starts_with("menuentry ") || line.starts_with("submenu ") {
            if ordinal == index {
                ensure!(
                    line.starts_with("menuentry "),
                    "GRUB default selects a submenu"
                );
                selected = true;
            }
            ordinal += 1;
            continue;
        }
        if !selected {
            continue;
        }
        if line == "}" {
            break;
        }
        let line = line.trim();
        let Some((command, values)) = line.split_once(char::is_whitespace) else {
            continue;
        };
        match command {
            "linux" | "linuxefi" => {
                ensure!(
                    entry.kernel.is_empty(),
                    "GRUB default has multiple kernel commands"
                );
                let (kernel, args) = values
                    .trim()
                    .split_once(char::is_whitespace)
                    .context("GRUB kernel has no boot arguments")?;
                entry.kernel = kernel.to_owned();
                let args = args.trim();
                // Ubuntu appends this optional graphics handoff argument via a GRUB variable.
                let args = args
                    .strip_suffix(" $vt_handoff")
                    .or_else(|| args.strip_suffix(" ${vt_handoff}"))
                    .unwrap_or(args);
                entry.args = args.to_owned();
            }
            "initrd" | "initrdefi" => {
                ensure!(
                    entry.initrds.is_empty(),
                    "GRUB default has multiple initrd commands"
                );
                entry
                    .initrds
                    .extend(values.split_whitespace().map(str::to_owned));
            }
            _ => {}
        }
    }
    validate_entry(&entry)?;
    Ok(entry)
}

fn validate_entry(entry: &GrubEntry) -> Result<()> {
    ensure!(
        !entry.kernel.is_empty() && !entry.initrds.is_empty(),
        "GRUB default has no kernel and initrd pair"
    );
    ensure!(
        !entry.args.contains(['$', '\\', '\0'])
            && entry
                .args
                .split_whitespace()
                .any(|arg| arg.starts_with("root=")),
        "GRUB kernel arguments are dynamic or do not specify a root device"
    );
    for path in std::iter::once(&entry.kernel).chain(&entry.initrds) {
        validate_boot_path(path)?;
    }
    Ok(())
}

fn validate_boot_path(path: &str) -> Result<()> {
    ensure!(
        path.starts_with('/')
            && !path.contains(['$', '\\', '\'', '"', '\0'])
            && !path.contains(char::is_whitespace)
            && !path
                .split('/')
                .any(|component| matches!(component, "." | "..")),
        "GRUB boot file path is dynamic or unsupported"
    );
    Ok(())
}

pub(super) fn profile_path(disk: &Path) -> PathBuf {
    let mut name = disk.as_os_str().to_owned();
    name.push(".boot.json");
    name.into()
}

pub(crate) fn ready(disk: &str) -> Result<()> {
    let boot = super::profile(&Boot {
        disk: disk.into(),
        ..Boot::default()
    })?;
    for path in [&boot.kernel, &boot.initrd] {
        let info = fs::metadata(path)?;
        ensure!(
            info.is_file() && info.len() != 0,
            "direct-boot file is unavailable"
        );
    }
    Ok(())
}

fn copy_file(
    fs: &mut BootFs,
    source: &str,
    output: &mut File,
    remaining: u64,
    hash: &mut Sha256,
) -> Result<u64> {
    let (len, mut input) = fs
        .open_file(source)?
        .with_context(|| format!("missing boot file {source}"))?;
    ensure!(len > 0 && len <= remaining, "invalid size for {source}");
    hash.update(len.to_le_bytes());
    let mut buffer = [0; 64 * 1024];
    let mut copied = 0;
    loop {
        let size = std::io::Read::read(&mut input, &mut buffer)?;
        if size == 0 {
            break;
        }
        copied += size as u64;
        ensure!(copied <= len, "boot file {source} grew while reading");
        output.write_all(&buffer[..size])?;
        hash.update(&buffer[..size]);
    }
    ensure!(copied == len, "boot file {source} is incomplete");
    Ok(copied)
}

fn publish(
    disk: &Path,
    args: &str,
    write_assets: impl FnOnce(&mut File, &mut File, &mut Sha256) -> Result<()>,
) -> Result<()> {
    let parent = disk.parent().context("RAW disk has no parent directory")?;
    let stage = tempfile::Builder::new()
        .prefix(".direct-boot-")
        .tempdir_in(parent)?;
    let mut hash = Sha256::new();
    let mut kernel = File::create(stage.path().join("vmlinuz"))?;
    let mut initrd = File::create(stage.path().join("initrd"))?;
    write_assets(&mut kernel, &mut initrd, &mut hash)?;
    kernel.sync_all()?;
    let mut header = [0; 0x268];
    File::open(stage.path().join("vmlinuz"))?.read_exact(&mut header)?;
    super::linux_cmdline(&header, args)?;
    initrd.sync_all()?;
    let disk_name = disk
        .file_name()
        .and_then(|value| value.to_str())
        .context("invalid disk filename")?;
    let digest: String = hash
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let name = format!("{disk_name}.direct-boot-{digest}");
    let assets = parent.join(&name);
    match fs::rename(stage.path(), &assets) {
        Ok(()) => {
            let _ = stage.keep();
        }
        Err(error) if assets.is_dir() => {
            for file in ["vmlinuz", "initrd"] {
                ensure!(
                    fs::metadata(assets.join(file))?.len()
                        == fs::metadata(stage.path().join(file))?.len(),
                    "existing direct-boot assets are inconsistent: {error}"
                );
            }
        }
        Err(error) => return Err(error).context("publish direct-boot assets"),
    }
    let mut manifest = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer(
        manifest.as_file_mut(),
        &serde_json::json!({
            "kernel": format!("{name}/vmlinuz"),
            "initrd": format!("{name}/initrd"),
            "args": args,
        }),
    )?;
    manifest.as_file().sync_all()?;
    manifest.persist(profile_path(disk))?;
    Ok(())
}

fn open_stopped_disk(path: &Path, volumes: &Path) -> Result<(DiskImage, u64)> {
    Ok(if disk::overlay::is_overlay(volumes, path) {
        let disk = disk::overlay::open_read_only(volumes, path)?;
        let len = disk.len;
        (DiskImage::Overlay(Box::new(disk)), len)
    } else {
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
            .context("open the stopped VM RAW disk")?;
        let metadata = file.metadata()?;
        let len = metadata.len();
        ensure!(
            metadata.is_file() && (512..=MAX_DISK).contains(&len) && len % 512 == 0,
            "invalid RAW boot disk"
        );
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(io::Error::last_os_error()).context("VM disk is in use");
        }
        (DiskImage::Raw(file), len)
    })
}

pub(crate) fn extract(path: &Path, volumes: &Path) -> Result<()> {
    let (disk, len) = open_stopped_disk(path, volumes)?;
    let ranges = match &disk {
        DiskImage::Raw(file) => raw_partitions(file, len)?,
        DiskImage::Overlay(_) => partition_table::read(&disk, len)?,
    };
    let disk = Arc::new(disk);
    let mut found = None;
    let mut unreadable = None;
    let whole = Region {
        offset: 0,
        len,
        esp: false,
    };
    for Region { offset, len, .. } in std::iter::once(whole).chain(ranges.iter().copied()) {
        let mut fs = match BootFs::load(Partition {
            disk: disk.clone(),
            offset,
            len,
        }) {
            Ok(Some(fs)) => fs,
            Ok(None) => continue,
            Err(error) => {
                unreadable
                    .get_or_insert(error.context(format!("read boot filesystem at byte {offset}")));
                continue;
            }
        };
        if let Some(entry) = find_entry(&mut fs)? {
            ensure!(
                found.is_none(),
                "more than one GRUB configuration was found"
            );
            found = Some((fs, entry));
        }
    }
    if let Some((mut fs, entry)) = found {
        return publish(path, &entry.args, |kernel, initrd, hash| {
            copy_file(&mut fs, &entry.kernel, kernel, MAX_KERNEL, hash)?;
            let mut remaining = MAX_INITRD;
            for source in &entry.initrds {
                remaining -= copy_file(&mut fs, source, initrd, remaining, hash)?;
            }
            Ok(())
        });
    }

    let mut found = None;
    for region in ranges.into_iter().filter(|region| region.esp) {
        match uki::load(Partition {
            disk: disk.clone(),
            offset: region.offset,
            len: region.len,
        }) {
            Ok(Some(image)) => {
                ensure!(found.is_none(), "more than one fallback UKI was found");
                found = Some(image);
            }
            Ok(None) => {}
            Err(error) => {
                unreadable.get_or_insert(error.context("read /EFI/BOOT/BOOTX64.EFI"));
            }
        }
    }
    if let Some(mut image) = found {
        image.runtime_initrd("", &[], None, None)?;
        return publish(path, &image.args, |kernel, initrd, hash| {
            image.write(kernel, initrd, hash)
        });
    }
    if let Some(error) = unreadable {
        return Err(error);
    }
    bail!("no GRUB boot entry or fallback UKI was found")
}

pub(crate) struct RuntimeUki {
    _files: Option<tempfile::TempDir>,
    pub config: Boot,
    pub agent_injected: bool,
}

fn container_root(disk: &DiskImage, regions: &[Region]) -> bool {
    let [esp, root] = regions else {
        return false;
    };
    // The Docker importer formats partition 2 with this ext4 volume name.
    let mut superblock = [0; 0x88];
    esp.esp
        && !root.esp
        && root.len >= 1024 + superblock.len() as u64
        && disk.read_at(root.offset + 1024, &mut superblock).is_ok()
        && superblock[0x38..0x3a] == [0x53, 0xef]
        && superblock[0x78..0x88].split(|&byte| byte == 0).next()
            == Some(disk::container::ROOT_LABEL.as_bytes())
}

// Older Docker RAW imports can use a journal without the checksums required by
// ext4-view. The importer flushes the original config before publishing the
// disk, so its defaults can be read from the on-disk metadata in that case.
struct ContainerPartition {
    partition: Partition,
    superblock: [u8; 1024],
}

impl ContainerPartition {
    fn load(partition: Partition) -> Result<Self> {
        const CRC: crc::Crc<u32> = crc::Crc::<u32>::new(&crc::CRC_32_ISCSI);
        let mut superblock = [0; 1024];
        partition.read_at(1024, &mut superblock)?;
        let uses_checksum = u32::from_le_bytes(superblock[0x64..0x68].try_into()?) & 0x400 != 0;
        if uses_checksum {
            let original = u32::from_le_bytes(superblock[0x3fc..].try_into()?);
            ensure!(
                original == !CRC.checksum(&superblock[..0x3fc]),
                "invalid container superblock checksum"
            );
        }
        // Clear EXT4_FEATURE_INCOMPAT_RECOVER in the reader's copy only.
        superblock[0x60] &= !0x04;
        if uses_checksum {
            let checksum = !CRC.checksum(&superblock[..0x3fc]);
            superblock[0x3fc..].copy_from_slice(&checksum.to_le_bytes());
        }
        Ok(Self {
            partition,
            superblock,
        })
    }
}

impl Ext4Read for ContainerPartition {
    fn read(
        &mut self,
        offset: u64,
        bytes: &mut [u8],
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.partition.read_at(offset, bytes)?;
        let start = offset.max(1024);
        let end = (offset + bytes.len() as u64).min(2048);
        if start < end {
            bytes[(start - offset) as usize..(end - offset) as usize]
                .copy_from_slice(&self.superblock[(start - 1024) as usize..(end - 1024) as usize]);
        }
        Ok(())
    }
}

fn read_container_config(
    disk: Arc<DiskImage>,
    root: Region,
    read_startup: bool,
) -> Result<Option<(ContainerEnv, Autostart)>> {
    let partition = Partition {
        disk,
        offset: root.offset,
        len: root.len,
    };
    let fs = match ext4_view::Ext4::load(Box::new(partition.clone())) {
        Err(ext4_view::Ext4Error::Incompatible(_)) => {
            ext4_view::Ext4::load(Box::new(ContainerPartition::load(partition)?))?
        }
        result => result?,
    };
    let mut fs = BootFs::Ext4(fs);
    let Some((len, file)) = fs.open_file(disk::container::CONFIG_PATH)? else {
        return Ok(None);
    };
    let max = disk::container::MAX_CONFIG as u64;
    ensure!(len <= max, "Docker process configuration exceeds 64 KiB");
    let mut data = Vec::new();
    file.take(max + 1).read_to_end(&mut data)?;
    ensure!(
        data.len() as u64 == len,
        "invalid Docker process configuration size"
    );
    let (env, mut startup) = disk::container::read_config(&data)?;
    if read_startup && let Some((len, file)) = fs.open_file(disk::container::AUTOSTART_PATH)? {
        let max = 6 * max + 4096;
        ensure!(len <= max, "Docker autostart metadata exceeds size limit");
        let mut metadata = Vec::new();
        file.take(max + 1).read_to_end(&mut metadata)?;
        if let Ok(saved) = serde_json::from_slice::<Autostart>(&metadata)
            && saved.enabled
            && saved.container
            && saved.validate().is_ok()
            && saved
                .entrypoint
                .iter()
                .chain(&saved.command)
                .eq(startup.command.iter())
        {
            startup = saved;
        }
    }
    Ok(Some((env, startup)))
}

pub(crate) fn container_environment(path: &Path, volumes: &Path) -> Result<Option<ContainerEnv>> {
    Ok(container_config(path, volumes, false)?.map(|(env, _)| env))
}

pub(crate) fn container_autostart(path: &Path, volumes: &Path) -> Result<Option<Autostart>> {
    Ok(container_config(path, volumes, true)?.map(|(_, startup)| startup))
}

fn container_config(
    path: &Path,
    volumes: &Path,
    read_startup: bool,
) -> Result<Option<(ContainerEnv, Autostart)>> {
    let (disk, len) = open_stopped_disk(path, volumes)?;
    let regions = partition_table::read(&disk, len).unwrap_or_default();
    if !container_root(&disk, &regions) {
        return Ok(None);
    }
    read_container_config(Arc::new(disk), regions[1], read_startup)
}

/// Check the exact guest kernel modules before asking a running VM to stop.
/// The OCI overlay inherits its EFI partition from the immutable base.
pub(crate) fn check_agent_disk(config: &Boot, volumes: &Path) -> Result<()> {
    if crate::rbd::is_uri(&config.disk) {
        return Ok(());
    }
    let path = Path::new(&config.disk);
    let base;
    let path = if disk::overlay::is_overlay(volumes, path) {
        let info = disk::overlay::info(path)?;
        if !disk::container::is_base(&info.base) {
            return Ok(());
        }
        base = volumes.join(format!("{}.raw", info.base));
        base.as_path()
    } else {
        path
    };
    let file = fs::OpenOptions::new().read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW).open(path)?;
    let len = file.metadata()?.len();
    let disk = Arc::new(DiskImage::Raw(file));
    let regions = partition_table::read(&disk, len)?;
    if !container_root(&disk, &regions)
        && !config.autostart.as_ref().is_some_and(|startup| startup.container)
        && path == Path::new(&config.disk)
    {
        return Ok(());
    }
    ensure!(config.kernel.is_empty() && config.disk_controller == "virtio-blk",
        "container Guest Agent installation requires the original UKI and virtio-blk");
    let esp = regions.iter().find(|part| part.esp).context("missing container EFI partition")?;
    let image = uki::load(Partition { disk, offset: esp.offset, len: esp.len })?
        .context("missing container UKI")?;
    ensure!(image.is_container(), "unsupported container initramfs");
    image.agent_modules()?;
    Ok(())
}

/// Extend the REmu initramfs for this boot while preserving the original disk.
pub(crate) fn runtime_uki(disk: Disk, config: &Boot) -> Result<(Disk, Option<RuntimeUki>)> {
    let len = disk.len;
    let disk = Arc::new(DiskImage::Overlay(Box::new(disk)));
    let mut prepared = None;
    let regions = partition_table::read(&disk, len).unwrap_or_default();
    let docker_root = container_root(&disk, &regions);
    let container_dxg = docker_root && config.dxg_proxy;
    let container_autostart = if let Some(startup) = &config.autostart {
        ensure!(
            startup.container == docker_root,
            "autostart type does not match the boot disk"
        );
        startup.container.then_some(startup)
    } else {
        None
    };
    let container_env = if let Some(env) = &config.container_env {
        ensure!(
            docker_root,
            "container environment requires a Docker RAW image"
        );
        Some(env.encode()?)
    } else {
        None
    };
    let needs_runtime = !config.shared_mount_path.is_empty() || docker_root || config.file_transfer
        || config.guest_agent_install;
    for region in regions
        .into_iter()
        .filter(|region| needs_runtime && region.esp)
    {
        let Ok(Some(mut image)) = uki::load(Partition {
            disk: disk.clone(),
            offset: region.offset,
            len: region.len,
        }) else {
            continue;
        };
        let serial_log = config.serial_log || image.is_container();
        let agent_injected = config.guest_agent_install && image.is_container();
        let patch = image.runtime_initrd_with_transfer(
            &config.shared_mount_path,
            &config.shared_group_users,
            container_env.as_deref(),
            container_autostart,
            config.file_transfer,
            container_dxg,
            agent_injected,
        )?;
        // Older container disks need the extracted kernel to apply a new command line.
        let direct = patch || (image.needs_quiet && config.kernel.is_empty());
        let quiet_profile = image.is_container() && !config.kernel.is_empty();
        if direct || quiet_profile || serial_log != config.serial_log {
            ensure!(prepared.is_none(), "more than one REmu UKI found");
            let mut config = config.clone();
            config.serial_log = serial_log;
            if !direct {
                if quiet_profile {
                    disk::container::default_quiet(&mut config.append);
                }
                prepared = Some(RuntimeUki {
                    _files: None,
                    config,
                    agent_injected,
                });
                continue;
            }
            ensure!(
                config.order == "disk" && config.disk_controller == "virtio-blk",
                "REmu UKI runtime requires virtio-blk and disk boot order"
            );
            let files = tempfile::Builder::new()
                .prefix("remu-runtime-uki-")
                .tempdir()?;
            let kernel = files.path().join("kernel");
            let initrd = files.path().join("initrd");
            image.write(
                &mut File::create(&kernel)?,
                &mut File::create(&initrd)?,
                &mut Sha256::new(),
            )?;
            config.kernel = kernel.to_string_lossy().into_owned();
            config.initrd = initrd.to_string_lossy().into_owned();
            config.append = image.args;
            config.fast_boot = false;
            prepared = Some(RuntimeUki {
                _files: Some(files),
                config,
                agent_injected,
            });
        }
    }
    ensure!(
        (container_env.is_none() && container_autostart.is_none() && !container_dxg
            && !(docker_root && config.guest_agent_install)) || prepared.is_some(),
        "Docker image has no supported REmu container UKI"
    );
    let DiskImage::Overlay(disk) =
        Arc::into_inner(disk).context("boot disk is still referenced")?
    else {
        unreachable!()
    };
    Ok((*disk, prepared))
}

fn find_entry(fs: &mut BootFs) -> Result<Option<GrubEntry>> {
    let mut found = None;
    for boot in ["/boot", ""] {
        for grub in ["grub", "grub2"] {
            let dir = format!("{boot}/{grub}");
            if let Some(config) = fs.read_config(&format!("{dir}/grub.cfg"))? {
                ensure!(
                    found.is_none(),
                    "more than one GRUB configuration was found"
                );
                let env = fs
                    .read_config(&format!("{dir}/grubenv"))?
                    .unwrap_or_default();
                let entry = if config.lines().any(|line| line.trim() == "blscfg") {
                    persistent_entry(&env)?;
                    let entry = bls::read(fs, boot, &config, &env)?;
                    validate_entry(&entry)?;
                    entry
                } else {
                    grub_entry(&config, &env)?
                };
                found = Some(entry);
            }
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GRUB: &str = "\
if [ \"$next_entry\" ]; then
  set default=\"${next_entry}\"
else
  set default=\"0\"
fi
menuentry 'Ubuntu' {
    linux /vmlinuz-current root=/dev/mapper/vg-root ro quiet $vt_handoff
    initrd /intel-ucode.img /initrd.img-current
}
submenu 'Advanced options' {
    menuentry 'Older kernel' {
        linux /vmlinuz-old root=UUID=old ro
        initrd /initrd.img-old
    }
}
";

    #[test]
    fn grub_keeps_the_root_device_and_initrd_order() {
        let entry = grub_entry(GRUB, "").unwrap();
        assert_eq!(entry.kernel, "/vmlinuz-current");
        assert_eq!(entry.initrds, ["/intel-ucode.img", "/initrd.img-current"]);
        assert_eq!(entry.args, "root=/dev/mapper/vg-root ro quiet");
    }

    #[test]
    fn ambiguous_entries_keep_firmware_boot() {
        assert!(grub_entry(GRUB, "next_entry=other").is_err());
        assert!(grub_entry(&GRUB.replace("default=\"0\"", "default=\"1\""), "").is_err());
        assert!(grub_entry(&GRUB.replace("root=/dev/mapper/vg-root", "root=$disk"), "").is_err());
        assert!(
            grub_entry(
                &GRUB.replace("initrd /intel-ucode.img /initrd.img-current", ""),
                ""
            )
            .is_err()
        );
    }
}
