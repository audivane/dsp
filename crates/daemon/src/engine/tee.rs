//! What the master's RT thread gives each follower, built in the processor
//! before the master's varispeed stage.
//!
//! - **The tee** ([`tee_ring`]): each follower gets a single-producer,
//!   single-consumer ring of the source frames (`f64`, with their source
//!   index). The master never waits on it: a full ring drops the block, and
//!   the reader sees the gap in the indices ([`TeeChunk::gap`]).
//! - **The master's position at the DAC** ([`MasterPositionSlot`]): each DAC
//!   reading is mapped through a [`PositionMap`](audivane_dsp_core::drift::PositionMap) to the source position it
//!   carries, published with its time, the applied speed and whether the
//!   stage ramps, through a seqlock.
//! - **The command log** ([`CommandLog`]): each varispeed command with the
//!   source position of the call it starts at, so a follower's stage starts
//!   the same command at the same point of the source.
//! - **The alignment delay** ([`AlignDelay`]): whole source frames in front
//!   of the master's stage, at most [`MAX_ALIGN_MS`], changed under a
//!   cross-fade.
//! - **Per-device slots** ([`FollowerSlots`]): keyed by device, each with the
//!   chain config its own chain instance is built from.
//!
//! **The source index** counts the source frames the processor has been
//! handed, across every block and mode, since it was built. It never
//! restarts: one domain for the tee, the map and the log across resets and
//! reopens.
//!
//! **Keep pitch**: the stretch runs before the
//! tee, so all of it takes stretched frames, and a block without a stage
//! maps as one (the log says `Off`). A toggle restarts the map and the epoch
//! like a new stream ([`TeeRt::new_stream`]), and followers re-sync.
//!
//! **Real time.** Everything is allocated off the RT thread ([`TeeHost`])
//! and arrives through a queue ([`TeeCmd`]); retired parts leave through
//! another ([`TeeRetired`]) and are never freed on the RT thread. With no
//! follower attached the processor only counts source frames: its output
//! and its cost are unchanged.

mod align;
mod command;
mod host;
mod limits;
mod position;
mod ring;
mod rt;

pub use align::{ALIGN_FADE_MS, AlignDelay, QUIET_LEVEL};
pub use command::{
    CommandLog, LOG_LEN, LogRead, LoggedCommand, PlaybackState, PlaybackStateSlot, VsCommand,
};
pub use host::{FollowerSlot, FollowerSlots, TeeHost};
pub use limits::{
    MAX_ALIGN_MS, MAX_BLOCK_FRAMES, MAX_COMP_MS, MAX_FOLLOWERS, MAX_GRAPH_RATE, MAX_LAG_MS,
    MAX_LEAD_MS, QUIET_MARGIN_MS, max_align_frames, max_comp_frames,
};
pub use position::{
    MasterPoint, MasterPositionSlot, STEP_UNIT_SHIFT, StageView, decode_pos, encode_pos,
    step_frames,
};
pub use ring::{TeeChunk, TeeReader, TeeWriter, ring_frames, tee_ring};
pub use rt::{F64Cell, TeeCmd, TeeRetired, TeeRt, TeeShared};

#[cfg(test)]
#[path = "tee_tests.rs"]
mod tests;
