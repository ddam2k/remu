use super::{MAX_DISK, overlay, sparse_copy, sparse_copy_range};
use crate::api::{ContainerEnv, CreateDockerRaw, DockerArchitecture, ImageVersion};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io,
    os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

mod image;
mod layers;
mod registry;
mod uki;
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
            Self::Amd64 => "EFI/BOOT/BOOTX64.EFI",
            Self::Arm64 => "EFI/BOOT/BOOTAA64.EFI",
        }
    }
}

pub(crate) fn is_base(name: &str) -> bool {
    matches!(name, BASE | ARM64_BASE)
}

pub(crate) fn arm64_runtime(disk: &File) -> Result<Option<uki::Runtime>> {
    let Ok(data) = image::read_uki(disk, DockerArchitecture::Arm64) else {
        return Ok(None);
    };
    uki::arm64_runtime(&data)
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

/// Register the reusable container UKI base in a node's managed RAW directory.
pub fn register_base(volumes: &Path) -> Result<PathBuf> {
    register_base_for_architecture(volumes, DockerArchitecture::Amd64)
}

pub fn register_base_for_architecture(
    volumes: &Path,
    architecture: DockerArchitecture,
) -> Result<PathBuf> {
    let directory = volumes.canonicalize()?;
    ensure_base(&directory, architecture)
}

fn ensure_base(volumes: &Path, arch: DockerArchitecture) -> Result<PathBuf> {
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
    let template = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&source)
        .with_context(|| format!("register {} on this node first", source.display()))?;
    ensure!(
        template.metadata()?.is_file(),
        "Ubuntu UKI base must be a managed RAW file"
    );
    if unsafe { libc::flock(template.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } != 0 {
        return Err(io::Error::last_os_error()).context("Ubuntu UKI base is in use");
    }
    let staged = tempfile::NamedTempFile::new_in(volumes)?;
    sparse_copy(&template, staged.as_file())?;
    let original = image::read_uki(staged.as_file(), arch)?;
    let runtime = uki::build(&original, arch)?;
    image::replace_uki(staged.as_file(), arch, &runtime)?;
    uki::validate(&image::read_uki(staged.as_file(), arch)?, arch)?;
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
            ..Default::default()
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
            command,
            ..Default::default()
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

// Publish provenance together with the disk. A different disk that reuses
// the same name must never inherit the original image version.
fn write_version(path: &Path, version: ImageVersion) -> Result<()> {
    let file = File::open(path)?;
    let data = serde_json::to_vec(&version)?;
    if unsafe {
        libc::fsetxattr(file.as_raw_fd(), c"user.remu.image".as_ptr(),
            data.as_ptr().cast(), data.len(), libc::XATTR_CREATE)
    } != 0 {
        return Err(io::Error::last_os_error()).context("store OCI image provenance");
    }
    Ok(())
}

pub(crate) fn image_version(path: &Path) -> Result<Option<ImageVersion>> {
    let file = OpenOptions::new().read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path)?;
    let mut data = [0u8; 4096];
    let len = unsafe {
        libc::fgetxattr(file.as_raw_fd(), c"user.remu.image".as_ptr(),
            data.as_mut_ptr().cast(), data.len())
    };
    if len < 0 {
        let error = io::Error::last_os_error();
        if matches!(error.raw_os_error(), Some(libc::ENODATA | libc::EOPNOTSUPP)) {
            return Ok(None);
        }
        return Err(error.into());
    }
    Ok(Some(serde_json::from_slice(&data[..len as usize])?))
}

pub(crate) fn import(volumes: &Path, destination: &Path, request: CreateDockerRaw) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(540);
    let arch = request.architecture;
    ensure!(!destination.exists(), "RAW image name already exists");
    ensure_base(&volumes.canonicalize()?, arch)?;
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
            uki::validate(&image::read_uki(base, arch)?, arch)?;
            let disk = OpenOptions::new().read(true).write(true).open(path)?;
            let root = image::prepare(base, &disk, request.size_bytes)?;
            let work = path.parent().context("missing staging directory")?;
            let (config, startup, layers, version) = tokio::runtime::Handle::current()
                .block_on(tokio::time::timeout_at(
                    deadline.into(),
                    registry::pull(work, request),
                ))
                .context("OCI registry download timed out")??;
            layers::install(
                root,
                &layers,
                &config,
                &serde_json::to_vec(&startup)?,
                deadline,
            )?;
            Ok(version)
        },
        write_version,
    )
}
