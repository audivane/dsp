//! The graph watcher where there is neither PipeWire nor Windows audio
//! sessions. [`GraphWatcher::spawn`] fails, so the control plane runs
//! without a graph: no routing, no stream list, no stream volumes. The
//! value types are the same as on Linux.

mod facts;

pub use facts::{DIRECT_SINK_NAME, DSP_SINK_NAME, Facts, GraphOptions, SinkFact, StreamFact};

use crate::control::volume_guard::VolumeEventLog;
use audivane_protocol::ipc::{AppRule, RpcError, SinkChoice, StreamVolume, VolumeGuard};
use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::Arc;

/// What the control plane's messages call the graph and its watcher.
pub const GRAPH_NAME: &str = "audio graph";
pub const WATCHER_NAME: &str = "audio graph watcher";

/// No session default to restore without a graph.
pub fn default_restore_path() -> Option<PathBuf> {
    None
}

/// Never constructed: [`GraphWatcher::spawn`] always fails here.
pub struct GraphWatcher {
    never: Infallible,
}

impl GraphWatcher {
    pub fn spawn(_opts: GraphOptions) -> anyhow::Result<Arc<Self>> {
        anyhow::bail!("there is no audio graph to watch on this platform yet")
    }

    pub fn facts(&self) -> Facts {
        match self.never {}
    }

    pub fn generation(&self) -> u64 {
        match self.never {}
    }

    pub fn is_running(&self) -> bool {
        match self.never {}
    }

    pub fn has_metadata(&self) -> bool {
        match self.never {}
    }

    pub fn app_routing_unavailable(&self) -> Option<String> {
        match self.never {}
    }

    pub fn default_routing_unavailable(&self) -> Option<String> {
        match self.never {}
    }

    pub fn set_system_default(&self, _enabled: bool) {
        match self.never {}
    }

    pub fn set_rules(&self, _rules: Vec<AppRule>) {
        match self.never {}
    }

    pub fn set_volume_guard(&self, _guard: VolumeGuard, _log: Arc<VolumeEventLog>) {
        match self.never {}
    }

    pub fn route_node(&self, _node: u32, _sink: SinkChoice) {
        match self.never {}
    }

    pub fn set_stream_volume(
        &self,
        _node: u32,
        _volume_db: Option<f64>,
        _muted: Option<bool>,
    ) -> Result<StreamVolume, RpcError> {
        match self.never {}
    }

    pub fn shutdown(&self) {
        match self.never {}
    }

    #[doc(hidden)]
    pub fn stop_without_restore(&self) {
        match self.never {}
    }
}
