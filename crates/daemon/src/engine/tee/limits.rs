//! The tee's limits: followers, alignment, compensation and ring sizes.

/// Most followers.
pub const MAX_FOLLOWERS: usize = 3;
/// The most the master is delayed for alignment, ms: what a follower at
/// the default quantum needs (up to about 60 ms, three periods queued on
/// both sides) and the whole negative trim range on top.
pub const MAX_ALIGN_MS: f64 = 120.0;
/// The most chain latency the devices' compensation evens out, ms: the
/// master's in its alignment delay ([`TeeCmd::SetComp`](super::rt::TeeCmd::SetComp)), a follower's
/// after its chain. A linear-phase room-correction filter of 64 k taps at
/// 48 kHz is about 680 ms.
pub const MAX_COMP_MS: f64 = 1000.0;
/// The longest a speed command waits for the followers, ms.
pub const MAX_LEAD_MS: f64 = 200.0;

/// The silence a shrink of the alignment waits for beyond the delay
/// line's own history, ms: the master's device queue (about 64 ms at the
/// default quantum) and the followers' read points behind the tee, so the
/// step the followers take for it lands in silence too.
pub const QUIET_MARGIN_MS: f64 = 150.0;
/// The highest graph rate the delay line and the rings are sized for.
pub const MAX_GRAPH_RATE: u32 = 768_000;

/// The largest block the processor takes, frames (a varispeed call's
/// `2n + 1` source frames at n = 8192, with room to spare).
pub const MAX_BLOCK_FRAMES: usize = 32_768;

/// Seqlock retries a reader makes before it gives up.
pub(super) const READ_TRIES: usize = 64;

/// Frames of `ms` at `rate`.
pub(crate) fn ms_frames(ms: f64, rate: u32) -> usize {
    (ms.max(0.0) * 1e-3 * f64::from(rate)).round() as usize
}

/// The alignment cap at `rate`, frames.
pub fn max_align_frames(rate: u32) -> usize {
    ms_frames(MAX_ALIGN_MS, rate)
}

/// The compensation cap at `rate`, frames.
pub fn max_comp_frames(rate: u32) -> usize {
    ms_frames(MAX_COMP_MS, rate)
}

/// The most a follower plays late beyond the alignment, ms: past the
/// alignment's cap it plays unaligned.
pub const MAX_LAG_MS: f64 = 200.0;
