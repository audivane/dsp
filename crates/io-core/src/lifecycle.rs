//! Pure, hardware-free lifecycle state machines for ratio resolution, sink
//! transition checks, and `ReserveDevice1` + ALSA device handoff.
//!
//! The pieces live in sibling modules: `rate_mask` (which rate pairs a
//! ladder may offer), `rungs` (rate sets and ladders without allocating),
//! `desired` (what control wants), `bypass` (the engine bypass
//! resampler's fallback), `negotiate` (what an open found and the RT
//! thread's reopen and resume chain decisions), `reopen_gate` and `handoff`.

mod bypass;
mod desired;
mod handoff;
mod negotiate;
mod rate_mask;
mod reopen_gate;
mod rungs;
#[cfg(test)]
mod tests;

pub use bypass::{
    BypassHeld, BypassMiss, BypassNote, BypassOpen, bypass_note, open_and_keep,
    open_with_bypass_fallback, rt_takes,
};
pub use desired::{BypassLeg, DesiredDspConfig};
pub use handoff::{DeviceBackend, DeviceLifecycle, OpenedDevice};
pub use negotiate::{
    NegotiatedKey, PlaybackSessions, ResumeChainStatus, decide_rt_reopen, negotiated_key,
    resume_chain_status,
};
pub use rate_mask::{MASK_OUTPUT_RATES, MAX_RATIONAL_TERM, RatePairMask};
pub use reopen_gate::ReopenGate;
pub use rungs::{DeviceRates, MAX_RUNGS, Rungs, max_rate_any_ladder};
