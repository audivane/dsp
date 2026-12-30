//! Queue lead modes: how many frames the producer keeps queued ahead of the
//! worklet.
//!
//! - [`LeadMode::Live`] (default): 60 ms, the S0 setting measured with zero
//!   underruns in Chromium, Firefox and WebKit.
//! - [`LeadMode::Safe`]: 200 ms (the plan's 150 to 250 ms band for phones and
//!   after repeated underruns).
//! - [`LeadMode::RenderAhead`]: an explicit lead in milliseconds for the
//!   later render-ahead mode (the ring is sized to hold it), capped at 120 s
//!   and a 256 MB ring.

use std::sync::atomic::{AtomicU32, Ordering};

/// The Live lead, milliseconds.
pub const LEAD_LIVE_MS: u32 = 60;
/// The Safe lead, milliseconds.
pub const LEAD_SAFE_MS: u32 = 200;
/// Live may grow by jitter up to this lead, milliseconds.
pub const LEAD_LIVE_MAX_MS: u32 = 120;
/// Safe may grow by jitter up to this lead, milliseconds.
pub const LEAD_SAFE_MAX_MS: u32 = 250;
/// Jitter growth step, milliseconds.
pub const JITTER_STEP_MS: u32 = 10;
/// Largest render-ahead lead, milliseconds (120 s).
pub const MAX_LEAD_MS: u32 = 120_000;
/// Largest ring allocation, bytes: header plus interleaved f32 payload.
pub const MAX_RING_BYTES: usize = 256 * 1024 * 1024;
/// A lead at or above this depth fills the ring before the worklet starts
/// consuming, milliseconds.
pub const DEEP_LEAD_MS: u32 = 500;

/// How much the producer keeps queued ahead of the worklet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeadMode {
    /// Default: 60 ms.
    Live,
    /// Phones and overload recovery: 200 ms.
    Safe,
    /// Explicit lead for render ahead, milliseconds (1 ms to 120 s).
    RenderAhead { ms: u32 },
}

impl LeadMode {
    /// The lead in milliseconds, clamped to this mode's limits.
    pub fn ms(self) -> u32 {
        match self {
            Self::Live => LEAD_LIVE_MS,
            Self::Safe => LEAD_SAFE_MS,
            Self::RenderAhead { ms } => ms.clamp(1, MAX_LEAD_MS),
        }
    }

    /// The largest lead this mode may grow to by jitter, milliseconds.
    pub fn max_ms(self) -> u32 {
        match self {
            Self::Live => LEAD_LIVE_MAX_MS,
            Self::Safe => LEAD_SAFE_MAX_MS,
            Self::RenderAhead { .. } => self.ms(),
        }
    }

    /// The lead in frames at `rate`, at least one period (so the producer
    /// can always make progress). Rounded up to the next frame.
    pub fn frames(self, rate: u32, period: u32) -> u32 {
        let frames = (u64::from(rate) * u64::from(self.ms())).div_ceil(1000);
        let frames = u64::min(frames, u64::from(u32::MAX)) as u32;
        frames.max(period).max(1)
    }

    /// The largest lead this mode may grow to at `rate`, frames.
    pub fn max_frames(self, rate: u32, period: u32) -> u32 {
        let frames = (u64::from(rate) * u64::from(self.max_ms())).div_ceil(1000);
        let frames = u64::min(frames, u64::from(u32::MAX)) as u32;
        frames.max(period).max(1)
    }

    /// Jitter growth per detected underrun, frames. Only Live and Safe grow;
    /// Render ahead keeps the lead the user chose.
    pub fn jitter_step_frames(self, rate: u32) -> u32 {
        match self {
            Self::Live | Self::Safe => {
                let frames = (u64::from(rate) * u64::from(JITTER_STEP_MS)).div_ceil(1000);
                frames.clamp(1, u64::from(u32::MAX)) as u32
            }
            Self::RenderAhead { .. } => 0,
        }
    }

    /// Whether the worklet waits for the ring to fill to the lead before it
    /// starts playing (render ahead, or any deep lead).
    pub fn starts_buffered(self, rate: u32) -> bool {
        matches!(self, Self::RenderAhead { .. })
            || u64::from(self.ms()) * 1000 >= u64::from(rate) * u64::from(DEEP_LEAD_MS)
    }
}

/// The live mode encoding: 0 Live, u32::MAX Safe, else RenderAhead ms.
static MODE: AtomicU32 = AtomicU32::new(0);

