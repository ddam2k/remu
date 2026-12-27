use serde::Serialize;
use std::{
    collections::HashMap,
    fs,
    io::{self, Read},
    time::{Duration, Instant},
};

// Leave room for JSON escaping of the Linux task name in the bounded reply.
const MAX_PROCESSES: usize = 4096;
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
pub(crate) struct Report {
    memory: Memory,
    total: usize,
    processes: Vec<Process>,
}

#[derive(Default)]
pub(crate) struct Sampler {
    previous: Option<(Instant, HashMap<(u32, u64), u64>)>,
    memory_sample: Option<(Instant, Memory)>,
    stat_buffer: Vec<u8>,
}

fn stat(pid: u32, data: &[u8], page_size: u64) -> Option<(Process, u64, u64)> {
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
    let user = fields.nth(10)?.parse::<u64>().ok()?;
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
    Some((process, started, user.checked_add(system)?))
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

    pub(crate) fn collect(&mut self) -> io::Result<Report> {
        let memory = self.memory()?;
        let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if ticks <= 0 || page_size <= 0 {
            return Err(io::Error::last_os_error());
        }
        let now = Instant::now();
        let mut counters = HashMap::new();
        let mut processes = Vec::new();
        for entry in fs::read_dir("/proc")?.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<u32>().ok())
            else {
                continue;
            };
            // A process may exit while the directory is being enumerated.
            let Ok(mut file) = fs::File::open(entry.path().join("stat")) else {
                continue;
            };
            self.stat_buffer.clear();
            if file.read_to_end(&mut self.stat_buffer).is_err() {
                continue;
            }
            let Some((mut process, started, time)) = stat(pid, &self.stat_buffer, page_size as u64)
            else {
                continue;
            };
            let key = (pid, started);
            if let Some((at, previous)) = &self.previous
                && let Some(before) = previous.get(&key)
                && let Some(delta) = time.checked_sub(*before)
            {
                let elapsed = now.duration_since(*at).as_secs_f64();
                if elapsed > 0.0 {
                    process.cpu_percent = Some(100.0 * delta as f64 / (ticks as f64 * elapsed));
                }
            }
            counters.insert(key, time);
            processes.push(process);
        }
        self.previous = Some((now, counters));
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_task_names_and_linux_stat_fields() {
        let data = b"42 (test ) job) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21";
        let (process, started, ticks) = stat(42, data, 4096).unwrap();
        assert_eq!(process.name, "test ) job");
        assert_eq!(process.state, 'S');
        assert_eq!(ticks, 23);
        assert_eq!(started, 19);
        assert_eq!(process.rss_bytes, 21 * 4096);
        assert!(stat(42, b"42 (vanished)", 4096).is_none());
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
    fn reports_cpu_after_two_samples() {
        let mut sampler = Sampler::default();
        let first = sampler.collect().unwrap();
        assert!(first.processes.iter().all(|p| p.cpu_percent.is_none()));
        let next = sampler.collect().unwrap();
        assert!(
            next.processes
                .iter()
                .any(|p| p.pid == std::process::id() && p.cpu_percent.is_some())
        );
        assert!(next.memory.used_bytes <= next.memory.total_bytes);
    }
}
