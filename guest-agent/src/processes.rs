use serde::Serialize;
use std::{
    collections::HashMap,
    fs,
    io::{self, Read},
    os::unix::fs::DirEntryExt,
    time::{Duration, Instant},
};

// Leave room for JSON escaping of the Linux task name in the bounded reply.
const MAX_PROCESSES: usize = 4096;
const USER_INTERVAL: Duration = Duration::from_secs(3);
const KERNEL_INTERVAL: Duration = Duration::from_secs(15);
// Keep sampling only while process reports are being requested.
const ACTIVE_WINDOW: Duration = Duration::from_secs(5);
// Linux task flags in /proc/<pid>/stat field 9.
const PF_KTHREAD: u64 = 0x0020_0000;
// The VMM and the process tab can request memory during the same polling cycle.
const MEMORY_REUSE_WINDOW: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Serialize)]
pub(crate) struct Memory {
    total_bytes: u64,
    used_bytes: u64,
}

fn read_memory() -> io::Result<Memory> {
    let contents = fs::read_to_string("/proc/meminfo")?;
    let bytes = |name: &str| {
        contents
            .lines()
            .find_map(|line| line.strip_prefix(name))
            .and_then(|value| value.split_whitespace().next()?.parse::<u64>().ok())
            .and_then(|kb| kb.checked_mul(1024))
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing memory counters"))
    };
    let total_bytes = bytes("MemTotal:")?;
    let available = bytes("MemAvailable:")?;
    if total_bytes == 0 || available > total_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid memory counters",
        ));
    }
    Ok(Memory {
        total_bytes,
        used_bytes: total_bytes - available,
    })
}

#[derive(Serialize)]
struct Process {
    pid: u32,
    name: String,
    state: char,
    cpu_percent: Option<f64>,
    rss_bytes: u64,
}

#[derive(Serialize)]
pub(crate) struct Report<'a> {
    memory: Memory,
    total: usize,
    processes: Vec<&'a Process>,
}

struct Sample {
    process: Process,
    kernel: bool,
    inode: u64,
    started: u64,
    ticks: u64,
    at: Instant,
}

#[derive(Default)]
pub(crate) struct Sampler {
    samples: HashMap<u32, Sample>,
    user_at: Option<Instant>,
    kernel_at: Option<Instant>,
    last_request: Option<Instant>,
    memory_sample: Option<(Instant, Memory)>,
    stat_buffer: Vec<u8>,
}

fn stat(pid: u32, data: &[u8], page_size: u64, inode: u64, at: Instant) -> Option<Sample> {
    // comm may itself contain spaces and right parentheses. The final ')'
    // separates it from the numeric fields of /proc/<pid>/stat.
    let start = data.iter().position(|b| *b == b'(')? + 1;
    let end = data.iter().rposition(|b| *b == b')')?;
    let name = String::from_utf8_lossy(data.get(start..end)?)
        .chars()
        .take(16)
        .map(|c| if c.is_control() { '�' } else { c })
        .collect();
    let mut fields = std::str::from_utf8(data.get(end + 1..)?)
        .ok()?
        .split_whitespace();
    let state = fields.next()?.chars().next()?;
    let flags = fields.nth(5)?.parse::<u64>().ok()?;
    let user = fields.nth(4)?.parse::<u64>().ok()?;
    let system = fields.next()?.parse::<u64>().ok()?;
    let started = fields.nth(6)?.parse::<u64>().ok()?;
    let pages = fields.nth(1)?.parse::<i64>().ok()?.max(0) as u64;
    let process = Process {
        pid,
        name,
        state,
        cpu_percent: None,
        rss_bytes: pages.checked_mul(page_size)?,
    };
    Some(Sample {
        process,
        kernel: flags & PF_KTHREAD != 0,
        inode,
        started,
        ticks: user.checked_add(system)?,
        at,
    })
}

impl Sampler {
    pub(crate) fn memory(&mut self) -> io::Result<Memory> {
        if let Some((at, memory)) = self.memory_sample
            && at.elapsed() < MEMORY_REUSE_WINDOW
        {
            return Ok(memory);
        }
        let memory = read_memory()?;
        self.memory_sample = Some((Instant::now(), memory));
        Ok(memory)
    }

