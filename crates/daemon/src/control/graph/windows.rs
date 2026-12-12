//! The graph watcher on Windows: audio sessions, the default endpoint and
//! per-app endpoints, through the session watcher in
//! [`crate::control::sessions`] and the COM backend in `win`.
//!
//! Audivane endpoints are matched by KS circuit. For tests, `AUDIVANE_DSP_ENDPOINT` and `AUDIVANE_DIRECT_ENDPOINT` name
//! other endpoints to treat as ours (an endpoint id or a piece of the
//! friendly name).

mod facts;
mod win;

pub use crate::control::sessions::SessionWatcher as GraphWatcher;
pub use facts::{DIRECT_SINK_NAME, DSP_SINK_NAME, Facts, GraphOptions, SinkFact, StreamFact};

use crate::control::sessions::{EndpointMatch, SessionOptions, SessionWatcher};
use audivane_protocol::ipc::SinkChoice;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// What the control plane's messages call the graph and its watcher.
pub const GRAPH_NAME: &str = "Windows audio session watcher";
pub const WATCHER_NAME: &str = crate::control::sessions::WATCHER_NAME;

/// Test override for the endpoint treated as Audivane DSP.
pub const DSP_ENDPOINT_ENV: &str = "AUDIVANE_DSP_ENDPOINT";
/// Test override for the endpoint treated as Audivane Direct.
pub const DIRECT_ENDPOINT_ENV: &str = "AUDIVANE_DIRECT_ENDPOINT";

/// A full look this often even without a notification.
const RESYNC: Duration = Duration::from_secs(5);

/// The default endpoints before system mode took them.
pub fn default_restore_path() -> Option<PathBuf> {
    audivane_platform::paths::runtime_dir().map(|d| d.join("default-endpoint-restore.json"))
}

/// The apps whose endpoint this daemon persisted.
fn apps_restore_path(default: Option<&PathBuf>) -> Option<PathBuf> {
    default.map(|p| p.with_file_name("app-routes-restore.json"))
}

/// How to recognise one of our endpoints: the sink name the options carry
/// (the Linux node name by default, which means the driver's friendly
/// name here), unless the environment names a stand-in.
fn endpoint_match(name: &str, default_node: &str, env: &str, sink: SinkChoice) -> EndpointMatch {
    if let Some(spec) = std::env::var(env).ok().filter(|s| !s.trim().is_empty()) {
        log::warn!("{env}: treating the endpoint matching {spec:?} as {sink:?} (test override)");
        return EndpointMatch::parse(&spec);
    }
    if name == default_node {
        EndpointMatch::Audivane(sink)
    } else {
        EndpointMatch::parse(name)
    }
}

impl SessionWatcher {
    /// Start watching sessions and routing. Fails when the Windows audio
    /// service cannot be reached; callers then run without a graph.
    pub fn spawn(opts: GraphOptions) -> anyhow::Result<Arc<Self>> {
        let session_opts = SessionOptions {
            dsp: endpoint_match(
                &opts.dsp_sink_name,
                DSP_SINK_NAME,
                DSP_ENDPOINT_ENV,
                SinkChoice::Dsp,
            ),
            direct: endpoint_match(
                &opts.direct_sink_name,
                DIRECT_SINK_NAME,
                DIRECT_ENDPOINT_ENV,
                SinkChoice::Direct,
            ),
            rules: opts.rules,
            shared_rate: Some(opts.shared_rate),
            shared_format_path: opts.shared_format_path,
            system_default: opts.system_default,
            apps_path: apps_restore_path(opts.restore_path.as_ref()),
            restore_path: opts.restore_path,
            resync: RESYNC,
        };
        Self::spawn_with(session_opts, win::ComBackend::new)
    }
}
