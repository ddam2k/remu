use serde::{Deserialize, Serialize};

pub const LISTEN: &str = "127.0.0.1:8080";
pub const ROOT: &str = "remu-snapshots";
pub const TOKEN: &str = "remu-snapshots/api.token";
pub const CONSOLE_OFFSET: &str = "X-Remu-Console-Offset";

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Boot {
    pub disk: String,
    pub disk_controller: String,
    pub create_disk_gib: u16,
    pub cdrom: String,
    pub seed: String,
    pub order: String,
    pub firmware: String,
    pub bios: String,
    pub kernel: String,
    pub initrd: String,
    pub append: String,
    pub fast_boot: bool,
    pub memory_mib: u32,
    pub cpus: u8,
    pub nic: String,
    pub no_network: bool,
    pub free_page_reporting: bool,
    pub debug_firmware: bool,
}

impl Default for Boot {
    fn default() -> Self {
        Self {
            disk: String::new(),
            disk_controller: "ide".into(),
            create_disk_gib: 0,
            cdrom: String::new(),
            seed: String::new(),
            order: "disk".into(),
            firmware: "bios".into(),
            bios: String::new(),
            kernel: String::new(),
            initrd: String::new(),
            append: String::new(),
            fast_boot: false,
            memory_mib: 2048,
            cpus: 1,
            nic: "rtl8139".into(),
            no_network: false,
            free_page_reporting: false,
            debug_firmware: false,
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Request {
    pub name: String,
    pub boot: Option<Boot>,
    pub snapshot_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restore_clock: Option<RestoreClock>,
    pub network: String,
    pub bridge_interface: String,
    pub bridge_link: String,
    pub bridge_key: String,
    pub bridge_helper: String,
    pub hostfwd: Vec<String>,
    pub exit_on_reboot: bool,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum RestoreClock {
    /// Preserve the saved RTC and kvmclock.
    Snapshot,
    /// Set the RTC to host UTC and preserve the saved kvmclock.
    #[default]
    Rtc,
    /// Set the RTC to host UTC and add elapsed host time to kvmclock.
    Realtime,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Starting,
    Running,
    Pausing,
    Paused,
    Resuming,
    Stopping,
    Stopped,
    Failed,
}

impl State {
    pub fn finished(self) -> bool {
        matches!(self, Self::Stopped | Self::Failed)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Guest {
    pub id: String,
    pub name: String,
    pub state: State,
    pub can_snapshot: bool,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub reported_pages: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub snapshot_base: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotKind {
    #[default]
    Full,
    Incremental,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotState {
    Saving,
    Complete,
    Failed,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Snapshot {
    pub id: String,
    pub state: SnapshotState,
    #[serde(rename = "type")]
    pub kind: SnapshotKind,
    pub parent: String,
    pub pause_ms: u64,
    pub error: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delta: Option<Delta>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Delta {
    pub memory_bytes: u64,
    pub disk_bytes: u64,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

pub fn random_id() -> anyhow::Result<String> {
    use std::fmt::Write;
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|error| anyhow::anyhow!("{error}"))?;
    let mut result = String::with_capacity(32);
    for byte in bytes {
        write!(result, "{byte:02x}")?;
    }
    Ok(result)
}

pub fn valid_snapshot_id(id: &str) -> bool {
    id.strip_prefix("snap-").is_some_and(|suffix| {
        suffix.len() == 32 && suffix.bytes().all(|byte| byte.is_ascii_hexdigit())
    })
}
