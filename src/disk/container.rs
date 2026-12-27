use super::{MAX_DISK, overlay, sparse_copy, sparse_copy_range};
use crate::api::{Architecture, ContainerEnv, CreateDockerRaw, DockerArchitecture};
use anyhow::{Context, Result, ensure};
use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use object::{LittleEndian, Object, ObjectSection, read::pe::PeFile64};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    process::{Command, Output},
    time::{Duration, Instant},
};

mod registry;
pub(crate) use registry::inspect as inspect_image;

pub const BASE: &str = "container-base";
const ARM64_BASE: &str = "container-base-arm64";
pub(crate) const ROOT_LABEL: &str = "remu-container";
pub(crate) const CONSOLE: &[u8] = include_bytes!("container/console.sh");
pub(crate) const INITTAB: &[u8] = include_bytes!("container/inittab");
pub(crate) const START: &[u8] = include_bytes!("container/start.sh");
pub(crate) const WORKLOAD: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/remu-workload"));
pub(crate) const PREPARE_CONSOLE: &str =
    "/bin/remu-console prepare || echo REMU_CONTAINER_CONSOLE_PREPARE_FAILED\n";
const ESP: &str = "c12a7328-f81f-11d2-ba4b-00a0c93ec93b";
const LINUX: &str = "0fc63daf-8483-4772-8e79-3d69d8477de4";
const INIT: &[u8] = include_bytes!("container/init.sh");
pub(crate) const MAX_CONFIG: usize = 64 << 10;
pub(crate) const CONFIG_PATH: &str = "/.remu-container/config";
pub(crate) const AUTOSTART_PATH: &str = "/.remu-container/autostart.json";

impl DockerArchitecture {
    fn base(self) -> &'static str {
        match self {
            Self::Amd64 => BASE,
            Self::Arm64 => ARM64_BASE,
        }
    }

    fn uki(self) -> &'static str {
        match self {
            Self::Amd64 => "::/EFI/BOOT/BOOTX64.EFI",
            Self::Arm64 => "::/EFI/BOOT/BOOTAA64.EFI",
        }
    }

    fn objcopy(self) -> &'static str {
        if self.guest() == Architecture::native() {
            return "objcopy";
        }
        match self {
            Self::Amd64 => "x86_64-linux-gnu-objcopy",
            Self::Arm64 => "aarch64-linux-gnu-objcopy",
        }
    }

    fn installer(self) -> &'static [u8] {
        match self {
            Self::Amd64 => include_bytes!(concat!(env!("OUT_DIR"), "/remu-oci-unpack-amd64")),
            Self::Arm64 => include_bytes!(concat!(env!("OUT_DIR"), "/remu-oci-unpack-arm64")),
        }
    }
}

pub(crate) fn is_base(name: &str) -> bool {
    matches!(name, BASE | ARM64_BASE)
}

pub(crate) fn default_quiet(args: &mut String) -> bool {
    if args
        .split_ascii_whitespace()
        .take_while(|&arg| arg != "--")
        .any(|arg| {
            matches!(arg, "quiet" | "debug" | "ignore_loglevel") || arg.starts_with("loglevel=")
        })
    {
        return false;
    }
    args.insert_str(0, "quiet ");
    true
}

struct Build {
    deadline: Instant,
}

impl Build {
    fn new() -> Self {
        Self {
            deadline: Instant::now() + Duration::from_secs(540),
        }
    }

    fn command(&self, tool: &str) -> Result<Command> {
        let seconds = self
            .deadline
            .saturating_duration_since(Instant::now())
            .as_secs();
        ensure!(seconds > 0, "container disk build timed out");
        let mut command = Command::new("timeout");
        command.args(["--kill-after=3s", &seconds.to_string(), tool]);
        Ok(command)
    }
}

fn run(command: &mut Command, description: &str) -> Result<Output> {
    let result = command
        .output()
        .with_context(|| format!("{description}: start command"))?;
    let log = String::from_utf8_lossy(&result.stderr);
    ensure!(
        result.status.success(),
        "{description}: {} {}",
        result.status,
        log.trim().chars().take(1000).collect::<String>()
    );
    Ok(result)
}

