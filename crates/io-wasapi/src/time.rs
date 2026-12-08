//! QPC time in nanoseconds: the one clock DAC readings, measurement start
//! times and the engine's timestamps share on Windows (the role
//! `CLOCK_MONOTONIC_RAW` plays on Linux). `IAudioClock::GetPosition`
//! reports its QPC time in 100 ns units of this same counter.

use std::sync::OnceLock;

use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

fn frequency() -> u64 {
    static FREQ: OnceLock<u64> = OnceLock::new();
    *FREQ.get_or_init(|| {
        let mut f = 0i64;
        // SAFETY: writes one i64. Cannot fail on Windows XP and later.
        let _ = unsafe { QueryPerformanceFrequency(&mut f) };
        f.max(1) as u64
    })
}

/// QPC ticks in nanoseconds.
#[inline]
pub fn qpc_to_ns(ticks: u64) -> u64 {
    let f = frequency();
    ((u128::from(ticks) * 1_000_000_000) / u128::from(f)) as u64
}

/// Now, in QPC nanoseconds. No allocation, no lock after the first call
/// (call it once off the render thread to fill the frequency).
#[inline]
pub fn qpc_now_ns() -> u64 {
    let mut t = 0i64;
    // SAFETY: writes one i64.
    let _ = unsafe { QueryPerformanceCounter(&mut t) };
    qpc_to_ns(t.max(0) as u64)
}
