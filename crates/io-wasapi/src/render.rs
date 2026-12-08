//! A reference render loop over [`WasapiOutput`]: the per-period steps the
//! engine's loop (`io-win`) follows, small enough to read in one go, and
//! what the examples play through.
//!
//! On the render thread, after [`prepare`] and an open there (the stream
//! lives on the thread that opened it), [`run`] plays it, per period:
//!
//! 1. Waits on the stream event (timeout: two periods). Until the position
//!    moves steadily ([`crate::DacTracker::is_steady`]) the device is still
//!    starting and its events come late or unevenly, so the timeout is
//!    200 ms then and the stats count no missed event. A timeout checks
//!    the stream and waits again; a device that stopped answering or
//!    firing events ends the loop with an error (see [`crate::output`]).
//! 2. Reads the DAC: position, QPC time, delay.
//! 3. Asks `fill` for exactly one period of left-justified samples (it gets
//!    the reading, for the engine's `dac_read`).
//! 4. Packs them into the device buffer and releases it (`inspect` sees the
//!    bytes first). A write after the queue ran dry is an underrun
//!    ([`crate::DacTracker`]).
//!
//! The loop itself does not allocate, lock, log or do I/O; the caller's
//! `fill` and `inspect` must not either. Counters go out through
//! [`RenderStats`] (relaxed atomics) for another thread to report.

use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};

use crate::com::ComApartment;
use crate::error::Result;
use crate::output::{DacReading, Wake, WasapiOutput};
use crate::thread::Mmcss;
use crate::time::qpc_now_ns;

/// What `fill` says after filling a period.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flow {
    Continue,
    /// This was the last period with data: play it out, then stop.
    Last,
}

/// Live counters, written by the render thread, read anywhere.
#[derive(Debug, Default)]
pub struct RenderStats {
    pub periods: AtomicU64,
    pub underruns: AtomicU64,
    pub missed_events: AtomicU64,
    /// Latest delay, frames.
    pub delay_frames: AtomicI64,
    pub min_delay_frames: AtomicI64,
    pub max_delay_frames: AtomicI64,
    /// QPC ns of the latest DAC reading.
    pub qpc_ns: AtomicU64,
    /// Longest time from the wakeup to the buffer release, ns.
    pub max_cycle_ns: AtomicU64,
}

impl RenderStats {
    pub fn new() -> Self {
        Self {
            min_delay_frames: AtomicI64::new(i64::MAX),
            max_delay_frames: AtomicI64::new(i64::MIN),
            ..Self::default()
        }
    }
}

/// What the render thread holds while the loop runs: its MTA membership
/// and (when MMCSS took it) its "Pro Audio" registration.
pub struct RenderThread {
    _com: ComApartment,
    mmcss: Option<Mmcss>,
}

impl RenderThread {
    /// Whether the thread runs under MMCSS.
    pub fn mmcss(&self) -> bool {
        self.mmcss.is_some()
    }
}

/// Join the MTA and MMCSS on the calling (render) thread. A thread
/// without MMCSS still plays, at normal priority.
pub fn prepare() -> Result<RenderThread> {
    let com = ComApartment::mta()?;
    // Fill QPC's cached frequency here, not on the first period.
    let _ = qpc_now_ns();
    Ok(RenderThread {
        _com: com,
        mmcss: Mmcss::pro_audio().ok(),
    })
}

/// Play until `fill` returns [`Flow::Last`] (then play out what is queued
/// and stop) or `stop` is set (then stop at once). `scratch` holds one
/// period (`period_frames * channels` samples); allocate it before.
/// Returns on the first device error (a lost device among them). Runs on
/// the thread that opened `out` (it cannot move).
pub fn run(
    out: &mut WasapiOutput,
    scratch: &mut [i32],
    stop: &AtomicBool,
    stats: &RenderStats,
    mut fill: impl FnMut(&mut [i32], Option<&DacReading>) -> Flow,
    mut inspect: impl FnMut(&[u8]),
) -> Result<()> {
    let p = out.params();
    let timeout_ms = (2 * u64::from(p.period_frames) * 1000 / u64::from(p.rate)).max(2) as u32 + 1;
    let s = out;
    // The first period goes in before Start.
    let mut flow = fill(scratch, None);
    s.write_i32_inspect(scratch, &mut inspect)?;
    s.start()?;
    // Periods of silence after the last data, so it plays out: the steady
    // lead plus one.
    let mut tail: Option<u64> = None;
    while !stop.load(Ordering::Relaxed) {
        let steady = s.tracker().is_steady();
        match s.wait(if steady {
            timeout_ms
        } else {
            timeout_ms.max(200)
        })? {
            Wake::Buffer => {}
            Wake::Timeout => {
                if steady {
                    stats.missed_events.fetch_add(1, Ordering::Relaxed);
                }
                continue;
            }
            Wake::Other => continue,
        }
        let woke = qpc_now_ns();
        let r = s.wakeup_reading()?;
        stats.delay_frames.store(r.delay_frames, Ordering::Relaxed);
        stats
            .min_delay_frames
            .fetch_min(r.delay_frames, Ordering::Relaxed);
        stats
            .max_delay_frames
            .fetch_max(r.delay_frames, Ordering::Relaxed);
        stats.qpc_ns.store(r.qpc_ns, Ordering::Relaxed);
        match (flow, &mut tail) {
            (Flow::Continue, _) => {
                flow = fill(scratch, Some(&r));
                s.write_i32_inspect(scratch, &mut inspect)?;
            }
            (Flow::Last, None) => {
                // Before the lead is known, assume the double buffer.
                let lead = match s.tracker().steady_lead() {
                    l if l > 0 => l as u64,
                    _ => 2 * u64::from(p.period_frames),
                };
                tail = Some(lead.div_ceil(u64::from(p.period_frames)) + 1);
                s.write_silence()?;
            }
            (Flow::Last, Some(0)) => break,
            (Flow::Last, Some(n)) => {
                *n -= 1;
                s.write_silence()?;
            }
        }
        stats.underruns.store(s.underruns(), Ordering::Relaxed);
        stats.periods.fetch_add(1, Ordering::Relaxed);
        stats
            .max_cycle_ns
            .fetch_max(qpc_now_ns().saturating_sub(woke), Ordering::Relaxed);
    }
    s.stop()
}
