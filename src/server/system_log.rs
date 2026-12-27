use super::{App, AxState, HeaderMap, Http, Json, UrlPath, bad, internal};
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    fs::{self, File},
    io::{self, BufWriter, Read, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

const MAX_EVENTS: usize = 512;
const MAX_REPORT: usize = 96;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct Record {
    timestamp_ms: u64,
    event: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    exit_code: Option<u8>,
}

pub(super) struct SystemLog {
    path: PathBuf,
    events: VecDeque<Record>,
    partial: [Vec<u8>; 2],
    program_running: bool,
    stop_reason: &'static str,
}

fn path(root: &Path, vm: &str) -> PathBuf {
    root.join("vm-logs").join(format!("{vm}.json"))
}

fn load(path: &Path) -> io::Result<VecDeque<Record>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(VecDeque::new()),
        Err(error) => return Err(error),
    };
    let mut events: VecDeque<Record> = serde_json::from_reader(file.take(1 << 20))?;
    events.truncate(MAX_EVENTS);
    Ok(events)
}

pub(super) fn remove(root: &Path, vm: &str) -> io::Result<()> {
    match fs::remove_file(path(root, vm)) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

pub(super) async fn read(
    AxState(app): AxState<App>,
    headers: HeaderMap,
    UrlPath(vm): UrlPath<String>,
) -> Http<Json<VecDeque<Record>>> {
    app.auth(&headers)?;
    if !crate::cluster::valid_vm_id(&vm) {
        return Err(bad("VM ID required"));
    }
    if let Some(entry) = app.0.guests.lock().unwrap().get(&vm) {
        return Ok(Json(entry.state.lock().unwrap().log.events.clone()));
    }
    // A stopped VM may no longer be in memory after a node daemon restart.
    let path = path(&app.0.store.root, &vm);
    tokio::task::spawn_blocking(move || load(&path))
        .await
        .map_err(internal)?
        .map(Json)
        .map_err(internal)
}

impl SystemLog {
    pub fn open(root: &Path, vm: &str) -> Self {
        let path = path(root, vm);
        let events = load(&path).unwrap_or_else(|error| {
            eprintln!("read VM system log: {error}");
            VecDeque::new()
        });
        Self {
            path,
            events,
            partial: Default::default(),
            program_running: false,
            stop_reason: "guest_poweroff",
        }
    }

    fn save(&self) -> io::Result<()> {
        let dir = self.path.parent().unwrap();
        fs::create_dir_all(dir)?;
        let mut temp = tempfile::NamedTempFile::new_in(dir)?;
        let mut writer = BufWriter::new(temp.as_file_mut());
        serde_json::to_writer(&mut writer, &self.events)?;
        writer.flush()?;
        drop(writer);
        temp.persist(&self.path)?;
        Ok(())
    }

    fn push(&mut self, event: &str, reason: &str, exit_code: Option<u8>) {
        self.events.push_front(Record {
            timestamp_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
            event: event.to_owned(),
            reason: reason.chars().take(256).collect(),
            exit_code,
        });
        self.events.truncate(MAX_EVENTS);
        if let Err(error) = self.save() {
            eprintln!("write VM system log: {error}");
        }
    }

    pub fn record(&mut self, event: &str, reason: &str) {
        self.push(event, reason, None);
    }

    pub fn start(&mut self, restoring: bool) {
        if restoring {
            self.record("vm_start", "snapshot_restore");
        } else if self.events.is_empty() {
            self.record("vm_start", "");
        } else {
            self.record("vm_restart", "cold_start");
        }
    }

    pub fn reboot(&mut self, reason: &str) {
        self.interrupt_program(reason);
        self.partial = Default::default();
        self.stop_reason = "guest_poweroff";
        self.record("vm_restart", reason);
    }

    pub fn stopping(&mut self, reason: &'static str) {
        self.stop_reason = reason;
        self.record("vm_stop_requested", reason);
    }

    fn interrupt_program(&mut self, reason: &str) {
        if self.program_running {
            self.record("program_exit", reason);
            self.program_running = false;
        }
    }

    pub fn stopped(&mut self, error: Option<&str>) {
        if let Some(error) = error {
            self.interrupt_program("vm_failed");
            self.record("vm_failed", error);
        } else {
            self.interrupt_program(self.stop_reason);
            self.record("vm_stopped", self.stop_reason);
        }
    }

    // Guest reports are telemetry only. Never interpret ordinary console output
    // as a command, or copy guest-supplied text into the persistent log.
    pub fn serial(&mut self, port: usize, data: &[u8]) {
        let mut line = std::mem::take(&mut self.partial[port]);
        for part in data.split_inclusive(|&byte| byte == b'\n') {
            let space = (MAX_REPORT + 1).saturating_sub(line.len());
            line.extend_from_slice(&part[..part.len().min(space)]);
            if part.ends_with(b"\n") {
                if line.len() <= MAX_REPORT
                    && let Some(report) = line.strip_prefix(b"REMU_VM_EVENT ")
                    && let Ok(report) = std::str::from_utf8(report)
                {
                    self.report(report.trim_end_matches(['\r', '\n']));
                }
                line.clear();
            }
        }
        self.partial[port] = line;
    }

    fn report(&mut self, report: &str) {
        match report {
            "boot_complete" => self.record("boot_complete", ""),
            "program_start" | "program_restart" if !self.program_running => {
                self.program_running = true;
                self.record(report, "");
            }
            "autostart_poweroff"
                if self
                    .events
                    .front()
                    .is_some_and(|e| e.event == "program_exit") =>
            {
                self.stopping("autostart_exit");
            }
            _ if self.program_running => {
                if let Some(code) = report.strip_prefix("program_exit ")
                    && let Ok(code) = code.parse::<u8>()
                {
                    let reason = match code {
                        0 => "normal_exit",
                        129..=192 => "signal",
                        _ => "nonzero_exit",
                    };
                    self.program_running = false;
                    self.push("program_exit", reason, Some(code));
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guest_reports_survive_chunk_boundaries_and_cold_restart() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let vm = "vm-0123456789abcdef0123456789abcdef";
        let mut log = SystemLog::open(root, vm);
        log.start(false);
        log.serial(
            0,
            b"ordinary output REMU_VM_EVENT program_start\nREMU_VM_EV",
        );
        log.serial(1, b"ENT program_start\n");
        log.serial(0, b"ENT boot_complete\r\n");
        log.serial(
            1,
            b"REMU_VM_EVENT program_start\nREMU_VM_EVENT program_exit ",
        );
        log.serial(1, b"137\nREMU_VM_EVENT autostart_poweroff\n");
        log.stopped(None);
        drop(log);
        let mut log = SystemLog::open(root, vm);
        log.start(false);
        let events: Vec<_> = log
            .events
            .iter()
            .map(|entry| entry.event.as_str())
            .collect();
        assert_eq!(
            events,
            [
                "vm_restart",
                "vm_stopped",
                "vm_stop_requested",
                "program_exit",
                "program_start",
                "boot_complete",
                "vm_start",
            ]
        );
        assert_eq!(log.events[1].reason, "autostart_exit");
        assert_eq!(log.events[3].exit_code, Some(137));
        assert_eq!(log.events[3].reason, "signal");
        remove(root, vm)?;
        assert!(load(&path(root, vm))?.is_empty());
        Ok(())
    }
}
