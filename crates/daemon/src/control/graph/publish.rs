//! Building the [`Facts`] snapshot from the registry and publishing it.

use super::*;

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
            windows_shared_format: None,
            streams,
            sinks,
            default_sink: self.default_sink.clone(),
            default_audivane: false,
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
