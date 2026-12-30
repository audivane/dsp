//! Native fake host for tests: implements the `audivane` audio imports with
//! an in-process simulated worklet consuming the ring at real time.
//!
//! `audio_open(0, rate, channels)` probes a rate against the configured
//! supported list. `audio_open(header_ptr, rate, channels)` starts a thread
//! that runs a [`crate::ring::NativeWorklet`] every 128 frames at `rate`,
//! mirroring `worklet.js` (including its underrun counter, STOP ack and state
//! notifications). `audio_close` stops and joins that thread.

use crate::ring::{self, QUANTUM_FRAMES, Quantum};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

struct Active {
    header_ptr: usize,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

struct State {
    rates: Vec<u32>,
    latency_frames: i32,
    active: Option<Active>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            rates: vec![44_100, 48_000],
            latency_frames: 0,
            active: None,
        }
    }
}

fn state() -> MutexGuard<'static, State> {
    static STATE: OnceLock<Mutex<State>> = OnceLock::new();
    STATE
        .get_or_init(|| Mutex::new(State::default()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn close_active(st: &mut State) {
    if let Some(mut active) = st.active.take() {
        active.stop.store(true, Ordering::Release);
        if let Some(thread) = active.thread.take() {
            let _ = thread.join();
        }
    }
}

fn worklet_loop(header_ptr: usize, rate: u32, stop: Arc<AtomicBool>) {
    let quantum_ns = (QUANTUM_FRAMES as u64).saturating_mul(1_000_000_000) / u64::from(rate.max(1));
    let quantum = Duration::from_nanos(quantum_ns.max(1));
    let mut next = Instant::now() + quantum;
    let mut l = [0.0f32; QUANTUM_FRAMES];
    let mut r = [0.0f32; QUANTUM_FRAMES];
    // SAFETY: the ring lives until `audio_close` joins this thread; the main
    // thread mirrors reading GEN from the SAB at `audio_open`.
    let expected_gen = unsafe { ring::header_generation(header_ptr) };
    let mut worklet = ring::NativeWorklet::attach(header_ptr, expected_gen);
    loop {
        let now = Instant::now();
        if now < next {
            thread::sleep(next - now);
        }
        if stop.load(Ordering::Acquire) {
            break;
        }
        // SAFETY: the ring lives until `audio_close` joins this thread.
        let outcome = worklet.process(&mut l, &mut r);
        if outcome == Quantum::Stopped {
            // STOP acknowledged (or magic/generation gone): the worklet
            // processor returns false and is never called again.
            break;
        }
        next += quantum;
        let now = Instant::now();
        if next < now {
            // Never try to catch up a long stall; continue on a fresh grid.
            next = now + quantum;
        }
    }
}

/// The host's `audio_open` import.
pub(crate) fn audio_open(header_ptr: usize, rate: u32, channels: u32) -> i32 {
    if header_ptr == 0 {
        let st = state();
        return if st.rates.contains(&rate) {
            rate as i32
        } else {
            -22
        };
    }
    let mut st = state();
    close_active(&mut st);
    if !st.rates.contains(&rate) {
        return -22;
    }
    if !(1..=2).contains(&channels) {
        return -22;
    }
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = Arc::clone(&stop);
    let spawned = thread::Builder::new()
        .name("fake-web-worklet".into())
        .spawn(move || worklet_loop(header_ptr, rate, thread_stop));
    match spawned {
        Ok(thread) => {
            st.active = Some(Active {
                header_ptr,
                stop,
                thread: Some(thread),
            });
            rate as i32
        }
        Err(_) => -1,
    }
}

/// The host's `audio_close` import.
pub(crate) fn audio_close(header_ptr: usize) {
    let mut st = state();
    let active_header = st.active.as_ref().map(|a| a.header_ptr);
    if active_header == Some(header_ptr) {
        // SAFETY: the ring is live until the caller drops it after closing.
        unsafe { ring::header_stop_set(header_ptr) };
        close_active(&mut st);
    }
}

/// The host's `audio_latency_frames` import.
pub(crate) fn audio_latency_frames() -> i32 {
    state().latency_frames
}
