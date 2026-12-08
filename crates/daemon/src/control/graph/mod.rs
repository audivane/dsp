//! PipeWire graph watcher and router.
//!
//! Runs a private PipeWire main loop on its own thread and keeps a small,
//! lock-protected snapshot of what matters to the control plane:
//!
//! - the `Stream/Output/Audio` nodes (app name, binary, media name, negotiated
//!   format/rate/channels, software volume/mute),
//! - the sinks our two driver nodes are linked to (`node.name`
//!   `audivane_dsp` and `audivane_direct`),
//! - the session default sink from the `default` metadata.
//!
//! Routing:
//!
//! - `RoutingMode::System` makes "Audivane DSP" the default sink by writing
//!   `default.audio.sink` and `default.configured.audio.sink` in the `default`
//!   metadata (WirePlumber honours the latter). The previous default is
//!   remembered and restored when system mode is left or the daemon exits.
//! - `RoutingMode::Apps` moves individual streams by writing
//!   `target.object` (and `target.node`) on the stream's metadata subject.
//!   `SinkChoice::Default` clears both keys.
//! - App rules are applied to streams as they appear, and when they change.
//!
//! The modules:
//!
//! - `watcher`: the handle the control plane holds, and the loop thread it
//!   starts,
//! - `facts`: the snapshot published to the control plane and the options the
//!   watcher starts with (`publish` builds it),
//! - `snapshot`, `default`: the session default sink, taken, kept and given
//!   back,
//! - `routing`: per-stream routing and app rules,
//! - `commands`, `registry`, `node`, `pw_thread`: the watcher's own event
//!   plumbing,
//! - `guard`, `stream_volume`: stream volume levels.

mod commands;
mod default;
mod facts;
mod guard;
mod node;
mod publish;
mod pw_thread;
mod registry;
mod routing;
mod snapshot;
mod stream_volume;
mod watcher;

#[cfg(test)]
mod tests;

pub use facts::{DIRECT_SINK_NAME, DSP_SINK_NAME, Facts, GraphOptions, SinkFact, StreamFact};
pub use snapshot::default_restore_path;

/// What the control plane's messages call the graph and its watcher.
pub const GRAPH_NAME: &str = "PipeWire graph";
pub const WATCHER_NAME: &str = "PipeWire graph watcher";
pub use watcher::GraphWatcher;

use crate::control::volume_guard::{StreamGuards, StreamWrite, VolumeEventLog};
use audivane_protocol::ipc::{
    AppRule, BlockReason, GuardMode, RpcError, SinkChoice, StreamVolume, VOLUME_MIN_DB,
    VolumeGuard, VolumeSource,
};
use pipewire as pw;
use pw::metadata::Metadata;
use pw::node::Node;
use pw::proxy::ProxyT;
use pw::registry::GlobalObject;
use pw::spa;
use pw::spa::utils::dict::DictRef as SpaDictRef;
use serde::{Deserialize, Serialize};
use spa::param::ParamType;
use spa::param::audio::AudioInfoRaw;
use spa::pod::Pod;
use spa::utils::dict::DictRef;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::control::stream_level::SettledLog;
use snapshot::{DefaultSnapshot, RestoreJournalTracker};
use stream_volume::{Ticket, played_db, report_db};

/// How often the supervisor re-asserts the system default.
const DEFAULT_ASSERT_INTERVAL: Duration = Duration::from_millis(500);

/// Bounded wait during `Command::Quit` for PipeWire `core.sync` to confirm
/// default-sink restoration before disconnecting.
const RESTORE_SYNC_TIMEOUT: Duration = Duration::from_secs(2);

struct Shared {
    facts: Mutex<Facts>,
    generation: AtomicU64,
    want_default: AtomicBool,
    default_name: Mutex<String>,
    /// The `default` metadata global is bound and writable.
    meta_ready: AtomicBool,
    quit: AtomicBool,
    connected: AtomicBool,
    connection: Mutex<Connection>,
    wake: Condvar,
}

struct Connection {
    sender: Option<pw::channel::Sender<Command>>,
    rules: Vec<AppRule>,
    guard: Option<(VolumeGuard, Arc<VolumeEventLog>)>,
}

impl Shared {
    fn on_core_error(&self, id: u32) -> bool {
        if id != pw::core::PW_ID_CORE {
            return false;
        }
        self.connected.store(false, Ordering::Release);
        self.meta_ready.store(false, Ordering::Release);
        true
    }

    fn disconnect(&self) {
        self.connected.store(false, Ordering::Release);
        self.connection.lock().unwrap().sender = None;
        self.meta_ready.store(false, Ordering::Release);
        *self.facts.lock().unwrap() = Facts::default();
        self.generation.fetch_add(1, Ordering::Release);
    }
}

