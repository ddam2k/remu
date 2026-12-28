use super::{MAX_INITRD, MAX_KERNEL, Partition};
use crate::{api::Autostart, disk::container};
use anyhow::{Context, Result, bail, ensure};
use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use object::{Architecture, LittleEndian, Object, ObjectSection, pe, read::pe::PeFile64};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    ops::Range,
    path::PathBuf,
};

const MAX_UKI: u64 = MAX_KERNEL + MAX_INITRD + (8 << 20);
const MAX_OCI_RAMFS: u64 = 32 << 20;
const FALLBACK: &str = "EFI/BOOT/BOOTX64.EFI";
const OCI_RELEASE: &str = "PRETTY_NAME=\"REmu Ubuntu OCI\"";
const LEGACY_EFI_CHECK: &str = "[ -d /sys/firmware/efi ]\n";
const DIRECT_INIT: &str = "remu-direct-init";
const VSOCK_MODULES: [&str; 3] = [
    "vsock", "vmw_vsock_virtio_transport_common", "vmw_vsock_virtio_transport",
];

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
    oci_init: Option<OciInit>,
    pub args: String,
    pub(super) needs_quiet: bool,
}

struct OciInit {
    release: Option<String>,
    script: String,
    has_virtiofs: bool,
    container: bool,
    needs_console: bool,
    needs_start: bool,
}

impl Image {
    pub(super) fn is_container(&self) -> bool {
        self.oci_init.as_ref().is_some_and(|init| init.container)
    }

    pub(super) fn agent_modules(&self) -> Result<Vec<(&'static str, Vec<u8>)>> {
        let release = self.oci_init.as_ref().and_then(|init| init.release.as_deref())
            .context("REmu UKI has no kernel release")?;
        VSOCK_MODULES.into_iter().map(|name| {
            let module = guest_module(release, &format!("net/vmw_vsock/{name}"))?;
            Ok((name, module))
        }).collect()
    }

    pub(super) fn runtime_initrd(
        &mut self,
        mount_path: &str,
        group_users: &[String],
        container_env: Option<&[u8]>,
        container_autostart: Option<&Autostart>,
    ) -> Result<bool> {
        self.runtime_initrd_with_transfer(
            mount_path,
            group_users,
            container_env,
            container_autostart,
            false,
            false,
            false,
        )
    }

