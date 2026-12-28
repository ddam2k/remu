//! Host-controlled guest installation assets. No guest or API value selects a
//! host executable. Only the node operator supplies the static binary.
use anyhow::{Context, Result, ensure};
use object::{Architecture, Object, ObjectKind};
use std::path::PathBuf;

pub(super) const INSTALL: &str = include_str!("../../scripts/remu-guest-agent-install.sh");
pub(super) const MAX_BINARY: usize = 4 << 20;

pub(super) fn binary() -> Result<Vec<u8>> {
    let path = std::env::var_os("REMU_GUEST_AGENT_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/usr/local/lib/remu/remu-guest-agent"));
    let data = super::image(&path, MAX_BINARY)
        .context("Guest Agent installation binary is missing on this node")?;
    let elf = object::File::parse(data.as_slice()).context("invalid Guest Agent executable")?;
    ensure!(
        elf.format() == object::BinaryFormat::Elf && elf.architecture() == Architecture::X86_64
            && matches!(elf.kind(), ObjectKind::Executable | ObjectKind::Dynamic)
            && elf.entry() != 0 && elf.section_by_name(".interp").is_none(),
        "Guest Agent must be a static Linux x86-64 executable"
    );
    Ok(data)
}

pub(crate) fn preflight() -> Result<()> {
    binary()?;
    std::fs::OpenOptions::new().read(true).write(true).open("/dev/vhost-vsock")
        .context("Guest Agent requires a working /dev/vhost-vsock on this node")?;
    Ok(())
}
