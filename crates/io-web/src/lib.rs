//! Browser audio output for the Audivane engine (`wasm32-wasip1-threads`).
//!
//! `WebSystem` implements [`audivane_io_win::system::DacSystem`] for the
//! browser so the real engine driver (`audivane_io_win::Driver<WebSystem>`)
//! runs unchanged over the software endpoints. The DAC is a single-producer,
//! single-consumer ring of interleaved `f32` frames in shared wasm memory
//! ([`ring`]); a JS-only AudioWorklet
//! (`app/src/api/engine/worklet.js`) consumes one 128-frame render quantum
//! per callback and wakes the audio thread through the ring state word.
//!
//! - Device format: S24 (the f32 payload carries 24 bits exactly), stereo (or
//!   mono duplicated by the worklet).
//! - `write` converts left-justified i32 with the existing
//!   `i32_to_f32` helper.
//! - `wait` parks on `memory_atomic_wait32` over the state word until the
//!   ring has room for one period under the configured lead, or a command
//!   arrives.
//! - `reading` delay is written minus played; latency is the context's
//!   `baseLatency + outputLatency` from the host.
//! - `underruns` is the worklet's short-read counter.
//! - Rate opens go through the host `audio_open`; the rate mask is built by
//!   trying each rate through the host.
//! - Lead modes: Live (60 ms, default), Safe (200 ms), or an explicit
//!   render-ahead lead via [`set_lead_mode`] / [`set_lead_ms`].

#![cfg_attr(
    all(target_family = "wasm", target_os = "wasi", target_feature = "atomics"),
    feature(stdarch_wasm_atomic_wait)
)]

mod fake_host;
mod host;
pub mod lead;
pub mod ring;
mod system;

pub use lead::{
    DEEP_LEAD_MS, JITTER_STEP_MS, LEAD_LIVE_MAX_MS, LEAD_LIVE_MS, LEAD_SAFE_MAX_MS, LEAD_SAFE_MS,
    LeadMode, MAX_LEAD_MS, MAX_RING_BYTES, buffering_progress, lead_frames, lead_mode,
    set_lead_mode, set_lead_ms,
};
pub use ring::{
    H_ACTIVE, H_CAP, H_CHANNELS, H_DATA_OFFSET, H_EPOCH, H_GEN, H_LEAD, H_MAGIC, H_PERIOD,
    H_PLAYED_HI, H_PLAYED_LO, H_PRIMED, H_QUANTUM, H_RATE, H_READ, H_STARTED, H_STATE, H_STOP,
    H_STOP_ACK, H_UNDERRUNS_HI, H_UNDERRUNS_LO, H_UNDERRUNS_TOTAL, H_WAITERS, H_WRITE,
    HEADER_BYTES, HEADER_WORDS, MAGIC, QUANTUM_FRAMES, Ring, STOP_ACK_TIMEOUT,
};
pub use system::{WebDac, WebError, WebEvent, WebSystem};
