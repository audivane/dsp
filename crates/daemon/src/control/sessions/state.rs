//! The watcher thread's state: what Windows showed on the last look, the
//! facts built from it, and the routing and volume decisions.

use super::backend::{Defaults, EndpointInfo, SessionBackend, SessionInfo};
use super::journal::{self, AppJournal, DefaultSnapshot};
use super::shared_format::SharedFormats;
use super::watcher::{Command, SessionOptions, Shared};
use crate::control::graph::{Facts, SinkFact, StreamFact};
use crate::control::stream_level::{SettledLog, played_db, report_db};
use crate::control::volume_guard::{StreamGuards, VolumeEventLog};
use audivane_protocol::ipc::{AppRule, SinkChoice, VolumeGuard};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

mod app_routes;
mod defaults;
mod stream_volume;

/// Node ids of our endpoints in the facts; streams count up from
/// [`FIRST_STREAM_NODE`].
const DSP_NODE: u32 = 1;
const DIRECT_NODE: u32 = 2;
const FIRST_STREAM_NODE: u32 = 100;

/// One process's audio: its sessions grouped, with the one that tells
/// where it plays.
#[derive(Clone, Debug)]
pub(super) struct Stream {
    pub(super) node: u32,
    pub(super) pid: u32,
    /// The lowercased executable path (`pid:<n>` when unknown): what
    /// Windows persists an app's endpoint by.
    pub(super) exe_key: String,
    pub(super) exe: Option<String>,
    pub(super) display_name: Option<String>,
    /// The executable's file name without `.exe`.
    pub(super) binary: Option<String>,
    /// The endpoint the primary session is on.
    pub(super) endpoint: String,
    /// The sessions on that endpoint (what a volume change sets).
    pub(super) keys: Vec<String>,
    /// Loudest of those sessions.
    pub(super) level: Option<f32>,
    /// All of them muted.
    pub(super) muted: bool,
    pub(super) active: bool,
}

impl Stream {
    fn app(&self) -> Option<&str> {
        self.display_name.as_deref().or(self.binary.as_deref())
    }

    /// The app's name for messages.
    fn label(&self) -> String {
        self.app().unwrap_or("unknown app").to_string()
    }
}

pub(super) struct State<B: SessionBackend> {
    backend: B,
    opts: SessionOptions,
    shared: Arc<Shared>,
    endpoints: Vec<EndpointInfo>,
    sessions: Vec<SessionInfo>,
    defaults: Defaults,
    /// pid -> stream node id.
    ids: HashMap<u32, u32>,
    next_id: u32,
    /// node -> when it was first seen (the guard's settle window).
    appeared: HashMap<u32, Instant>,
    /// session key -> last look that saw it active.
    last_active: HashMap<String, Instant>,
    rules: Vec<AppRule>,
    /// Apps routed by hand (`route_node`), by executable key. They win
    /// over the rules until the rules or the mode change.
    explicit: HashMap<String, SinkChoice>,
    want_default: bool,
    /// The defaults before takeover, while system mode holds them.
    prev_defaults: Option<DefaultSnapshot>,
    /// A snapshot a previous run left behind, applied on the first look.
    recovery: Option<DefaultSnapshot>,
    apps: AppJournal,
    shared_formats: SharedFormats,
    /// Problems already logged (each is logged once until it clears).
    warned: HashSet<String>,
    volume_guard: VolumeGuard,
    volume_log: Option<Arc<VolumeEventLog>>,
    stream_guards: StreamGuards,
    stream_log: SettledLog,
    published: Facts,
}

