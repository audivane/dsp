//! Control-plane messages between the daemon and its clients (CLI, UI).
//!
//! Transport: newline-delimited JSON over a Unix socket at
//! `$XDG_RUNTIME_DIR/audivane-dsp.sock` (override: `AUDIVANE_DSP_SOCKET`).
//! One JSON object per line. Requests carry an `id`; responses echo it.
//! After `subscribe`, the server also pushes [`Event`] lines (no `id`) to that
//! connection.
//!
//! Wire examples:
//! ```text
//! → {"id":1,"method":"status"}
//! ← {"id":1,"ok":{...Status...}}
//! → {"id":2,"method":"ab_select","params":{"side":"b","crossfade_ms":10.0}}
//! ← {"id":2,"error":{"code":-32602,"message":"A/B is not configured"}}
//! ← {"event":"meters","data":{...}}
//! ```

use crate::{
    ChainConfig, ConvolutionConfig, CrossfeedConfig, EqProfile, HarmonicsConfig, PitchConfig,
    SampleFormat, UpsamplerConfig,
};
use serde::{Deserialize, Serialize};

mod ab;
mod analysis;
mod config;
mod devices;
mod envelope;
// Harmonic readout and live-meter wire types.
mod harmonics {
    use super::*;

    mod custom;
    mod fit;
    mod live;
    mod readout;

    pub use custom::*;
    pub use fit::*;
    pub use live::*;
    pub use readout::*;
}
mod measure;
mod outputs;
mod presets;
mod status;
mod stems;
mod uploads;
mod varispeed;
mod volume;

pub use ab::*;
pub use analysis::*;
pub use config::*;
pub use devices::*;
pub use envelope::*;
pub use harmonics::*;
pub use measure::*;
pub use outputs::*;
pub use presets::*;
pub use status::*;
pub use stems::*;
pub use uploads::*;
pub use varispeed::*;
pub use volume::*;

/// The browser output ring's lead depth mode.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum LeadMode {
    /// 60 ms: lowest control delay (curated default).
    #[default]
    Live,
    /// 200 ms: phones and recovery after repeated underruns.
    Safe,
    /// An explicit render-ahead lead in milliseconds (the engine caps it at
    /// 120 s and 256 MB ring).
    RenderAhead {
        /// Requested lead, ms.
        ms: u32,
    },
}

// ChainConfig ignores the retired standalone stage. Raw merge patches
// need the same treatment without touching harmonics.dc_block.
fn deserialize_chain_patch<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<serde_json::Value, D::Error> {
    let mut patch = serde_json::Value::deserialize(deserializer)?;
    if let Some(fields) = patch.as_object_mut() {
        fields.remove("dc_block");
        // Complete selections from the original Opus-only editor were
        // pinned even though the format field did not yet exist.
        if let Some(codec) = fields.get_mut("codec").and_then(|c| c.as_object_mut())
            && codec.contains_key("enabled")
            && codec.contains_key("kbps")
        {
            codec.entry("kind").or_insert_with(|| "opus".into());
        }
    }
    Ok(patch)
}

fn yes() -> bool {
    true
}

#[cfg(test)]
mod tests;
