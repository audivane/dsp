//! Sample host-wide CPU use outside the callback loop.

use super::csv;
use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub(super) struct SystemLoad {
    stop: Sender<()>,
    thread: JoinHandle<io::Result<()>>,
}

impl SystemLoad {
    pub fn start(dir: &Path, origin: Instant) -> io::Result<Self> {
        let (stop, receiver) = mpsc::channel();
        let mut out = csv(
            dir,
            "system-load.csv",
            "wall_s,load_1m,load_5m,load_15m,runnable,total_tasks,cpu_total_ticks,cpu_idle_ticks,cpu_busy_pct",
        )?;
        let thread = thread::Builder::new()
            .name("classab-system-load".into())
            .spawn(move || {
                let mut previous = snapshot(&mut out, origin, None)?;
                let interval = Duration::from_secs(1);
                let mut next = origin + interval;
                loop {
                    match receiver.recv_timeout(next.saturating_duration_since(Instant::now())) {
                        Err(RecvTimeoutError::Timeout) => {
                            previous = snapshot(&mut out, origin, Some(previous))?;
                            next += interval;
                            if next <= Instant::now() {
                                next = Instant::now() + interval;
                            }
                        }
                        Ok(()) | Err(RecvTimeoutError::Disconnected) => {
                            snapshot(&mut out, origin, Some(previous))?;
                            return out.flush();
                        }
                    }
                }
            })?;
        Ok(Self { stop, thread })
    }

    pub fn finish(self) -> io::Result<()> {
        drop(self.stop);
        self.thread
            .join()
            .map_err(|_| io::Error::other("system-load sampler panicked"))?
    }
}

fn snapshot(
    out: &mut impl Write,
    origin: Instant,
    previous: Option<(u64, u64)>,
) -> io::Result<(u64, u64)> {
    let wall_s = origin.elapsed().as_secs_f64();
    let load = fs::read_to_string("/proc/loadavg")?;
    let stats = fs::read_to_string("/proc/stat")?;
    let mut load_fields = load.split_whitespace();
    let malformed = || io::Error::other("invalid /proc/loadavg or /proc/stat");
    let (one, five, fifteen) = (
        load_fields.next().ok_or_else(malformed)?,
        load_fields.next().ok_or_else(malformed)?,
        load_fields.next().ok_or_else(malformed)?,
    );
    let (runnable, tasks) = load_fields
        .next()
        .and_then(|v| v.split_once('/'))
        .ok_or_else(malformed)?;
    // guest and guest_nice are already counted in user and nice.
    let mut cpu_fields = stats
        .lines()
        .next()
        .ok_or_else(malformed)?
        .split_whitespace();
    if cpu_fields.next() != Some("cpu") {
        return Err(malformed());
    }
    let mut ticks = [0u64; 8];
    for value in &mut ticks {
        *value = cpu_fields
            .next()
            .and_then(|v| v.parse().ok())
            .ok_or_else(malformed)?;
    }
    let total: u64 = ticks.iter().sum();
    let idle = ticks[3] + ticks[4];
    let busy_pct = previous
        .and_then(|(prev_total, prev_idle)| {
            let dt = total.checked_sub(prev_total)?;
            if dt == 0 {
                return None;
            }
            let di = idle.checked_sub(prev_idle)?;
            Some(100.0 * dt.checked_sub(di)? as f64 / dt as f64)
        })
        .map_or_else(String::new, |pct| format!("{pct:.3}"));
    writeln!(
        out,
        "{wall_s:.9},{one},{five},{fifteen},{runnable},{tasks},{total},{idle},{busy_pct}"
    )?;
    Ok((total, idle))
}
