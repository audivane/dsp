//! The chain's channel bound, shared with the browser build's chain
//! (`browser.rs`).

/// The chain keeps its planar scratch in fixed-size stack arrays of channel
/// references, so the channel count has to be bounded to stay allocation-free.
/// 128 is far above any consumer audio interface.
pub const MAX_CHANNELS: usize = 128;
