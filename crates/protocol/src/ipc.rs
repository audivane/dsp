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
    ChainConfig, ConvolutionConfig, CrossfeedConfig, DcBlockConfig, EqProfile, HarmonicsConfig,
    PitchConfig, SampleFormat, UpsamplerConfig,
};
use serde::{Deserialize, Serialize};

mod ab;
mod analysis;
mod config;
mod devices;
mod envelope;
mod harmonics;
mod measure;
mod outputs;
mod presets;
mod status;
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
pub use varispeed::*;
pub use volume::*;

fn yes() -> bool {
    true
}

#[cfg(test)]
mod tests;