#[derive(Deserialize)]
struct Layout {
    label: String,
    sectorsize: u64,
    partitions: Vec<Partition>,
}

#[derive(Deserialize)]
struct Partition {
    start: u64,
    size: u64,
    #[serde(rename = "type")]
    kind: String,
    uuid: String,
}

fn layout(build: &Build, disk: &Path) -> Result<Layout> {
    #[derive(Deserialize)]
    struct Table {
        partitiontable: Layout,
    }
    let output = run(
        build.command("sfdisk")?.arg("--json").arg(disk),
        "read container disk partition table",
    )?;
    let table = serde_json::from_slice::<Table>(&output.stdout)?.partitiontable;
    ensure!(
        table.label == "gpt"
            && table.sectorsize == 512
            && table.partitions.len() == 2
            && table.partitions[0].kind.eq_ignore_ascii_case(ESP)
            && table.partitions[1].kind.eq_ignore_ascii_case(LINUX)
            && table.partitions.iter().all(|part| part.start > 0
                && part.size > 0
                && part.start.saturating_add(part.size) <= MAX_DISK / 512)
            && table.partitions[0].start + table.partitions[0].size <= table.partitions[1].start,
        "container base requires a GPT with an EFI partition followed by the Linux root partition"
    );
    Ok(table)
}

fn extract_uki(
    build: &Build,
    disk: &Path,
    esp: &Partition,
    dir: &Path,
    arch: DockerArchitecture,
) -> Result<()> {
    run(
        build.command("mcopy")?.current_dir(dir).args([
            "-i",
            &format!("{}@@{}", disk.display(), esp.start * 512),
            arch.uki(),
            "original.efi",
        ]),
        "read container base UKI with mtools",
    )?;
    let data = fs::read(dir.join("original.efi"))?;
    let image = PeFile64::parse(data.as_slice())?;
    let expected = match arch {
        DockerArchitecture::Amd64 => object::Architecture::X86_64,
        DockerArchitecture::Arm64 => object::Architecture::Aarch64,
    };
    ensure!(
        image.architecture() == expected,
        "container UKI must target {}",
        arch.platform()
    );
    run(
        build.command(arch.objcopy())?.current_dir(dir).args([
            "--dump-section",
            ".linux=kernel",
            "--dump-section",
            ".initrd=original.gz",
            "original.efi",
            "unused.efi",
        ]),
        "extract UKI kernel and initramfs",
    )?;
    Ok(())
}

fn unpack(build: &Build, dir: &Path, paths: &[&str]) -> Result<Vec<u8>> {
    let mut archive = tempfile::tempfile()?;
    let initrd = GzDecoder::new(File::open(dir.join("original.gz"))?);
    use std::io::{Read, Seek, SeekFrom};
    ensure!(
        io::copy(&mut initrd.take((32 << 20) + 1), &mut archive)? <= 32 << 20,
        "base initramfs exceeds 32 MiB"
    );
    archive.seek(SeekFrom::Start(0))?;
    let output = run(
        build
            .command("cpio")?
            .args(["--quiet", "-i", "--to-stdout"])
            .args(paths)
            .stdin(archive),
        "read base initramfs files",
    )?;
    Ok(output.stdout)
}

fn add(dir: &Path, path: &str, data: &[u8], mode: u32) -> Result<()> {
    fs::write(dir.join(path), data)?;
    fs::set_permissions(dir.join(path), fs::Permissions::from_mode(mode))?;
    Ok(())
}

fn pack(build: &Build, dir: &Path, paths: &[&str], target: &Path) -> Result<()> {
    use std::io::{Seek, SeekFrom};
    let mut names = tempfile::tempfile()?;
    for path in paths {
        writeln!(names, "{path}")?;
    }
    names.seek(SeekFrom::Start(0))?;
    let archive = run(
        build
            .command("cpio")?
            .current_dir(dir)
            .args(["--quiet", "-o", "-H", "newc", "--owner=0:0"])
            .stdin(names),
        "pack container initramfs",
    )?;
    let mut encoder = GzEncoder::new(File::create(target)?, Compression::fast());
    encoder.write_all(&archive.stdout)?;
    encoder.finish()?;
    Ok(())
}

