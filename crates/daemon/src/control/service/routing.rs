//! Stream routing and stream volumes.

use super::helpers::*;
use super::*;
use crate::control::graph::{GRAPH_NAME, WATCHER_NAME};

impl Service {
    /// `set_stream_volume`: one app stream's level and/or mute, through the
    /// graph watcher (which applies the stream cap and the guard).
    pub(super) fn set_stream_volume(
        &self,
        node: u32,
        volume_db: Option<f64>,
        muted: Option<bool>,
    ) -> Result<audivane_protocol::ipc::StreamVolume, RpcError> {
        if let Some(db) = volume_db {
            validate_stream_volume_db(db)
                .map_err(invalid_params)
                .inspect_err(|err| log::info!("set_stream_volume refused: {}", err.message))?;
        }
        let Some(graph) = &self.graph else {
            return Err(RpcError {
                code: RpcError::BAD_STATE,
                message: format!("the {GRAPH_NAME} is not available; cannot set stream volumes"),
            });
        };
        graph
            .set_stream_volume(node, volume_db, muted)
            .inspect_err(|err| {
                log::info!(
                    "set_stream_volume for stream {node} refused: {}",
                    err.message
                )
            })
    }

    // ------------------------------------------------------------ routing

    pub(super) fn route(
        &self,
        target: audivane_protocol::ipc::RouteTarget,
        sink: SinkChoice,
    ) -> Result<(), RpcError> {
        use audivane_protocol::ipc::RouteTarget;
        let Some(graph) = &self.graph else {
            return Err(RpcError {
                code: RpcError::BAD_STATE,
                message: format!("the {GRAPH_NAME} is not available; cannot route streams"),
            });
        };
        // A watcher whose PipeWire loop has stopped would accept the command
        // and drop it; report that instead of claiming the stream moved.
        if !graph.is_running() {
            return Err(RpcError {
                code: RpcError::BAD_STATE,
                message: format!("the {WATCHER_NAME} has stopped; cannot route streams"),
            });
        }
        if let Some(reason) = graph.app_routing_unavailable() {
            return Err(RpcError {
                code: RpcError::BAD_STATE,
                message: format!("streams cannot be routed one by one here: {reason}"),
            });
        }
        if !graph.has_metadata() {
            return Err(RpcError {
                code: RpcError::BAD_STATE,
                message: "the PipeWire `default` metadata is not available (is WirePlumber \
                          running?); cannot route streams"
                    .into(),
            });
        }
        let facts = graph.facts();
        if sink != SinkChoice::Default && facts.sink(sink).is_none() {
            return Err(RpcError {
                code: RpcError::BAD_STATE,
                message: format!(
                    "the {} sink is not registered (is the device released?)",
                    match sink {
                        SinkChoice::Dsp => "Audivane DSP",
                        SinkChoice::Direct => "Audivane Direct",
                        SinkChoice::Default => unreachable!(),
                    }
                ),
            });
        }
        match target {
            RouteTarget::Node(node) => {
                if !facts.streams.iter().any(|s| s.node == node) {
                    return Err(invalid_params(format!(
                        "no stream with node id {node} (see `avdsp ctl streams`)"
                    )));
                }
                graph.route_node(node, sink);
            }
            RouteTarget::App(app) => {
                let nodes: Vec<u32> = facts
                    .streams
                    .iter()
                    .filter(|stream| {
                        [stream.app_name.as_deref(), stream.binary.as_deref()]
                            .into_iter()
                            .flatten()
                            .any(|value| value.eq_ignore_ascii_case(app.trim()))
                    })
                    .map(|stream| stream.node)
                    .collect();
                if nodes.is_empty() {
                    return Err(invalid_params(format!(
                        "no playing streams for app {app:?} (see `avdsp ctl streams`)"
                    )));
                }
                for node in nodes {
                    graph.route_node(node, sink);
                }
            }
        }
        Ok(())
    }

    /// Convenience for tests and the daemon start-up path.
    pub fn refresh(&self) {
        let _mutation = self.lock_mutation();
        let cfg = self.config();
        self.apply_routing_locked(&cfg);
    }
}

/// A `set_stream_volume` level: `-120..=0` dB (a stream is never set
/// above 100 %).
pub(super) fn validate_stream_volume_db(db: f64) -> Result<(), String> {
    use audivane_protocol::ipc::{VOLUME_MAX_DB, VOLUME_MIN_DB};
    if db.is_finite() && (VOLUME_MIN_DB..=VOLUME_MAX_DB).contains(&db) {
        Ok(())
    } else {
        Err(format!(
            "volume_db must be between {VOLUME_MIN_DB} and {VOLUME_MAX_DB} dB (got {db})"
        ))
    }
}