impl<B: SessionBackend> State<B> {
    pub(super) fn new(backend: B, opts: SessionOptions, shared: Arc<Shared>) -> Self {
        let recovery = opts
            .restore_path
            .as_deref()
            .and_then(journal::load::<DefaultSnapshot>);
        let apps = opts
            .apps_path
            .as_deref()
            .and_then(journal::load::<AppJournal>)
            .unwrap_or_default();
        if !apps.apps.is_empty() {
            log::info!(
                "{} app route(s) from an earlier run to check: {}",
                apps.apps.len(),
                apps.apps
                    .values()
                    .map(|a| a.exe.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        let shared_formats = SharedFormats::new(opts.shared_format_path.clone());
        Self {
            backend,
            want_default: opts.system_default,
            rules: opts.rules.clone(),
            opts,
            shared,
            endpoints: Vec::new(),
            sessions: Vec::new(),
            defaults: Defaults::default(),
            ids: HashMap::new(),
            next_id: FIRST_STREAM_NODE,
            appeared: HashMap::new(),
            last_active: HashMap::new(),
            explicit: HashMap::new(),
            prev_defaults: None,
            recovery,
            apps,
            shared_formats,
            warned: HashSet::new(),
            volume_guard: VolumeGuard::default(),
            volume_log: None,
            stream_guards: StreamGuards::default(),
            stream_log: SettledLog::default(),
            published: Facts::default(),
        }
    }

    // ------------------------------------------------------------ looking

    /// Read everything again, then bring routing and the facts in line.
    pub(super) fn rescan(&mut self) {
        self.endpoints = self.backend.endpoints();
        let (rate, revision) = *self
            .shared
            .shared_rate
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(rate) = rate {
            let endpoints = [SinkChoice::Dsp, SinkChoice::Direct].map(|sink| {
                self.endpoint(sink)
                    .filter(|ep| ep.audivane == Some(sink))
                    .cloned()
            });
            self.shared_formats.reconcile(
                rate,
                revision,
                endpoints.each_ref().map(Option::as_ref),
                &mut self.backend,
            );
        }
        self.sessions = self
            .backend
            .sessions()
            .into_iter()
            .filter(|s| !s.system && s.pid != 0)
            .collect();
        self.defaults = self.backend.defaults();
        let now = Instant::now();
        for session in &self.sessions {
            if session.active {
                self.last_active.insert(session.key.clone(), now);
            }
        }
        let keys: HashSet<&str> = self.sessions.iter().map(|s| s.key.as_str()).collect();
        self.last_active
            .retain(|key, _| keys.contains(key.as_str()));
        self.assign_ids(now);
        self.reconcile();
    }

    fn assign_ids(&mut self, now: Instant) {
        let pids: HashSet<u32> = self.sessions.iter().map(|s| s.pid).collect();
        let gone: Vec<(u32, u32)> = self
            .ids
            .iter()
            .filter(|(pid, _)| !pids.contains(pid))
            .map(|(pid, node)| (*pid, *node))
            .collect();
        for (pid, node) in gone {
            self.ids.remove(&pid);
            self.appeared.remove(&node);
            self.stream_guards.remove(node);
        }
        let mut new: Vec<u32> = pids
            .into_iter()
            .filter(|pid| !self.ids.contains_key(pid))
            .collect();
        new.sort_unstable();
        for pid in new {
            let node = self.next_id;
            self.next_id = self.next_id.wrapping_add(1).max(FIRST_STREAM_NODE);
            self.ids.insert(pid, node);
            self.appeared.insert(node, now);
        }
    }

    fn reconcile(&mut self) {
        self.recover_defaults();
        self.reconcile_default();
        self.reconcile_apps(false);
        self.publish();
        self.guard_streams();
    }

    /// Our endpoint for `choice`, when it is there.
    fn endpoint(&self, choice: SinkChoice) -> Option<&EndpointInfo> {
        use super::backend::EndpointMatch;
        let (spec, exclude) = match choice {
            SinkChoice::Dsp => (&self.opts.dsp, None),
            SinkChoice::Direct => (&self.opts.direct, self.endpoint(SinkChoice::Dsp)),
            SinkChoice::Default => return None,
        };
        let mut found = self
            .endpoints
            .iter()
            .filter(|ep| spec.matches(ep) && exclude.is_none_or(|other| ep.id != other.id));
        let endpoint = found.next()?;
        if matches!(spec, EndpointMatch::Audivane(_)) && found.next().is_some() {
            return None;
        }
        Some(endpoint)
    }

    fn endpoint_id(&self, choice: SinkChoice) -> Option<String> {
        self.endpoint(choice).map(|e| e.id.clone())
    }

    /// Which of ours an endpoint id is.
    fn choice_of(&self, endpoint: &str) -> Option<SinkChoice> {
        [SinkChoice::Dsp, SinkChoice::Direct]
            .into_iter()
            .find(|c| self.endpoint(*c).is_some_and(|e| e.id == endpoint))
    }

    fn endpoint_name(&self, id: &str) -> String {
        self.endpoints
            .iter()
            .find(|e| e.id.eq_ignore_ascii_case(id))
            .map(|e| e.name.clone())
            .unwrap_or_else(|| id.to_string())
    }

    /// The processes with sessions, one stream each, by node.
    pub(super) fn streams(&self) -> Vec<Stream> {
        let mut by_pid: HashMap<u32, Vec<&SessionInfo>> = HashMap::new();
        for session in &self.sessions {
            by_pid.entry(session.pid).or_default().push(session);
        }
        let mut streams: Vec<Stream> = by_pid
            .into_iter()
            .filter_map(|(pid, sessions)| {
                let node = *self.ids.get(&pid)?;
                let primary = sessions.iter().copied().max_by(|a, b| {
                    let rank = |s: &SessionInfo| {
                        (
                            s.active,
                            self.last_active.get(&s.key).copied(),
                            self.choice_of(&s.endpoint).is_some(),
                        )
                    };
                    rank(a).cmp(&rank(b)).then_with(|| b.key.cmp(&a.key))
                })?;
                let on: Vec<&SessionInfo> = sessions
                    .iter()
                    .copied()
                    .filter(|s| s.endpoint == primary.endpoint)
                    .collect();
                let exe = sessions.iter().find_map(|s| s.exe.clone());
                Some(Stream {
                    node,
                    pid,
                    exe_key: exe
                        .as_deref()
                        .map(str::to_lowercase)
                        .unwrap_or_else(|| format!("pid:{pid}")),
                    binary: exe.as_deref().and_then(binary_name),
                    exe,
                    display_name: sessions
                        .iter()
                        .find_map(|s| s.display_name.as_deref().and_then(plain_name)),
                    endpoint: primary.endpoint.clone(),
                    keys: on.iter().map(|s| s.key.clone()).collect(),
                    level: on.iter().filter_map(|s| s.volume).reduce(f32::max),
                    muted: on.iter().all(|s| s.muted),
                    active: sessions.iter().any(|s| s.active),
                })
            })
            .collect();
        streams.sort_by_key(|s| s.node);
        streams
    }

    pub(super) fn build_facts(&self) -> Facts {
        let sinks = [
            (SinkChoice::Dsp, DSP_NODE),
            (SinkChoice::Direct, DIRECT_NODE),
        ]
        .into_iter()
        .filter_map(|(choice, node)| {
            let e = self.endpoint(choice)?;
            Some(SinkFact {
                choice,
                node,
                serial: None,
                name: e.name.clone(),
                channels: e.channels,
                volume: e.volume,
                muted: e.muted,
            })
        })
        .collect();
        let streams = self
            .streams()
            .into_iter()
            .map(|s| {
                let sink = self.choice_of(&s.endpoint);
                let endpoint = self.endpoints.iter().find(|e| e.id == s.endpoint);
                StreamFact {
                    node: s.node,
                    app_name: s.app().map(str::to_string),
                    binary: s.binary.clone(),
                    pid: Some(s.pid),
                    media_name: None,
                    rate: endpoint.and_then(|e| e.rate),
                    channels: endpoint.and_then(|e| e.channels),
                    format: endpoint.and_then(|e| e.format.clone()),
                    volume: s.level.map(f64::from),
                    muted: s.muted,
                    volume_db: s.level.and_then(|l| played_db(&[l], None)).map(report_db),
                    sink,
                    sink_node: sink.map(|c| match c {
                        SinkChoice::Direct => DIRECT_NODE,
                        _ => DSP_NODE,
                    }),
                    running: s.active,
                }
            })
            .collect();
        let default = self.defaults.console.clone();
        let normal_output = default
            .as_deref()
            .filter(|id| self.choice_of(id).is_none())
            .and_then(|id| self.endpoints.iter().find(|e| e.id == id))
            .map(|e| e.name.clone());
        Facts {
            windows_shared_format: self.shared_formats.status.clone(),
            streams,
            sinks,
            default_audivane: default
                .as_deref()
                .and_then(|id| self.endpoints.iter().find(|ep| ep.id == id))
                .is_some_and(|ep| ep.audivane.is_some()),
            default_sink: default,
            default_configured_sink: None,
            normal_output,
        }
    }

    fn publish(&mut self) {
        #[cfg(windows)]
        {
            let dsp = self.endpoint_id(SinkChoice::Dsp);
            let direct = self.endpoint_id(SinkChoice::Direct);
            if let Ok(mut candidates) = self.shared.pause_candidates.lock() {
                *candidates = self
                    .sessions
                    .iter()
                    .filter(|s| {
                        s.active
                            && !s.system
                            && [dsp.as_deref(), direct.as_deref()]
                                .contains(&Some(s.endpoint.as_str()))
                    })
                    .map(|s| crate::control::players::StreamOwner {
                        pid: Some(s.pid).filter(|pid| *pid != 0),
                        app_id: s.app_id.clone(),
                        package_family: s.package_family.clone(),
                        names: s
                            .exe
                            .iter()
                            .map(|exe| crate::control::media_session::player_name(exe))
                            .chain(s.display_name.iter().cloned())
                            .collect(),
                    })
                    .collect();
            }
        }
        let facts = self.build_facts();
        if facts != self.published {
            self.published = facts.clone();
            if let Ok(mut shared) = self.shared.facts.lock() {
                *shared = facts;
            }
            self.shared.generation.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn warn_once(&mut self, key: &str, message: impl FnOnce() -> String) {
        if self.warned.insert(key.to_string()) {
            log::warn!("{}", message());
        }
    }

    fn cleared(&mut self, key: &str) {
        self.warned.remove(key);
    }

    // ------------------------------------------------------------ commands

    pub(super) fn handle(&mut self, command: Command) {
        match command {
            Command::SetSystemDefault(enabled) => {
                if enabled != self.want_default {
                    self.want_default = enabled;
                    // A mode change ends the hand-made routes of the old
                    // mode.
                    self.explicit.clear();
                    self.reconcile();
                }
            }
            Command::SetRules(rules) => {
                if rules != self.rules {
                    self.rules = rules;
                    self.explicit.clear();
                    self.reconcile();
                }
            }
            Command::RouteNode { node, sink } => {
                let Some(stream) = self.streams().into_iter().find(|s| s.node == node) else {
                    log::info!("cannot route stream {node}: it is gone");
                    return;
                };
                if sink == SinkChoice::Default {
                    self.explicit.remove(&stream.exe_key);
                } else {
                    self.explicit.insert(stream.exe_key.clone(), sink);
                }
                self.reconcile();
            }
            Command::SetVolumeGuard(guard, log) => {
                self.volume_log = Some(log);
                let mode_changed = guard.mode != self.volume_guard.mode;
                self.volume_guard = guard;
                if mode_changed {
                    self.stream_guards.engage(&guard);
                    self.seed_guards();
                }
            }
            Command::SetStreamVolume {
                node,
                volume_db,
                muted,
                reply,
                ticket,
            } => {
                if !ticket.claim() {
                    log::debug!("stream {node}: a timed-out set_stream_volume was dropped");
                    return;
                }
                let _ = reply.send(self.set_stream_volume(node, volume_db, muted));
            }
            Command::Rescan | Command::Quit | Command::QuitAbandon => {}
        }
    }

    /// Stop: give the default and every app route back.
    pub(super) fn quit(&mut self) {
        self.restore_defaults();
        self.reconcile_apps(true);
    }
}

/// The executable's file name without `.exe`, from a Windows path.
pub(super) fn binary_name(exe: &str) -> Option<String> {
    let file = exe.rsplit(['\\', '/']).next()?;
    let stem = match file.len().checked_sub(4) {
        Some(cut) if file.is_char_boundary(cut) && file[cut..].eq_ignore_ascii_case(".exe") => {
            &file[..cut]
        }
        _ => file,
    };
    (!stem.is_empty()).then(|| stem.to_string())
}

/// A session display name worth showing: not empty, not an unexpanded
/// resource reference (`@%SystemRoot%\...,-202`).
fn plain_name(name: &str) -> Option<String> {
    let name = name.trim();
    (!name.is_empty() && !name.starts_with('@')).then(|| name.to_string())
}

/// Whether an app rule names this app: its display name or executable,
/// case-insensitively, with or without `.exe`.
pub(super) fn rule_matches<'a>(
    rule: &str,
    names: impl IntoIterator<Item = Option<&'a str>>,
) -> bool {
    let want = rule.trim();
    let want = binary_name(want).unwrap_or_else(|| want.to_string());
    !want.is_empty()
        && names
            .into_iter()
            .flatten()
            .any(|name| name.eq_ignore_ascii_case(&want))
}