fn initramfs_tree(dir: &Path, directories: &[&str]) -> Result<()> {
    fs::create_dir(dir)?;
    for name in directories {
        fs::create_dir(dir.join(name))?;
    }
    Ok(())
}

/// Register the reusable container UKI base in a node's managed RAW directory.
pub fn register_base(volumes: &Path) -> Result<PathBuf> {
    register_base_for_architecture(volumes, DockerArchitecture::Amd64)
}

pub fn register_base_for_architecture(
    volumes: &Path,
    architecture: DockerArchitecture,
) -> Result<PathBuf> {
    let directory = volumes.canonicalize()?;
    ensure_base(&Build::new(), &directory, architecture)
}

fn ensure_base(build: &Build, volumes: &Path, arch: DockerArchitecture) -> Result<PathBuf> {
    let base = volumes.join(format!("{}.raw", arch.base()));
    match fs::symlink_metadata(&base) {
        Ok(meta) => {
            ensure!(meta.is_file(), "container-base must be a managed RAW file");
            return Ok(base);
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let mut source = volumes.join(match arch {
        DockerArchitecture::Amd64 => "ubuntu-24.04-uki-base.raw",
        DockerArchitecture::Arm64 => "ubuntu-24.04-uki-base-arm64.raw",
    });
    if arch == DockerArchitecture::Amd64 && !source.exists() {
        source = volumes.join("ubuntu-oci-24-04-uki-base.raw");
    }
    let template = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(&source)
        .with_context(|| format!("register {} on this node first", source.display()))?;
    ensure!(
        template.metadata()?.is_file(),
        "Ubuntu UKI base must be a managed RAW file"
    );
    if unsafe { libc::flock(template.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } != 0 {
        return Err(io::Error::last_os_error()).context("Ubuntu UKI base is in use");
    }
    let work = tempfile::Builder::new()
        .prefix(".container-base-")
        .tempdir_in(volumes)?;
    let dir = work.path();
    let staged = tempfile::NamedTempFile::new_in(volumes)?;
    sparse_copy(&template, staged.as_file())?;
    let table = layout(build, staged.path())?;
    extract_uki(build, staged.path(), &table.partitions[0], dir, arch)?;
    let runtime = dir.join("runtime");
    let directories = ["bin", "etc", "dev", "proc", "sys", "guest"];
    initramfs_tree(&runtime, &directories)?;
    let busybox = unpack(build, dir, &["bin/busybox", "./bin/busybox"])?;
    ensure!(
        !busybox.is_empty(),
        "busybox is missing from the base initramfs"
    );
    add(&runtime, "bin/busybox", &busybox, 0o755)?;
    add(&runtime, "init", INIT, 0o755)?;
    add(
        &runtime,
        "bin/remu-dhcp",
        include_bytes!("container/dhcp.sh"),
        0o755,
    )?;
    add(&runtime, "bin/remu-start", START, 0o755)?;
    add(&runtime, "bin/remu-console", CONSOLE, 0o755)?;
    add(&runtime, "etc/inittab", INITTAB, 0o644)?;
    if arch.guest() == Architecture::native() {
        add(&runtime, "bin/remu-workload", WORKLOAD, 0o755)?;
    } else {
        let compiler = match arch {
            DockerArchitecture::Amd64 => "x86_64-linux-gnu-gcc",
            DockerArchitecture::Arm64 => "aarch64-linux-gnu-gcc",
        };
        fs::write(dir.join("workload.c"), include_bytes!("container/workload.c"))?;
        run(
            build.command(compiler)?.current_dir(dir)
                .args(["-static", "-Os", "-s", "workload.c", "-o", "runtime/bin/remu-workload"]),
            "compile the container workload for the selected guest architecture",
        )?;
    }
    let mut files = directories.to_vec();
    files.extend([
        "init",
        "bin/busybox",
        "bin/remu-dhcp",
        "bin/remu-start",
        "bin/remu-console",
        "bin/remu-workload",
        "etc/inittab",
    ]);
    let virtiofs = unpack(build, dir, &["remu-virtiofs.ko", "./remu-virtiofs.ko"])?;
    if !virtiofs.is_empty() {
        add(&runtime, "remu-virtiofs.ko", &virtiofs, 0o644)?;
        files.push("remu-virtiofs.ko");
    }
    pack(build, &runtime, &files, &dir.join("container.gz"))?;
    replace_uki_runtime(build, dir, arch)?;
    run(
        build.command("mcopy")?.current_dir(dir).args([
            "-o",
            "-i",
            &format!(
                "{}@@{}",
                staged.path().display(),
                table.partitions[0].start * 512
            ),
            "container.efi",
            arch.uki(),
        ]),
        "install container UKI in EFI partition",
    )?;
    staged.as_file().sync_all()?;
    match staged.persist_noclobber(&base) {
        Ok(_) => File::open(volumes)?.sync_all()?,
        Err(error)
            if error.error.kind() == io::ErrorKind::AlreadyExists
                && fs::symlink_metadata(&base).is_ok_and(|meta| meta.is_file()) => {}
        Err(error) => return Err(error.error.into()),
    }
    Ok(base)
}

fn replace_uki_runtime(build: &Build, dir: &Path, arch: DockerArchitecture) -> Result<()> {
    let original = fs::read(dir.join("original.efi"))?;
    let image = PeFile64::parse(original.as_slice())?;
    let cmdline = image
        .section_by_name(".cmdline")
        .context("Ubuntu UKI has no embedded kernel command line")?;
    let mut args = std::str::from_utf8(cmdline.data()?)?
        .trim_end_matches('\0')
        .trim()
        .to_owned();
    ensure!(
        !args.is_empty() && !args.contains('\0'),
        "invalid Ubuntu UKI kernel command line"
    );
    default_quiet(&mut args);
    args.push('\0');
    let cmdline_size = args.len() as u64;
    fs::write(dir.join("cmdline"), args)?;
    let alignment = u64::from(
        image
            .nt_headers()
            .optional_header
            .section_alignment
            .get(LittleEndian),
    );
    ensure!(alignment.is_power_of_two(), "invalid UKI section alignment");
    let end = image
        .sections()
        .map(|section| section.address().saturating_add(section.size()))
        .max()
        .context("empty Ubuntu UKI")?;
    // Recreate .cmdline so its PE virtual size includes the longer command line.
    let cmdline_address = end.div_ceil(alignment) * alignment;
    let initrd_address = (cmdline_address + cmdline_size).div_ceil(alignment) * alignment;
    run(
        build.command(arch.objcopy())?.current_dir(dir).args([
            "--remove-section",
            ".initrd",
            "--remove-section",
            ".cmdline",
            "original.efi",
            "stub.efi",
        ]),
        "remove the Ubuntu initramfs and command line from the container UKI",
    )?;
    run(
        build.command(arch.objcopy())?.current_dir(dir).args([
            "--add-section",
            ".cmdline=cmdline",
            "--set-section-flags",
            ".cmdline=contents,alloc,load,readonly,data",
            "--change-section-vma",
            &format!(".cmdline={cmdline_address:#x}"),
            "--add-section",
            ".initrd=container.gz",
            "--set-section-flags",
            ".initrd=contents,alloc,load,readonly,data",
            "--change-section-vma",
            &format!(".initrd={initrd_address:#x}"),
            "stub.efi",
            "container.efi",
        ]),
        "add the container initramfs and command line to the UKI",
    )?;
    Ok(())
}

#[derive(Deserialize)]
struct Image {
    architecture: String,
    os: String,
    config: ImageConfig,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ImageConfig {
    entrypoint: Option<Vec<String>>,
    cmd: Option<Vec<String>>,
    env: Option<Vec<String>>,
    #[serde(default)]
    user: String,
    #[serde(default)]
    working_dir: String,
}

impl ImageConfig {
    fn encode(
        self,
        overrides: BTreeMap<String, String>,
    ) -> Result<(Vec<u8>, crate::api::Autostart)> {
        let startup = crate::api::Autostart {
            enabled: true,
            container: true,
            entrypoint: self.entrypoint.unwrap_or_default(),
            command: self.cmd.unwrap_or_default(),
        };
        let argv = startup.entrypoint.iter().chain(&startup.command);
        ensure!(
            argv.clone()
                .next()
                .is_some_and(|command| !command.is_empty()),
            "Docker image has no entrypoint or command"
        );
        startup.validate()?;
        let mut env = BTreeMap::new();
        for value in self.env.into_iter().flatten() {
            let (name, value) = value
                .split_once('=')
                .context("invalid environment entry in Docker image")?;
            ensure!(!name.is_empty(), "empty Docker environment variable name");
            env.insert(name.to_owned(), value.to_owned());
        }
        env.extend(overrides);
        let workdir = if self.working_dir.is_empty() {
            "/".to_owned()
        } else {
            self.working_dir
        };
        ensure!(
            workdir.starts_with('/'),
            "Docker working directory must be absolute"
        );
        let values = [self.user, workdir]
            .into_iter()
            .chain(
                env.into_iter()
                    .map(|(name, value)| format!("{name}={value}")),
            )
            .chain([String::new()])
            .chain(argv.cloned());
        let mut config = Vec::new();
        for value in values {
            ensure!(
                !value.contains('\0'),
                "NUL byte in Docker process configuration"
            );
            config.extend_from_slice(value.as_bytes());
            config.push(0);
        }
        ensure!(
            config.len() <= MAX_CONFIG,
            "Docker process configuration exceeds 64 KiB"
        );
        Ok((config, startup))
    }
}

pub(crate) fn read_config(data: &[u8]) -> Result<(ContainerEnv, crate::api::Autostart)> {
    let config = data
        .strip_suffix(&[0])
        .context("truncated Docker process configuration")?;
    let mut fields = std::str::from_utf8(config)?.split('\0');
    fields.next().context("missing Docker user")?;
    fields.next().context("missing Docker working directory")?;
    let mut env = BTreeMap::new();
    loop {
        let entry = fields
            .next()
            .context("missing Docker environment terminator")?;
        if entry.is_empty() {
            break;
        }
        let (name, value) = entry
            .split_once('=')
            .context("invalid Docker environment entry")?;
        ensure!(!name.is_empty(), "empty Docker environment variable name");
        env.insert(name.to_owned(), value.to_owned());
    }
    let command = fields.map(str::to_owned).collect::<Vec<_>>();
    ensure!(
        command.first().is_some_and(|command| !command.is_empty()),
        "Docker image has no entrypoint or command"
    );
    Ok((
        ContainerEnv(env),
        crate::api::Autostart {
            enabled: true,
            container: true,
            entrypoint: vec![],
            command,
        },
    ))
}

#[cfg(test)]
fn read_environment(data: &[u8]) -> Result<ContainerEnv> {
    Ok(read_config(data)?.0)
}

#[cfg(test)]
#[test]
fn docker_environment_keeps_empty_values_and_preserves_value_bytes() -> Result<()> {
    let config = b"1000:1000\0/app\0EMPTY=\0UPDATE=a=b\nnext\0\0/bin/app\0";
    let env = read_environment(config)?;
    assert_eq!(env.encode()?, b"EMPTY=\0UPDATE=a=b\nnext\0\0");
    assert_eq!(ContainerEnv::default().encode()?, b"\0");
    assert!(read_environment(b"root\0/\0KEY=value\0/bin/app\0").is_err());
    Ok(())
}

#[cfg(test)]
#[test]
fn docker_autostart_preserves_image_command_and_argument_boundaries() -> Result<()> {
    let image: ImageConfig = serde_json::from_value(serde_json::json!({
        "Entrypoint": ["/entry.sh", "two words"], "Cmd": ["program", ""],
        "Env": ["KEY=value"], "User": "1000", "WorkingDir": "/app"
    }))?;
    let (bytes, startup) = image.encode(BTreeMap::new())?;
    assert_eq!(startup.entrypoint, ["/entry.sh", "two words"]);
    assert_eq!(startup.command, ["program", ""]);
    let (env, legacy) = read_config(&bytes)?;
    assert_eq!(env.0["KEY"], "value");
    assert_eq!(legacy.command, ["/entry.sh", "two words", "program", ""]);
    assert_eq!(startup.encode()?, b"\x01/entry.sh\0two words\0program\0\0");
    let disabled = crate::api::Autostart {
        enabled: false,
        ..startup
    };
    assert_eq!(disabled.encode()?[0], 0);
    Ok(())
}

pub(crate) fn import(volumes: &Path, destination: &Path, request: CreateDockerRaw) -> Result<()> {
    let build = Build::new();
    let arch = request.architecture;
    ensure!(!destination.exists(), "RAW image name already exists");
    ensure_base(&build, &volumes.canonicalize()?, arch)?;
    // The ARM64 backend requires a plain RAW boot disk.
    let format = match arch {
        DockerArchitecture::Amd64 => overlay::PopulatedFormat::Overlay,
        DockerArchitecture::Arm64 => overlay::PopulatedFormat::Raw,
    };
    overlay::create_populated(
        volumes,
        destination,
        arch.base(),
        request.size_bytes,
        format,
        |base, path| {
            let base_path = format!("/proc/{}/fd/{}", std::process::id(), base.as_raw_fd());
            let table = layout(&build, Path::new(&base_path))?;
            copy_container_layout(base, path, &table.partitions[1])?;
            let disk = path.canonicalize()?;
            let work = disk.parent().unwrap();
            extract_uki(&build, &disk, &table.partitions[0], work, arch)?;
            ensure!(
                unpack(&build, work, &["init", "./init"])?
                    .windows(b"REMU_CONTAINER_BOOT_FAILED".len())
                    .any(|part| part == b"REMU_CONTAINER_BOOT_FAILED"),
                "container-base has no REmu container runtime"
            );
            prepare_root(&build, &disk, table, request.size_bytes)?;
            let (config, startup, image_size) = tokio::runtime::Handle::current()
                .block_on(tokio::time::timeout_at(
                    build.deadline.into(),
                    registry::pull(work, request),
                ))
                .context("OCI registry download timed out")??;
            prepare_image_source(&build, work, image_size)?;
            install(&build, work, &config, &serde_json::to_vec(&startup)?, arch)
        },
    )
}

fn copy_container_layout(base: &File, path: &Path, root: &Partition) -> Result<()> {
    let output = OpenOptions::new().write(true).open(path)?;
    let size = base.metadata()?.len();
    let root_end = (root.start + root.size) * 512;
    ensure!(
        root_end <= size,
        "container base root partition exceeds disk size"
    );
    output.set_len(size)?;
    // Keep the boot partition and both GPT headers. The installer reformats root.
    sparse_copy_range(base, &output, 0..root.start * 512)?;
    sparse_copy_range(base, &output, root_end..size)
}

fn prepare_root(build: &Build, path: &Path, table: Layout, size: u64) -> Result<()> {
    let old_size = fs::metadata(path)?.len();
    let root = &table.partitions[1];
    if size != old_size {
        OpenOptions::new().write(true).open(path)?.set_len(size)?;
        run(
            build
                .command("sgdisk")?
                .args([
                    "--move-second-header",
                    "--delete=2",
                    &format!("--new=2:{}:0", root.start),
                    "--typecode=2:8300",
                    "--change-name=2:Container-Root",
                    &format!("--partition-guid=2:{}", root.uuid),
                ])
                .arg(path),
            "resize the container root partition",
        )?;
    }
    let table = layout(build, path)?;
    let root = &table.partitions[1];
    run(
        build
            .command("mkfs.ext4")?
            .args([
                "-q",
                "-F",
                "-L",
                ROOT_LABEL,
                "-b",
                "4096",
                "-E",
                &format!(
                    "offset={},lazy_itable_init=1,lazy_journal_init=1",
                    root.start * 512
                ),
            ])
            .arg(path)
            .arg((root.size / 8).to_string()),
        "format the container root filesystem",
    )?;
    Ok(())
}

fn prepare_image_source(build: &Build, work: &Path, image_size: u64) -> Result<()> {
    let storage_size = image_size + image_size / 32 + (32 << 20);
    File::create(work.join("source.ext4"))?.set_len(storage_size.next_multiple_of(4096))?;
    run(
        build.command("mkfs.ext4")?.current_dir(work).args([
            "-q",
            "-F",
            "-m",
            "0",
            "-O",
            "^has_journal",
            "-d",
            "oci",
            "source.ext4",
        ]),
        "write OCI layout to installer source disk",
    )?;
    fs::remove_dir_all(work.join("oci"))?;
    Ok(())
}

fn install(
    build: &Build,
    work: &Path,
    config: &[u8],
    startup: &[u8],
    arch: DockerArchitecture,
) -> Result<()> {
    let seed = work.join("installer");
    let dirs = ["bin", "dev", "proc", "source", "target"];
    initramfs_tree(&seed, &dirs)?;
    add(
        &seed,
        "bin/busybox",
        &unpack(build, work, &["bin/busybox", "./bin/busybox"])?,
        0o755,
    )?;
    add(&seed, "init", include_bytes!("container/install.sh"), 0o755)?;
    add(&seed, "bin/remu-oci-unpack", arch.installer(), 0o755)?;
    add(&seed, "container-config", config, 0o600)?;
    add(&seed, "container-autostart", startup, 0o600)?;
    let files: Vec<_> = dirs
        .into_iter()
        .chain([
            "bin/busybox",
            "bin/remu-oci-unpack",
            "init",
            "container-config",
            "container-autostart",
        ])
        .collect();
    pack(build, &seed, &files, &work.join("installer.gz"))?;
    // Expand image-controlled paths and metadata inside an isolated guest.
    let mut installer = match arch {
        DockerArchitecture::Amd64 => {
            let mut command = build.command("qemu-system-x86_64")?;
            command.args([
                "-machine", "accel=kvm:tcg",
                "-append", "console=ttyS0 quiet panic=1",
            ]);
            command
        }
        DockerArchitecture::Arm64 => {
            let mut command = build.command("qemu-system-aarch64")?;
            command.args([
                "-machine", "virt,accel=tcg", "-cpu", "cortex-a57",
                "-append", "console=ttyAMA0 quiet panic=1",
            ]);
            command
        }
    };
    let output = run(
        installer
            .current_dir(work)
            .args([
                "-m",
                "384",
                "-nodefaults",
                "-no-user-config",
                "-display",
                "none",
                "-serial",
                "stdio",
                "-monitor",
                "none",
                "-no-reboot",
                "-nic",
                "none",
                "-kernel",
                "kernel",
                "-initrd",
                "installer.gz",
                "-drive",
                "if=virtio,format=raw,file=image,discard=unmap,detect-zeroes=unmap",
                "-drive",
                "if=virtio,format=raw,readonly=on,file=source.ext4",
            ]),
        "run isolated container filesystem installer",
    )?;
    let output = String::from_utf8_lossy(&output.stdout);
    ensure!(
        output
            .lines()
            .any(|line| line.trim() == "REMU_CONTAINER_INSTALL_COMPLETE"),
        "extract Docker root filesystem: {}",
        output
            .lines()
            .rev()
            .take(8)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join(" ")
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::FileExt;

    #[test]
    fn container_layout_copy_keeps_boot_and_partition_tables_and_clears_old_root() -> Result<()> {
        let base = tempfile::tempfile()?;
        base.set_len(16384)?;
        base.write_all_at(b"EFI", 4096)?;
        base.write_all_at(b"old root", 8192)?;
        base.write_all_at(b"backup GPT", 15360)?;
        let target = tempfile::NamedTempFile::new()?;
        copy_container_layout(
            &base,
            target.path(),
            &Partition {
                start: 16,
                size: 13,
                kind: LINUX.into(),
                uuid: String::new(),
            },
        )?;
        let image = fs::read(target.path())?;
        assert_eq!(image.len(), 16384);
        assert_eq!(&image[4096..4099], b"EFI");
        assert!(image[8192..14848].iter().all(|&byte| byte == 0));
        assert_eq!(&image[15360..15370], b"backup GPT");
        Ok(())
    }
}
