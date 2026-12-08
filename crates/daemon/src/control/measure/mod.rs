//! Measurement playback, the control half (`measure_play`, `measure_stop`,
//! `measure_status`): check the request and the file, keep the graph
//! running with a silent stream of our own, wait for the engine and the
//! followers, build each device's buffer at its injection rate (resampled
//! offline when the rates differ), hand the job to the audio threads
//! (`engine::measure`), follow it and take it back.
//!
//! The modules:
//!
//! - `limits`: the run's limits, the peak checks over them and its buffer
//!   sizing,
//! - `wav`: the file it plays,
//! - `continuity`: the playback continuity check of a device's readings,
//! - `check`: the request against the config and the file,
//! - `ready`: what the run waits for before it arms,
//! - `carrier`: the silent stream that keeps the graph running,
//! - `run`: the service's handle, the run's thread and its job.

#[cfg(target_os = "linux")]
mod carrier;
#[cfg(windows)]
#[path = "carrier/windows.rs"]
mod carrier;
#[cfg(not(any(target_os = "linux", windows)))]
#[path = "carrier/unsupported.rs"]
mod carrier;
mod check;
mod continuity;
mod limits;
mod ready;
mod registry;
mod run;
mod wav;

#[cfg(test)]
mod tests;

pub use continuity::{CONTINUITY_NOTE_MS, continuity};
pub use limits::{
    KEEPALIVE_DB, LEAD_IN_MS, MAX_PEAK_BYPASS_DBFS, MAX_PEAK_DBFS, MAX_SAMPLES, MAX_SECONDS,
    max_peak_dbfs,
};
pub use registry::Measurer;
pub use wav::{Wav, read_wav};
