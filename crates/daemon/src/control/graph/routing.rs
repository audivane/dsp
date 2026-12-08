//! Per-stream routing: which of our sinks a stream plays on, and the app
//! rules that move new ones there.

use super::publish::sink_name;
use super::*;

impl Graph {
    fn own_sink_name(&self, choice: SinkChoice) -> Option<&str> {
        match choice {
            SinkChoice::Dsp => Some(&self.opts.dsp_sink_name),
            SinkChoice::Direct => Some(&self.opts.direct_sink_name),
            SinkChoice::Default => None,
        }
    }

    /// Find one of our sink nodes by choice.
    fn own_sink(&self, choice: SinkChoice) -> Option<(u32, Option<u64>)> {
        let name = self.own_sink_name(choice)?;
        self.nodes.iter().find_map(|(id, node)| {
            (node.choice == Some(choice) && node.node_name.as_deref() == Some(name))
                .then_some((*id, node.serial))
        })
    }

    pub(super) fn apply_rules(&mut self, facts: &Facts) {
        if self.rules.is_empty() {
            return;
        }
        for stream in &facts.streams {
            if self.routed.contains(&stream.node) {
                continue;
            }
            let rule = self.rules.iter().find(|rule| {
                let want = rule.app.trim();
                [stream.app_name.as_deref(), stream.binary.as_deref()]
                    .into_iter()
                    .flatten()
                    .any(|value| value.eq_ignore_ascii_case(want))
            });
            let Some(rule) = rule else { continue };
            let sink = rule.sink;
            // A rule for a sink that is not registered (yet) must not pin the
            // stream anywhere: retry when the sink appears.
            if sink != SinkChoice::Default && self.own_sink(sink).is_none() {
                continue;
            }
            self.route(stream.node, sink);
            self.rule_routed.insert(stream.node);
        }
    }

    /// Clear the routing keys an app rule wrote, so a rule that is removed (or
    /// no longer matches) lets the stream fall back to its own target. The
    /// `target.*` metadata is written state: leaving it behind would keep the
    /// stream pinned forever.
    pub(super) fn undo_rules(&mut self) {
        let previous: Vec<u32> = self.rule_routed.drain().collect();
        for node in previous {
            if self.nodes.contains_key(&node) {
                self.route(node, SinkChoice::Default);
            }
        }
    }

    pub(super) fn route(&mut self, node: u32, sink: SinkChoice) {
        let Some(meta) = &self.meta else {
            log::debug!("cannot route node {node}: default metadata not available");
            return;
        };
        match self.own_sink(sink) {
            Some((sink_node, serial)) => {
                if let Some(serial) = serial {
                    log::debug!(
                        "routing stream {node} to {} (node {sink_node}, serial {serial})",
                        sink_name(sink)
                    );
                    meta.set_property(
                        node,
                        "target.object",
                        Some("Spa:Id"),
                        Some(&serial.to_string()),
                    );
                    meta.set_property(
                        node,
                        "target.node",
                        Some("Spa:Id"),
                        Some(&sink_node.to_string()),
                    );
                } else {
                    // Should not happen: PipeWire always sets object.serial.
                    log::warn!("sink {sink_node} has no object.serial; using target.node only");
                    meta.set_property(
                        node,
                        "target.node",
                        Some("Spa:Id"),
                        Some(&sink_node.to_string()),
                    );
                }
            }
            None => {
                // `Default`, or the requested sink is not registered: let
                // PipeWire pick by clearing our routing keys.
                log::debug!("unrouting stream {node} (target {sink:?})");
                meta.set_property(node, "target.object", None, None);
                meta.set_property(node, "target.node", None, None);
            }
        }
    }
}
