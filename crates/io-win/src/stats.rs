//! A summary of each stream, logged by the control thread when it ends:
//! how long it played, the worst period, and the underruns. The audio
//! thread only counts; this reads its counters.

use crate::shared::Shared;
use audivane_protocol::ipc::EngineState;
use std::sync::atomic::Ordering;
use std::time::Instant;

/// The counters at a stream's start.
struct Mark {
    at: Instant,
    /// The stream's output rate and period (read at its start: a reopen
    /// has moved them by the time it is logged).
    out_rate: u32,
    period_ms: f64,
    periods: u64,
    xrun_events: u64,
    ring_underruns: u64,
    missed_events: u64,
}

impl Mark {
    fn take(s: &Shared) -> Self {
        let r = |a: &std::sync::atomic::AtomicU64| a.load(Ordering::Relaxed);
        let graph = s.graph_rate.load(Ordering::Relaxed).max(1);
        Self {
            at: Instant::now(),
            out_rate: s.output_rate.load(Ordering::Relaxed),
            period_ms: f64::from(s.quantum.load(Ordering::Relaxed)) * 1e3 / f64::from(graph),
            periods: r(&s.periods),
            xrun_events: r(&s.xrun_events),
            ring_underruns: r(&s.ring_underruns),
            missed_events: r(&s.missed_events),
        }
    }
}

/// Watches the state for stream starts and ends.
#[derive(Default)]
pub(crate) struct StreamWatch {
    open: Option<Mark>,
}

impl StreamWatch {
    /// Call often (each control-thread turn).
    pub(crate) fn poll(&mut self, s: &Shared) {
        let playing = s.state() == EngineState::Playing;
        match (&self.open, playing) {
            (None, true) => {
                // The worst cycle is per stream: the audio thread raises it.
                s.max_cycle_ns.store(0, Ordering::Relaxed);
                self.open = Some(Mark::take(s));
            }
            (Some(_), false) => {
                if let Some(m) = self.open.take() {
                    log_end(s, &m);
                }
            }
            _ => {}
        }
    }

    /// Log the stream that is still playing (shutdown).
    pub(crate) fn finish(&mut self, s: &Shared) {
        if let Some(m) = self.open.take() {
            log_end(s, &m);
        }
    }
}

fn log_end(s: &Shared, m: &Mark) {
    let r = |a: &std::sync::atomic::AtomicU64| a.load(Ordering::Relaxed);
    log::info!(
        "stream ended after {:.1} s at {} Hz out: {} periods, worst cycle {:.2} ms of a \
         {:.1} ms period, DAC underruns {}, missed events {}, endpoint underruns {}",
        m.at.elapsed().as_secs_f64(),
        m.out_rate,
        r(&s.periods).saturating_sub(m.periods),
        r(&s.max_cycle_ns) as f64 / 1e6,
        m.period_ms,
        r(&s.xrun_events).saturating_sub(m.xrun_events),
        r(&s.missed_events).saturating_sub(m.missed_events),
        r(&s.ring_underruns).saturating_sub(m.ring_underruns),
    );
}