    pub(super) fn runtime_initrd_with_transfer(
        &mut self,
        mount_path: &str,
        group_users: &[String],
        container_env: Option<&[u8]>,
        container_autostart: Option<&Autostart>,
        transfer: bool,
        dxg: bool,
        install_agent: bool,
    ) -> Result<bool> {
        let Some(init) = &self.oci_init else {
            ensure!(
                container_env.is_none() && container_autostart.is_none() && !dxg,
                "Docker image has no REmu container initramfs"
            );
            return Ok(false);
        };
        ensure!(
            (container_env.is_none() && container_autostart.is_none() && !dxg) || init.container,
            "Docker image has no REmu workload runner"
        );
        let mount_share = !mount_path.is_empty();
        if !mount_share
            && !transfer
            && !dxg
            && !install_agent
            && !init.needs_console
            && !init.needs_start
            && container_env.is_none()
            && container_autostart.is_none()
        {
            return Ok(false);
        }
        const START: &str = "trap - EXIT\nexec \"$bb\" init";
        ensure!(
            init.script.matches(START).count() == 1,
            "unsupported REmu OCI init sequence"
        );
        let mut hooks = String::new();
        if mount_share {
            hooks.push_str("/bin/remu-mount-share\n");
        }
        if transfer {
            hooks.push_str("/bin/remu-transfer-agent &\n");
        }
        if dxg {
            hooks.push_str("/bin/remu-mount-dxg\n");
        }
        if install_agent {
            hooks.push_str("/bin/remu-guest-agent-start\n");
        }
        if init.needs_console {
            hooks.push_str(container::PREPARE_CONSOLE);
        }
        hooks.push_str(START);
        let script = init.script.replace(START, &hooks);
        let mut extra = Vec::new();
        cpio_entry(&mut extra, DIRECT_INIT, 0o100755, script.as_bytes());
        if init.needs_console || dxg {
            cpio_entry(&mut extra, "bin/remu-console", 0o100755, container::CONSOLE);
        }
        if init.needs_console {
            cpio_entry(&mut extra, "etc/inittab", 0o100644, container::INITTAB);
        }
        if init.needs_console || init.needs_start {
            cpio_entry(&mut extra, "bin/remu-start", 0o100755, container::START);
        }
        if (mount_share && init.container)
            || container_env.is_some()
            || container_autostart.is_some()
            || dxg
        {
            cpio_entry(
                &mut extra,
                "bin/remu-workload",
                0o100755,
                container::WORKLOAD,
            );
        }
        if let Some(env) = container_env {
            cpio_entry(&mut extra, "remu-container-env", 0o100600, env);
        }
        if let Some(startup) = container_autostart {
            cpio_entry(
                &mut extra,
                "remu-container-autostart",
                0o100600,
                &startup.encode()?,
            );
            if !startup.enabled {
                cpio_entry(&mut extra, "remu-container-disabled", 0o100600, &[]);
            } else if startup.restart_on_failure {
                cpio_entry(&mut extra, "remu-container-restart", 0o100600, &[]);
            }
        }
        if mount_share {
            cpio_entry(
                &mut extra,
                "bin/remu-mount-share",
                0o100755,
                include_bytes!("../../disk/container/mount-share.sh"),
            );
            cpio_entry(
                &mut extra,
                "bin/remu-share-group",
                0o100755,
                include_bytes!("../../disk/container/share-group.sh"),
            );
            cpio_entry(
                &mut extra,
                "remu-share-path",
                0o100644,
                mount_path.as_bytes(),
            );
            if !group_users.is_empty() {
                let mut users = group_users.join("\n");
                users.push('\n');
                cpio_entry(
                    &mut extra,
                    "remu-share-group-users",
                    0o100644,
                    users.as_bytes(),
                );
            }
        }
        if transfer {
            cpio_entry(
                &mut extra,
                "bin/remu-transfer-agent",
                0o100755,
                include_bytes!("../../disk/container/transfer-agent.sh"),
            );
        }
        if dxg {
            cpio_entry(
                &mut extra,
                "bin/remu-mount-dxg",
                0o100755,
                include_bytes!("../../disk/container/mount-dxg.sh"),
            );
        }
        if (mount_share || transfer) && !init.has_virtiofs {
            let module = guest_module(
                init.release
                    .as_deref()
                    .context("REmu UKI has no kernel release")?,
                "fs/fuse/virtiofs",
            )?;
            cpio_entry(&mut extra, "remu-virtiofs.ko", 0o100644, &module);
        }
        if install_agent {
            let binary = crate::boot::guest_agent::binary()?;
            cpio_entry(&mut extra, "bin/remu-guest-agent", 0o100755, &binary);
            cpio_entry(&mut extra, "bin/remu-guest-agent-start", 0o100755,
                include_bytes!("../../disk/container/guest-agent.sh"));
            for (name, module) in self.agent_modules()? {
                cpio_entry(&mut extra, &format!("remu-{name}.ko"), 0o100644, &module);
            }
        }
        cpio_entry(&mut extra, "TRAILER!!!", 0, &[]);
        self.legacy_init = compress(&extra)?;
        if dxg {
            let runtime = dxg_container_runtime(
                init.release.as_deref().context("REMu UKI has no kernel release")?,
            )?;
            self.legacy_init.extend_from_slice(&runtime);
        }
        ensure!(
            self.initrd.len() as u64 + self.microcode.len() as u64 + self.legacy_init.len() as u64 <= MAX_INITRD,
            "REMu runtime exceeds the initramfs size limit"
        );
        set_direct_init(&mut self.args)?;
        Ok(true)
    }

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

pub(super) fn boot_architectures(partition: Partition) -> Result<Vec<crate::api::Architecture>> {
    use crate::api::Architecture::{Aarch64, X86_64};
    let reader = FatReader {
        partition,
        position: 0,
        budget: 1 << 20,
    };
    let fs = fatfs::FileSystem::new(reader, fatfs::FsOptions::new())?;
    let root = fs.root_dir();
    let mut architectures = Vec::new();
    for (name, architecture) in [(FALLBACK, X86_64), ("EFI/BOOT/BOOTAA64.EFI", Aarch64)] {
        if root.open_file(name).is_ok() {
            architectures.push(architecture);
        }
    }
    Ok(architectures)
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
    let is_oci = section(&pe, ".osrel")?.is_some_and(|range| {
        std::str::from_utf8(&data[range])
            .is_ok_and(|osrel| osrel.lines().any(|line| line == OCI_RELEASE))
    });
    let mut legacy_init = Vec::new();
    let mut oci_init = None;
    let mut needs_quiet = false;
    if is_oci {
        let archive = decompress(&data[initrd.clone()])?;
        let range = cpio_range(&archive, "init")?.context("REmu OCI initramfs has no /init")?;
        let init = std::str::from_utf8(&archive[range])?;
        legacy_init = adapt_oci_init(init, &mut args)?;
        let release = section(&pe, ".uname")?
            .map(|uname| {
                std::str::from_utf8(&data[uname]).map(|name| name.trim_end_matches('\0').to_owned())
            })
            .transpose()?;
        let container = cpio_range(&archive, "bin/remu-workload")?.is_some();
        needs_quiet = container && container::default_quiet(&mut args);
        let needs_start = container
            && !cpio_range(&archive, "bin/remu-start")?
                .is_some_and(|range| &archive[range] == container::START);
        oci_init = Some(OciInit {
            release,
            script: init.replace(LEGACY_EFI_CHECK, ""),
            has_virtiofs: cpio_range(&archive, "remu-virtiofs.ko")?.is_some(),
            container,
            needs_console: container && cpio_range(&archive, "bin/remu-console")?.is_none(),
            needs_start,
        });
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
        oci_init,
        args,
        needs_quiet,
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

fn decompress(initrd: &[u8]) -> Result<Vec<u8>> {
    let mut archive = Vec::new();
    GzDecoder::new(initrd)
        .take(MAX_OCI_RAMFS + 1)
        .read_to_end(&mut archive)?;
    ensure!(
        archive.len() as u64 <= MAX_OCI_RAMFS,
        "REmu OCI initramfs exceeds the size limit"
    );
    Ok(archive)
}

fn adapt_oci_init(init: &str, args: &mut String) -> Result<Vec<u8>> {
    if !init.lines().any(|line| line == LEGACY_EFI_CHECK.trim_end()) {
        return Ok(Vec::new());
    }
    ensure!(
        init.matches(LEGACY_EFI_CHECK).count() == 1,
        "unexpected EFI check in REmu OCI initramfs"
    );
    set_direct_init(args)?;
    let mut extra = Vec::new();
    let init = init.replace(LEGACY_EFI_CHECK, "");
    cpio_entry(&mut extra, DIRECT_INIT, 0o100755, init.as_bytes());
    cpio_entry(&mut extra, "TRAILER!!!", 0, &[]);
    compress(&extra)
}

fn set_direct_init(args: &mut String) -> Result<()> {
    ensure!(
        args.split_whitespace()
            .filter(|arg| arg.starts_with("rdinit="))
            .count()
            == 1
            && args
                .split_whitespace()
                .any(|arg| matches!(arg, "rdinit=/init" | "rdinit=/remu-direct-init")),
        "unexpected REmu OCI init path"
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
    Ok(())
}

fn compress(extra: &[u8]) -> Result<Vec<u8>> {
    let mut gzip = GzEncoder::new(Vec::new(), Compression::fast());
    gzip.write_all(extra)?;
    Ok(gzip.finish()?)
}

fn guest_module(release: &str, module_path: &str) -> Result<Vec<u8>> {
    ensure!(
        (1..=128).contains(&release.len())
            && release.as_bytes()[0].is_ascii_digit()
            && release
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-_+".contains(&b)),
        "invalid REmu UKI kernel release"
    );
    let root = std::env::var_os("REMU_GUEST_MODULES")
        .map_or_else(|| PathBuf::from("/lib/modules"), PathBuf::from);
    let base = root.join(release).join("kernel").join(module_path);
    let mut module = Vec::new();
    const MAX_MODULE: u64 = 4 << 20;
    for extension in ["ko", "ko.zst"] {
        let file = match File::open(base.with_extension(extension)) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        if extension.ends_with(".zst") {
            let decoder =
                ruzstd::decoding::StreamingDecoder::new_with_max_window_size(file, 8 << 20)?;
            decoder.take(MAX_MODULE + 1).read_to_end(&mut module)?;
        } else {
            file.take(MAX_MODULE + 1).read_to_end(&mut module)?;
        }
        ensure!(
            (4..=MAX_MODULE as usize).contains(&module.len()) && module.starts_with(b"\x7fELF"),
            "invalid guest kernel module {module_path}"
        );
        return Ok(module);
    }
    bail!(
        "{module_path} module for REmu UKI {release} is missing under {}; install linux-modules-{release} on the node",
        root.display()
    )
}

fn dxg_container_runtime(release: &str) -> Result<Vec<u8>> {
    ensure!(
        (1..=128).contains(&release.len())
            && release.as_bytes()[0].is_ascii_digit()
            && release.bytes().all(|b| b.is_ascii_alphanumeric() || b".-_+".contains(&b)),
        "invalid REmu UKI kernel release"
    );
    let root = std::env::var_os("REMU_DXG_CONTAINER_RUNTIME_DIR")
        .map_or_else(|| PathBuf::from("/var/lib/remu/dxg-container-runtime"), PathBuf::from);
    let path = root.join(format!("{release}.cpio.gz"));
    let mut runtime = Vec::new();
    File::open(&path)
        .with_context(|| format!("GPU-P container runtime for {release} is missing at {}; prepare it with tools/dxg-proxy/prepare-container-runtime.sh", path.display()))?
        .take(MAX_INITRD + 1)
        .read_to_end(&mut runtime)?;
    ensure!(
        runtime.starts_with(b"\x1f\x8b") && runtime.len() as u64 <= MAX_INITRD,
        "invalid GPU-P container runtime archive"
    );
    Ok(runtime)
}

pub(crate) fn cpio_range(archive: &[u8], wanted: &str) -> Result<Option<Range<usize>>> {
    let mut data = archive;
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
        let name = name
            .strip_suffix(b"\0")
            .context("invalid initramfs entry name")?;
        if name == b"TRAILER!!!" {
            return Ok(None);
        }
        if name.strip_prefix(b"./").unwrap_or(name) == wanted.as_bytes() {
            ensure!(end <= data.len(), "truncated REmu OCI initramfs file");
            let offset = archive.len() - data.len();
            return Ok(Some(offset + start..offset + end));
        }
        data = data
            .get(end.next_multiple_of(4)..)
            .context("truncated REmu OCI initramfs entry")?;
    }
}

pub(crate) fn cpio_entry(archive: &mut Vec<u8>, name: &str, mode: u32, content: &[u8]) {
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
    fn container_quiet_respects_explicit_kernel_verbosity() {
        for (args, expected) in [
            (
                "console=ttyS0 rdinit=/init",
                "quiet console=ttyS0 rdinit=/init",
            ),
            ("console=ttyS0 quiet", "console=ttyS0 quiet"),
            ("console=ttyS0 debug", "console=ttyS0 debug"),
            ("console=ttyS0 loglevel=7", "console=ttyS0 loglevel=7"),
            (
                "console=ttyS0 ignore_loglevel",
                "console=ttyS0 ignore_loglevel",
            ),
            ("console=ttyS0 -- quiet", "quiet console=ttyS0 -- quiet"),
        ] {
            let mut effective = args.to_owned();
            assert_eq!(container::default_quiet(&mut effective), args != expected);
            assert_eq!(effective, expected);
        }
    }

    #[test]
    fn adapts_only_the_legacy_efi_check() -> Result<()> {
        for init in [
            "#!/bin/busybox sh\necho ready\n",
            "#!/bin/busybox sh\n[ -d /sys/firmware/efi ]\necho ready\n",
        ] {
            let mut args = "console=ttyS0 rdinit=/init".into();
            let appended = adapt_oci_init(init, &mut args)?;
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

    #[test]
    fn shared_uki_mounts_before_running_the_guest_init() -> Result<()> {
        let mut image = Image {
            data: Vec::new(),
            kernel: 0..0,
            initrd: 0..0,
            microcode: 0..0,
            legacy_init: Vec::new(),
            oci_init: Some(OciInit {
                release: None,
                script: include_str!("../../disk/container/init.sh").into(),
                has_virtiofs: true,
                container: false,
                needs_console: false,
                needs_start: false,
            }),
            args: "console=ttyS0 rdinit=/init".into(),
            needs_quiet: false,
        };
        assert!(image.runtime_initrd(
            "/srv/team share",
            &["nginx".into(), "missing".into()],
            None,
            None
        )?);
        assert_eq!(image.args, "console=ttyS0 rdinit=/remu-direct-init");
        let archive = decompress(&image.legacy_init)?;
        let path = cpio_range(&archive, "remu-share-path")?.unwrap();
        let users = cpio_range(&archive, "remu-share-group-users")?.unwrap();
        assert_eq!(&archive[users], b"nginx\nmissing\n");
        assert_eq!(&archive[path], b"/srv/team share");
        assert!(cpio_range(&archive, "bin/remu-share-group")?.is_some());
        let init = cpio_range(&archive, DIRECT_INIT)?.unwrap();
        let init = std::str::from_utf8(&archive[init])?;
        let mount = init.find("/bin/remu-mount-share\n").unwrap();
        assert!(init.find("mount -t ext4").unwrap() < mount);
        assert!(mount < init.find("exec \"$bb\" init").unwrap());
        Ok(())
    }

    #[test]
    fn legacy_container_gets_current_start_script() -> Result<()> {
        let startup = Autostart {
            enabled: true,
            container: true,
            restart_on_failure: true,
            command: vec!["/bin/app".into()],
            ..Default::default()
        };
        let disabled = Autostart {
            enabled: false,
            ..startup.clone()
        };
        for (mount_path, needs_console, startup) in [
            ("", true, None),
            ("/srv/share", true, None),
            ("", false, None),
            ("", false, Some(&startup)),
            ("", false, Some(&disabled)),
        ] {
            let mut image = Image {
                data: Vec::new(),
                kernel: 0..0,
                initrd: 0..0,
                microcode: 0..0,
                legacy_init: Vec::new(),
                oci_init: Some(OciInit {
                    release: None,
                    script: "#!/bin/busybox sh\ntrap - EXIT\nexec \"$bb\" init\n".into(),
                    has_virtiofs: true,
                    container: true,
                    needs_console,
                    needs_start: true,
                }),
                args: "console=ttyS0 rdinit=/init".into(),
                needs_quiet: false,
            };
            assert!(image.runtime_initrd(mount_path, &[], None, startup)?);
            assert_eq!(image.args, "console=ttyS0 rdinit=/remu-direct-init");
            let archive = decompress(&image.legacy_init)?;
            let inittab = cpio_range(&archive, "etc/inittab")?;
            assert_eq!(
                inittab.map(|range| &archive[range]),
                needs_console.then_some(container::INITTAB)
            );
            let start = cpio_range(&archive, "bin/remu-start")?.unwrap();
            assert_eq!(&archive[start], container::START);
            assert_eq!(
                cpio_range(&archive, "remu-container-restart")?.is_some(),
                startup.is_some_and(|s| s.enabled && s.restart_on_failure)
            );
            let init = cpio_range(&archive, DIRECT_INIT)?.unwrap();
            let script = std::str::from_utf8(&archive[init])?;
            let prepare = script.find(container::PREPARE_CONSOLE);
            assert_eq!(prepare.is_some(), needs_console);
            if let Some(prepare) = prepare {
                assert!(prepare < script.find("exec \"$bb\" init").unwrap());
            }
            assert_eq!(
                script.contains("/bin/remu-mount-share"),
                !mount_path.is_empty()
            );
            let workload = cpio_range(&archive, "bin/remu-workload")?;
            assert_eq!(
                workload.map(|range| &archive[range]),
                (!mount_path.is_empty() || startup.is_some()).then_some(container::WORKLOAD)
            );
        }
        Ok(())
    }
}
