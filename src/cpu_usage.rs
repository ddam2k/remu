use std::{
    sync::atomic::{AtomicI32, Ordering},
    time::{Duration, Instant},
};

pub(crate) const CPU_SAMPLE_INTERVAL: Duration = Duration::from_secs(1);

pub(crate) fn register(clock: &AtomicI32) {
    let mut id = 0;
    if unsafe { libc::pthread_getcpuclockid(libc::pthread_self(), &mut id) } == 0 {
        clock.store(id, Ordering::Release);
    }
}

pub(crate) fn sample(clocks: &[AtomicI32], previous: &mut Option<(Instant, u64)>) -> Option<f64> {
    if clocks.is_empty() {
        return None;
    }
    let now = Instant::now();
    if previous.is_some_and(|(at, _)| now.duration_since(at) < CPU_SAMPLE_INTERVAL) {
        return None;
    }
    let mut cpu_ns = 0;
    for clock in clocks {
        let clock = clock.load(Ordering::Acquire);
        let mut time = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        if clock == 0 || unsafe { libc::clock_gettime(clock, &mut time) } != 0 {
            return None;
        }
        cpu_ns += time.tv_sec as u64 * 1_000_000_000 + time.tv_nsec as u64;
    }
    let (at, before) = previous.replace((now, cpu_ns))?;
    let capacity = now.duration_since(at).as_secs_f64() * 1e9 * clocks.len() as f64;
    Some((100.0 * cpu_ns.saturating_sub(before) as f64 / capacity).min(100.0))
}
