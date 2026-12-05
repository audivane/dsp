//! What the control plane sees of the graph, and the options to start it.

use super::snapshot::default_restore_path;
use super::*;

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
    /// `default.configured.audio.sink`, the user's preference, when set. It
    /// can differ from `default_sink` (e.g. a preferred device is unplugged).
    pub default_configured_sink: Option<String>,
    /// `node.description` of the effective default sink when it is not one of
    /// ours (the output an unrouted stream plays on in per-app mode). `None`
    /// when the default is ours, unset, or names a sink that does not exist.
    pub normal_output: Option<String>,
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
}

impl Default for GraphOptions {
    fn default() -> Self {
        Self {
            dsp_sink_name: DSP_SINK_NAME.to_string(),
            direct_sink_name: DIRECT_SINK_NAME.to_string(),
            rules: Vec::new(),
            system_default: true,
            restore_path: default_restore_path(),
        }
    }
}

impl Graph {
    pub(super) fn build_facts(&self) -> Facts {
        let mut sinks: Vec<SinkFact> = self
            .nodes
            .iter()
            .filter_map(|(id, node)| {
                let choice = node.choice?;
                Some(SinkFact {
                    choice,
                    node: *id,
                    serial: node.serial,
                    name: node.node_name.clone().unwrap_or_default(),
                    channels: node.channels,
                    volume: node.volume,
                    muted: node.muted,
                })
            })
            .collect();
        sinks.sort_by_key(|s| s.node);

        let mut streams: Vec<StreamFact> = self
            .nodes
            .iter()
            .filter(|(_, node)| node.is_stream())
            .map(|(id, node)| {
                let linked = self
                    .links
                    .values()
                    .find(|(out, input)| out == id && self.sink_choice(*input).is_some());
                let sink_node = linked.map(|(_, input)| *input);
                StreamFact {
                    node: *id,
                    app_name: node.app_name.clone(),
                    binary: node.binary.clone(),
                    pid: node
                        .client
                        .and_then(|c| self.clients.get(&c).copied())
                        .or(node.pid),
                    media_name: node.media_name.clone(),
                    rate: node.rate,
                    channels: node.channels,
                    format: node.format.clone(),
                    volume: node.volume,
                    muted: node.muted,
                    volume_db: node.reported_level(),
                    sink: sink_node.and_then(|n| self.sink_choice(n)),
                    sink_node,
                    running: node.running,
                }
            })
            .collect();
        streams.sort_by_key(|s| s.node);

        Facts {
            streams,
            sinks,
            default_sink: self.default_sink.clone(),
            default_configured_sink: self.configured_sink.clone(),
            normal_output: self.normal_output(),
        }
    }

    /// Description of the default sink when it is someone else's.
    fn normal_output(&self) -> Option<String> {
        let name = self.default_sink.as_deref()?;
        if name == self.opts.dsp_sink_name || name == self.opts.direct_sink_name {
            return None;
        }
        self.other_sinks
            .values()
            .find(|(sink, _)| sink == name)
            .map(|(sink, description)| description.clone().unwrap_or_else(|| sink.clone()))
    }

    pub(super) fn sink_choice(&self, node: u32) -> Option<SinkChoice> {
        self.nodes.get(&node).and_then(|n| n.choice)
    }

    pub(super) fn publish(&mut self) {
        let facts = self.build_facts();
        if facts != self.published {
            self.published = facts.clone();
            if let Ok(mut shared) = self.shared.facts.lock() {
                *shared = facts.clone();
            }
            self.shared.generation.fetch_add(1, Ordering::Relaxed);
        }
        self.apply_rules(&facts);
    }
}

pub(super) fn sink_name(choice: SinkChoice) -> &'static str {
    match choice {
        SinkChoice::Dsp => DSP_SINK_NAME,
        SinkChoice::Direct => DIRECT_SINK_NAME,
        SinkChoice::Default => "the default sink",
    }
}
