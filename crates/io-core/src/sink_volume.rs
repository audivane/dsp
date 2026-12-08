//! The engine's side of sink volume ownership: what a sink should show
//! and a change requested from outside the engine.

use audivane_protocol::ipc::SinkChoice;

/// A sink volume change requested from outside the engine (desktop, media
/// keys, `wpctl`), already mapped to the engine's terms.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SinkVolumeRequest {
    pub sink: SinkChoice,
    /// `None` when the write only changed the mute flag.
    pub volume_db: Option<f64>,
    pub balance_db: Option<f64>,
    pub muted: Option<bool>,
}

/// What the engine wants a sink to show (and PipeWire to leave alone).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SinkVolumeView {
    pub volume_db: f64,
    pub balance_db: f64,
    pub muted: bool,
    /// The level the desktop shows as 100 %: the volume ceiling, 0 dB
    /// without one (and on Direct).
    pub ceiling_db: f64,
}

impl SinkVolumeView {
    pub const UNITY: Self = Self {
        volume_db: 0.0,
        balance_db: 0.0,
        muted: false,
        ceiling_db: 0.0,
    };
}