fn encode(mode: LeadMode) -> u32 {
    match mode {
        LeadMode::Live => 0,
        LeadMode::Safe => u32::MAX,
        LeadMode::RenderAhead { ms } => ms.clamp(1, MAX_LEAD_MS),
    }
}

fn decode(value: u32) -> LeadMode {
    match value {
        0 => LeadMode::Live,
        u32::MAX => LeadMode::Safe,
        ms => LeadMode::RenderAhead {
            ms: ms.min(MAX_LEAD_MS),
        },
    }
}

/// Set the process's lead mode for subsequent opens.
pub fn set_lead_mode(mode: LeadMode) {
    MODE.store(encode(mode), Ordering::Release);
}

/// Set an explicit render-ahead lead in milliseconds.
pub fn set_lead_ms(ms: u32) {
    set_lead_mode(LeadMode::RenderAhead { ms });
}

/// The process's current lead mode (Live until set).
pub fn lead_mode() -> LeadMode {
    decode(MODE.load(Ordering::Acquire))
}

/// The current lead in frames at `rate`, at least `period`.
pub fn lead_frames(rate: u32, period: u32) -> u32 {
    lead_mode().frames(rate, period)
}

/// Progress (0..=1) while a deep lead is filling before the worklet starts;
/// `None` otherwise. Published for the player/UI buffering state.
static BUFFERING: AtomicU32 = AtomicU32::new(NO_BUFFERING);
const NO_BUFFERING: u32 = u32::MAX;

/// The current buffering progress while the browser output ring fills before
/// the worklet starts playing, or `None` when it is not buffering.
pub fn buffering_progress() -> Option<f32> {
    let permille = BUFFERING.load(Ordering::Acquire);
    (permille != NO_BUFFERING).then_some(permille.min(1000) as f32 / 1000.0)
}

/// Publish buffering progress (0..=1).
pub(crate) fn set_buffering_progress(progress: f32) {
    let permille = (progress.clamp(0.0, 1.0) * 1000.0).round() as u32;
    BUFFERING.store(permille.min(1000), Ordering::Release);
}

/// Clear the buffering progress (not buffering).
pub(crate) fn clear_buffering_progress() {
    BUFFERING.store(NO_BUFFERING, Ordering::Release);
}

/// The largest power-of-two ring capacity in frames whose payload plus
/// header fits in [`MAX_RING_BYTES`] for `channels`.
pub(crate) fn max_cap_frames(channels: u32) -> u32 {
    let ch = channels.clamp(1, 2) as usize;
    let payload_max = MAX_RING_BYTES.saturating_sub(crate::ring::HEADER_BYTES);
    let sample_bytes = ch * std::mem::size_of::<f32>();
    let max_samples = payload_max / sample_bytes;
    let mut cap = 1u32;
    while let Some(next) = cap.checked_mul(2) {
        if next as usize > max_samples || next > (1u32 << 30) {
            break;
        }
        cap = next;
    }
    cap.max(2)
}

/// Ring capacity in frames for `lead` plus one period (the producer writes
/// one period per wakeup), rounded up to a power of two. Capped so the ring
/// stays within [`MAX_RING_BYTES`].
pub(crate) fn ring_cap_frames_for(lead: u32, period: u32, channels: u32) -> Result<u32, String> {
    use crate::ring::QUANTUM_FRAMES;
    let Some(want) = lead.checked_add(period) else {
        return Ok(max_cap_frames(channels));
    };
    let want = want.max(QUANTUM_FRAMES as u32).max(4096);
    let cap = want
        .checked_next_power_of_two()
        .ok_or_else(|| format!("ring capacity for lead {lead} overflows"))?;
    Ok(cap.min(max_cap_frames(channels)))
}

/// The lead depth and ring size a fresh open uses for `mode`: the initial
/// lead, the jitter-growth ceiling, and the ring capacity (capped at
/// [`MAX_RING_BYTES`], with the leads clamped to fit the ring).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LeadPlan {
    pub frames: u32,
    pub max_frames: u32,
    pub cap_frames: u32,
}

/// Plan the lead and ring for `mode` at `rate`, `period` and `channels`.
pub fn lead_plan(
    mode: LeadMode,
    rate: u32,
    period: u32,
    channels: u32,
) -> Result<LeadPlan, String> {
    let max_lead = mode.max_frames(rate, period);
    let cap_frames = ring_cap_frames_for(max_lead, period, channels)?;
    let fit = cap_frames.saturating_sub(period).max(period);
    let frames = mode.frames(rate, period).min(fit);
    let max_frames = max_lead.min(fit).max(frames);
    Ok(LeadPlan {
        frames,
        max_frames,
        cap_frames,
    })
}
