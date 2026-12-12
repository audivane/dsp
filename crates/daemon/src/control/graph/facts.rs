//! What the control plane sees of the graph, and the options to start it.
//! Platform neutral: the Windows stand-in (`unsupported.rs`) shares it.

use super::default_restore_path;
use audivane_protocol::ipc::{AppRule, SinkChoice, WindowsSharedFormat};
use std::path::PathBuf;

pub const DSP_SINK_NAME: &str = "audivane_dsp";
pub const DIRECT_SINK_NAME: &str = "audivane_direct";

/// One `Stream/Output/Audio` node.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StreamFact {
    pub node: u32,
    pub app_name: Option<String>,
    pub binary: Option<String>,
    /// `application.process.id`: the process the stream comes from.
    pub pid: Option<u32>,
    pub media_name: Option<String>,
    pub rate: Option<u32>,
    pub channels: Option<u32>,
    /// Negotiated format name, e.g. `S32LE`.
    pub format: Option<String>,
    pub volume: Option<f64>,
    pub muted: bool,
    /// The level it plays at, dB (loudest channel times its master), once
    /// it reported its volume.
    pub volume_db: Option<f64>,
    /// One of our sinks, when the stream is linked to one.
    pub sink: Option<SinkChoice>,
    pub sink_node: Option<u32>,
    /// True while PipeWire reports the node as running.
    pub running: bool,
}

/// One of our two driver sinks, when registered.
#[derive(Clone, Debug, PartialEq)]
pub struct SinkFact {
    pub choice: SinkChoice,
    pub node: u32,
    /// `object.serial`, which is what `target.object` accepts.
    pub serial: Option<u64>,
    pub name: String,
    pub channels: Option<u32>,
    pub volume: Option<f64>,
    pub muted: bool,
}

/// Everything the control plane needs from the graph, as one comparable value.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Facts {
    pub streams: Vec<StreamFact>,
    pub sinks: Vec<SinkFact>,
    /// `default.audio.sink`, the effective default, when the metadata has one.
    pub default_sink: Option<String>,
    /// The Windows console default is one of the driver's virtual endpoints.
    pub default_audivane: bool,
    /// `default.configured.audio.sink`, the user's preference, when set. It
    /// can differ from `default_sink` (e.g. a preferred device is unplugged).
    pub default_configured_sink: Option<String>,
    /// `node.description` of the effective default sink when it is not one of
    /// ours (the output an unrouted stream plays on in per-app mode). `None`
    /// when the default is ours, unset, or names a sink that does not exist.
    pub normal_output: Option<String>,
    pub windows_shared_format: Option<WindowsSharedFormat>,
}

impl Facts {
    pub fn sink(&self, choice: SinkChoice) -> Option<&SinkFact> {
        self.sinks.iter().find(|s| s.choice == choice)
    }

    /// Streams linked to one of our sinks.
    pub fn streams_on(&self, choice: SinkChoice) -> Vec<&StreamFact> {
        self.streams
            .iter()
            .filter(|s| s.sink == Some(choice))
            .collect()
    }
}

#[derive(Clone, Debug)]
pub struct GraphOptions {
    pub dsp_sink_name: String,
    pub direct_sink_name: String,
    /// App rules to apply to newly appearing streams.
    pub rules: Vec<AppRule>,
    /// Start in system-wide mode (make our sink the default).
    pub system_default: bool,
    /// Where the pre-takeover session default is persisted so a crash can be
    /// repaired on the next start. `None` disables crash safety (tests that
    /// never touch the default).
    pub restore_path: Option<PathBuf>,
    #[cfg(windows)]
    pub shared_rate: u32,
    #[cfg(windows)]
    pub shared_format_path: Option<PathBuf>,
}

impl Default for GraphOptions {
    fn default() -> Self {
        Self {
            dsp_sink_name: DSP_SINK_NAME.to_string(),
            direct_sink_name: DIRECT_SINK_NAME.to_string(),
            rules: Vec::new(),
            system_default: true,
            restore_path: default_restore_path(),
            #[cfg(windows)]
            shared_rate: 48_000,
            #[cfg(windows)]
            shared_format_path: None,
        }
    }
}