enum Command {
    SetSystemDefault(bool),
    AssertSystemDefault,
    SetRules(Vec<AppRule>),
    RouteNode {
        node: u32,
        sink: SinkChoice,
    },
    SetVolumeGuard(VolumeGuard, Arc<VolumeEventLog>),
    /// `set_stream_volume`; the answer goes to `reply`.
    SetStreamVolume {
        node: u32,
        volume_db: Option<f64>,
        muted: Option<bool>,
        reply: mpsc::Sender<Result<StreamVolume, RpcError>>,
        ticket: Arc<Ticket>,
    },
    /// Periodic: settle new streams, step guarded rises.
    GuardTick,
    Quit,
    /// Stop without restoring the default (test hook / crash simulation).
    QuitAbandon,
}

/// Per-node state cached from PipeWire events.
#[derive(Default)]
struct Tracked {
    node: Option<Node>,
    listener: Option<pw::node::NodeListener>,
    choice: Option<SinkChoice>,
    node_name: Option<String>,
    media_class: Option<String>,
    app_name: Option<String>,
    binary: Option<String>,
    pid: Option<u32>,
    /// `client.id`: the client the node belongs to.
    client: Option<u32>,
    media_name: Option<String>,
    rate: Option<u32>,
    channels: Option<u32>,
    format: Option<String>,
    volume: Option<f64>,
    /// When the node was first seen (the guard's settle window).
    appeared: Option<Instant>,
    /// Per-channel linear volumes, as last reported.
    channel_volumes: Option<Vec<f32>>,
    /// Master `volume` (linear), as last reported; what plays is
    /// `channel_volumes` times this.
    master_volume: Option<f32>,
    muted: bool,
    serial: Option<u64>,
    running: bool,
    /// PipeWire is removing the node (proxy removed, or an error state).
    gone: bool,
    proxy_listener: Option<pw::proxy::ProxyListener>,
}

impl Tracked {
    fn is_stream(&self) -> bool {
        self.media_class.as_deref() == Some("Stream/Output/Audio")
    }

    /// The level reported as `StreamFact::volume_db`: what plays, loudest
    /// channel times the master.
    fn reported_level(&self) -> Option<f64> {
        self.channel_volumes
            .as_deref()
            .and_then(|c| played_db(c, self.master_volume))
            .map(report_db)
    }

    /// Take a `Props` event (`volume`/`muted` as [`parse_props`](node::parse_props) reads
    /// them, the raw fields from `props`). True when what the facts show
    /// changed, the level that plays included: a change of the app's
    /// master alone moves it without touching the loudest channel.
    fn apply_props(
        &mut self,
        volume: Option<f64>,
        muted: bool,
        props: Option<audivane_io_pw::sink_volume::SinkProps>,
    ) -> bool {
        let before = (self.volume, self.muted, self.reported_level());
        if let Some(p) = props {
            if p.channel_volumes.is_some() {
                self.channel_volumes = p.channel_volumes;
            }
            if p.volume.is_some() {
                self.master_volume = p.volume;
            }
        }
        self.volume = volume;
        self.muted = muted;
        before != (self.volume, self.muted, self.reported_level())
    }
}

struct Graph {
    opts: GraphOptions,
    shared: Arc<Shared>,
    core: Option<pw::core::CoreRc>,
    nodes: HashMap<u32, Tracked>,
    /// link id -> (output node, input node)
    links: BTreeMap<u32, (u32, u32)>,
    /// client id -> the client's process (`pipewire.sec.pid`, which the
    /// server reads from the socket, else `application.process.id`).
    clients: HashMap<u32, u32>,
    /// Other `Audio/Sink` nodes: id -> (`node.name`, `node.description`).
    /// Only read from the registry globals; never bound.
    other_sinks: HashMap<u32, (String, Option<String>)>,
    meta_listener: Option<pw::metadata::MetadataListener>,
    meta: Option<Metadata>,
    /// Parsed `default.audio.sink`.
    default_sink: Option<String>,
    /// Raw `default.audio.sink` value, `None` when the key is absent.
    default_sink_raw: Option<String>,
    /// Parsed `default.configured.audio.sink`.
    configured_sink: Option<String>,
    /// Raw `default.configured.audio.sink` value.
    configured_sink_raw: Option<String>,
    /// True once the contents of the `default` metadata are known (so
    /// "nothing observed" can be trusted as "no keys set").
    defaults_known: bool,
    /// Sync issued after binding the current `default` metadata proxy.
    default_metadata_sync: Option<spa::utils::result::AsyncSeq>,
    rules: Vec<AppRule>,
    system_default: bool,
    /// What the default was before we took it over; kept until it is restored.
    prev_defaults: Option<DefaultSnapshot>,
    /// A restore file left behind by an earlier run, applied once the
    /// metadata contents are known.
    pending_recovery: Option<(PathBuf, DefaultSnapshot)>,
    /// Tracks async PipeWire `core.sync` barriers protecting the restore file.
    journal: RestoreJournalTracker<spa::utils::result::AsyncSeq>,
    /// Streams an app rule moved (so the rule can be undone).
    rule_routed: HashSet<u32>,
    /// Streams routed explicitly by the user (rules must not override them).
    routed: HashSet<u32>,
    published: Facts,
    volume_guard: VolumeGuard,
    volume_log: Option<Arc<VolumeEventLog>>,
    stream_guards: StreamGuards,
    stream_log: SettledLog,
}