    pub(crate) fn collect(&mut self) -> io::Result<Report<'_>> {
        let memory = self.memory()?;
        let now = Instant::now();
        self.refresh(now)?;
        self.last_request = Some(now);
        let mut processes: Vec<_> = self.samples.values().map(|s| &s.process).collect();
        processes.sort_unstable_by(|a, b| {
            b.cpu_percent
                .unwrap_or_default()
                .total_cmp(&a.cpu_percent.unwrap_or_default())
                .then_with(|| b.rss_bytes.cmp(&a.rss_bytes))
                .then_with(|| a.pid.cmp(&b.pid))
        });
        let total = processes.len();
        processes.truncate(MAX_PROCESSES);
        Ok(Report {
            memory,
            total,
            processes,
        })
    }

    pub(crate) fn next_refresh(&self) -> Option<Instant> {
        let until = self.last_request? + ACTIVE_WINDOW;
        let next = (self.user_at? + USER_INTERVAL).min(self.kernel_at? + KERNEL_INTERVAL);
        (next <= until && Instant::now() <= until).then_some(next)
    }

    pub(crate) fn refresh_due(&mut self) -> io::Result<()> {
        let result = self.refresh(Instant::now());
        if result.is_err() {
            // Retry on the next request instead of spinning on an overdue timer.
            self.last_request = None;
        }
        result
    }

    fn refresh(&mut self, now: Instant) -> io::Result<()> {
        let users_due = self
            .user_at
            .is_none_or(|at| now.duration_since(at) >= USER_INTERVAL);
        let kernel_due = self
            .kernel_at
            .is_none_or(|at| now.duration_since(at) >= KERNEL_INTERVAL);
        if !users_due && !kernel_due {
            return Ok(());
        }
        let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if ticks <= 0 || page_size <= 0 {
            return Err(io::Error::last_os_error());
        }
        let entries = fs::read_dir("/proc")?;
        let mut samples = HashMap::with_capacity(self.samples.len());
        for entry in entries.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<u32>().ok())
            else {
                continue;
            };
            // A reused PID has a new proc directory. Read its flags before
            // deciding whether it belongs to the slower sampling interval.
            let inode = entry.ino();
            let mut previous = self.samples.remove(&pid).filter(|s| s.inode == inode);
            if let Some(old) =
                previous.take_if(|old| if old.kernel { !kernel_due } else { !users_due })
            {
                samples.insert(pid, old);
                continue;
            }
            // A process may exit while the directory is being enumerated.
            let Ok(mut file) = fs::File::open(entry.path().join("stat")) else {
                continue;
            };
            self.stat_buffer.clear();
            if file.read_to_end(&mut self.stat_buffer).is_err() {
                continue;
            }
            let Some(mut sample) = stat(pid, &self.stat_buffer, page_size as u64, inode, now)
            else {
                continue;
            };
            if let Some(old) = previous
                && old.started == sample.started
                && old.kernel == sample.kernel
                && let Some(delta) = sample.ticks.checked_sub(old.ticks)
            {
                let elapsed = now.duration_since(old.at).as_secs_f64();
                if elapsed > 0.0 {
                    sample.process.cpu_percent =
                        Some(100.0 * delta as f64 / (ticks as f64 * elapsed));
                }
            }
            samples.insert(pid, sample);
        }
        self.samples = samples;
        if users_due {
            self.user_at = Some(now);
        }
        if kernel_due {
            self.kernel_at = Some(now);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_task_names_and_linux_stat_fields() {
        let data = b"42 (test ) job) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21";
        let now = Instant::now();
        let sample = stat(42, data, 4096, 1, now).unwrap();
        assert_eq!(sample.process.name, "test ) job");
        assert_eq!(sample.process.state, 'S');
        assert_eq!(sample.ticks, 23);
        assert_eq!(sample.started, 19);
        assert_eq!(sample.process.rss_bytes, 21 * 4096);
        assert!(!sample.kernel);
        assert!(stat(42, b"42 (vanished)", 4096, 1, now).is_none());
        let kernel = b"42 (worker) I 1 2 3 4 5 2097152 7 8 9 10 11 12 13 14 15 16 17 18 19 20 0";
        assert!(stat(42, kernel, 4096, 1, now).unwrap().kernel);
    }

    #[test]
    fn shares_recent_memory_and_refreshes_expired_samples() {
        let mut sampler = Sampler::default();
        sampler.memory().unwrap();
        let (at, _) = sampler.memory_sample.unwrap();
        sampler.collect().unwrap();
        assert_eq!(sampler.memory_sample.unwrap().0, at);
        sampler.memory_sample.as_mut().unwrap().0 = at - MEMORY_REUSE_WINDOW;
        sampler.memory().unwrap();
        assert!(sampler.memory_sample.unwrap().0 >= at);
    }

    #[test]
    fn timer_stops_without_recent_process_requests() {
        let mut sampler = Sampler::default();
        sampler.memory().unwrap();
        assert!(sampler.next_refresh().is_none());
        sampler.collect().unwrap();
        let first = sampler.user_at.unwrap();
        assert_eq!(sampler.next_refresh(), Some(first + USER_INTERVAL));
        sampler.refresh(first + USER_INTERVAL).unwrap();
        assert!(sampler.next_refresh().is_none());
        sampler.last_request = Some(first + USER_INTERVAL);
        assert_eq!(sampler.next_refresh(), Some(first + 2 * USER_INTERVAL));
    }

    #[test]
    fn refreshes_users_every_three_seconds_and_kernel_every_fifteen() {
        let mut sampler = Sampler::default();
        let start = Instant::now();
        sampler.refresh(start).unwrap();
        let first = sampler.collect().unwrap();
        assert!(first.processes.iter().all(|p| p.cpu_percent.is_none()));
        assert!(first.memory.used_bytes <= first.memory.total_bytes);
        let pid = std::process::id();
        assert!(!sampler.samples[&pid].kernel);
        sampler.refresh(start + Duration::from_secs(2)).unwrap();
        assert_eq!(sampler.samples[&pid].at, start);
        for seconds in [3, 6, 9, 12, 15] {
            let now = start + Duration::from_secs(seconds);
            sampler.refresh(now).unwrap();
            assert_eq!(sampler.samples[&pid].at, now);
            assert!(sampler.samples[&pid].process.cpu_percent.is_some());
            assert_eq!(
                sampler.kernel_at,
                Some(if seconds == 15 { now } else { start })
            );
        }
    }
}
