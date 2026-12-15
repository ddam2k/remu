use crate::{api::Boot, disk::MAX_DISK};
use anyhow::{Context, Result, bail, ensure};
use ext4_view::{Ext4, Ext4Error, Ext4Read};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    os::{fd::AsRawFd, unix::fs::FileExt},
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
};

const MAX_GRUB: u64 = 1 << 20;
const MAX_KERNEL: u64 = 128 << 20;
const MAX_INITRD: u64 = 512 << 20;

struct Partition {
    disk: Arc<File>,
    offset: u64,
    len: u64,
}

impl Ext4Read for Partition {
    fn read(
        &mut self,
        start: u64,
        bytes: &mut [u8],
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        if start > self.len || bytes.len() as u64 > self.len - start {
            return Err(
                io::Error::new(io::ErrorKind::UnexpectedEof, "read outside partition").into(),
            );
        }
        Ok(self.disk.read_exact_at(bytes, self.offset + start)?)
    }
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
}

#[derive(Deserialize)]
struct PartitionList {
    partitiontable: PartitionTable,
}

fn partitions(disk: &Arc<File>, len: u64) -> Result<Vec<Partition>> {
    let mut partitions = vec![Partition {
        disk: disk.clone(),
        offset: 0,
        len,
    }];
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
                partitions.push(Partition {
                    disk: disk.clone(),
                    offset,
                    len: size,
                });
            }
        }
    }
    Ok(partitions)
}

struct GrubEntry {
    kernel: String,
    initrds: Vec<String>,
    args: String,
}

fn grub_entry(config: &str, env: &str) -> Result<GrubEntry> {
    ensure!(
        !env.lines().any(|line| line
            .strip_prefix("next_entry=")
            .is_some_and(|value| !value.is_empty())),
        "GRUB has a one-time boot entry; use firmware boot"
    );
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
    let mut entry = GrubEntry {
        kernel: String::new(),
        initrds: Vec::new(),
        args: String::new(),
    };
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
                ensure!(
                    !args.contains(['$', '\\', '\0'])
                        && args.split_whitespace().any(|arg| arg.starts_with("root=")),
                    "GRUB kernel arguments are dynamic or do not specify a root device"
                );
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
    ensure!(
        !entry.kernel.is_empty() && !entry.initrds.is_empty(),
        "GRUB default has no kernel and initrd pair"
    );
    for path in std::iter::once(&entry.kernel).chain(&entry.initrds) {
        ensure!(
            path.starts_with('/') && !path.contains(['$', '\\', '\'', '"', '\0']),
            "GRUB boot file path is dynamic or unsupported"
        );
    }
    Ok(entry)
}

fn read_grub(fs: &Ext4, path: &str) -> Result<Option<String>> {
    match fs.metadata(path) {
        Ok(info) => {
            ensure!(
                info.file_type().is_regular_file() && info.len() <= MAX_GRUB,
                "invalid GRUB file {path}"
            );
            Ok(Some(fs.read_to_string(path)?))
        }
        Err(Ext4Error::NotFound) => Ok(None),
        Err(error) => Err(error.into()),
    }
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
    fs: &Ext4,
    source: &str,
    output: &mut File,
    remaining: u64,
    hash: &mut Sha256,
) -> Result<u64> {
    let info = fs.metadata(source)?;
    ensure!(
        info.file_type().is_regular_file() && info.len() > 0 && info.len() <= remaining,
        "invalid size for {source}"
    );
    let mut input = fs.open(source)?;
    hash.update(info.len().to_le_bytes());
    let mut buffer = [0; 64 * 1024];
    let mut copied = 0;
    loop {
        let size = std::io::Read::read(&mut input, &mut buffer)?;
        if size == 0 {
            break;
        }
        copied += size as u64;
        ensure!(
            copied <= info.len(),
            "boot file {source} grew while reading"
        );
        output.write_all(&buffer[..size])?;
        hash.update(&buffer[..size]);
    }
    ensure!(copied == info.len(), "boot file {source} is incomplete");
    Ok(copied)
}

fn publish(disk: &Path, fs: &Ext4, entry: GrubEntry) -> Result<()> {
    let parent = disk.parent().context("RAW disk has no parent directory")?;
    let stage = tempfile::Builder::new()
        .prefix(".direct-boot-")
        .tempdir_in(parent)?;
    let mut hash = Sha256::new();
    let mut kernel = File::create(stage.path().join("vmlinuz"))?;
    copy_file(fs, &entry.kernel, &mut kernel, MAX_KERNEL, &mut hash)?;
    kernel.sync_all()?;
    let mut header = [0; 0x268];
    File::open(stage.path().join("vmlinuz"))?.read_exact(&mut header)?;
    super::linux_cmdline(&header, &entry.args)?;
    let mut initrd = File::create(stage.path().join("initrd"))?;
    let mut remaining = MAX_INITRD;
    for source in &entry.initrds {
        remaining -= copy_file(fs, source, &mut initrd, remaining, &mut hash)?;
    }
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
            "args": entry.args,
        }),
    )?;
    manifest.as_file().sync_all()?;
    manifest.persist(profile_path(disk))?;
    Ok(())
}

pub(crate) fn extract(path: &Path) -> Result<()> {
    let disk = Arc::new(File::open(path).context("open the stopped VM RAW disk")?);
    let metadata = disk.metadata()?;
    ensure!(
        metadata.is_file()
            && (512..=MAX_DISK).contains(&metadata.len())
            && metadata.len() % 512 == 0,
        "invalid RAW boot disk"
    );
    if unsafe { libc::flock(disk.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(io::Error::last_os_error()).context("VM disk is in use");
    }
    let mut found = None;
    for part in partitions(&disk, metadata.len())? {
        let Ok(fs) = Ext4::load(Box::new(part)) else {
            continue;
        };
        for path in ["/boot/grub/grub.cfg", "/grub/grub.cfg"] {
            if let Some(config) = read_grub(&fs, path)? {
                ensure!(
                    found.is_none(),
                    "more than one GRUB configuration was found"
                );
                let env_path = path.replace("grub.cfg", "grubenv");
                let env = read_grub(&fs, &env_path)?.unwrap_or_default();
                found = Some((fs.clone(), grub_entry(&config, &env)?));
            }
        }
    }
    let Some((fs, entry)) = found else {
        bail!("no GRUB configuration found in a readable ext4 filesystem")
    };
    publish(path, &fs, entry)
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
