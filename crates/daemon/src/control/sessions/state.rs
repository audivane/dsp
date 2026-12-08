//! The watcher thread's state: what Windows showed on the last look, the
//! facts built from it, and the routing and volume decisions.

use super::backend::{Defaults, EndpointInfo, ROLES, SessionBackend, SessionInfo};
use super::journal::{self, AppJournal, AppRoute, DefaultSnapshot};
use super::watcher::{Command, SessionOptions, Shared};
use crate::control::graph::{Facts, SinkFact, StreamFact};
use crate::control::stream_level::{
    SettledLog, guarded_channels, guarded_level_db, level_for_guard, plan_stream_volume, played_db,
    report_db,
};
use crate::control::volume_guard::{StreamGuards, StreamWrite, VolumeEventLog};
use audivane_protocol::ipc::{
    AppRule, BlockReason, GuardMode, RpcError, SinkChoice, StreamVolume, VOLUME_MIN_DB,
    VolumeGuard, VolumeSource,
};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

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

    // ------------------------------------------------------------ default

    /// Give back a default a previous run took and never returned. Once,
    /// on the first look.
    fn recover_defaults(&mut self) {
        let Some(snapshot) = self.recovery.take() else {
            return;
        };
        if self.backend.default_routing().is_err() {
            return;
        }
        log::info!("checking the default output left by an earlier run");
        let ok = self.give_back(&snapshot);
        if ok && let Some(path) = &self.opts.restore_path {
            journal::remove(path);
        }
    }

    fn reconcile_default(&mut self) {
        let dsp = self.endpoint_id(SinkChoice::Dsp);
        match (self.want_default, dsp) {
            (true, Some(dsp)) => {
                if let Err(reason) = self.backend.default_routing() {
                    self.warn_once("default-routing", || {
                        format!("system-wide routing is not available: {reason}")
                    });
                    return;
                }
                self.take_default(&dsp);
            }
            (true, None) if self.prev_defaults.is_some() => {
                log::info!("system-wide routing: Audivane DSP is gone; giving the default back");
                self.restore_defaults();
            }
            (false, _) => self.restore_defaults(),
            (true, None) => {}
        }
    }

    fn take_default(&mut self, dsp: &str) {
        if self.prev_defaults.is_none() {
            let snapshot = DefaultSnapshot::taken(&self.defaults, dsp);
            // Saved before anything changes: a crash from here on is
            // repaired on the next start.
            if let Some(path) = &self.opts.restore_path
                && let Err(err) = journal::save(path, &snapshot)
            {
                log::warn!(
                    "cannot save the previous default output to {}: {err} (a crash will not \
                     be repaired)",
                    path.display()
                );
            }
            log::info!(
                "system-wide routing: default output -> {} (was {})",
                self.endpoint_name(dsp),
                snapshot
                    .console
                    .as_deref()
                    .map(|id| self.endpoint_name(id))
                    .unwrap_or_else(|| "none".into())
            );
            self.prev_defaults = Some(snapshot);
        }
        for role in ROLES {
            if self
                .defaults
                .get(role)
                .is_some_and(|id| id.eq_ignore_ascii_case(dsp))
            {
                continue;
            }
            let key = format!("set-default-{role:?}");
            match self.backend.set_default(role, dsp) {
                Ok(()) => {
                    self.defaults.set(role, Some(dsp.to_string()));
                    self.cleared(&key);
                }
                Err(err) => self.warn_once(&key, || {
                    format!("cannot make Audivane DSP the default {role:?} output: {err}")
                }),
            }
        }
    }

    fn restore_defaults(&mut self) {
        let Some(snapshot) = self.prev_defaults.take() else {
            return;
        };
        let ok = self.give_back(&snapshot);
        if let Some(path) = &self.opts.restore_path {
            if ok {
                journal::remove(path);
            } else {
                log::warn!(
                    "the previous default output was not fully given back; {} stays for the \
                     next start",
                    path.display()
                );
            }
        }
    }

    /// Put each role back to what `snapshot` had, while it still points at
    /// an endpoint we wrote. False when a write failed.
    fn give_back(&mut self, snapshot: &DefaultSnapshot) -> bool {
        // As Windows has it now, not as the last look saw it: a default the
        // user picked a moment ago must not be overwritten.
        self.defaults = self.backend.defaults();
        let mut ok = true;
        for role in ROLES {
            let now = self.defaults.get(role).map(str::to_string);
            if !snapshot.wrote(now.as_deref()) {
                log::info!(
                    "leaving the default {role:?} output alone (now {}, not ours)",
                    now.as_deref()
                        .map(|id| self.endpoint_name(id))
                        .unwrap_or_else(|| "none".into())
                );
                continue;
            }
            let Some(previous) = snapshot.previous(role).map(str::to_string) else {
                log::info!("there was no default {role:?} output before; leaving it to Windows");
                continue;
            };
            if snapshot.wrote(Some(&previous)) {
                continue;
            }
            if !self
                .endpoints
                .iter()
                .any(|e| e.id.eq_ignore_ascii_case(&previous))
            {
                log::info!(
                    "the previous default {role:?} output ({previous}) is not connected; \
                     leaving the choice to Windows"
                );
                continue;
            }
            match self.backend.set_default(role, &previous) {
                Ok(()) => {
                    log::info!(
                        "default {role:?} output given back to {}",
                        self.endpoint_name(&previous)
                    );
                    self.defaults.set(role, Some(previous));
                }
                Err(err) => {
                    log::warn!("cannot give the default {role:?} output back: {err}");
                    ok = false;
                }
            }
        }
        ok
    }

    // ------------------------------------------------------------ app routes

    /// Bring every running app's persisted endpoint in line with the rules
    /// and explicit routes; `all_off` gives every one back (shutdown).
    fn reconcile_apps(&mut self, all_off: bool) {
        if self.backend.app_routing().is_err() {
            return;
        }
        let mut seen = HashSet::new();
        for stream in self.streams() {
            if !seen.insert(stream.exe_key.clone()) {
                continue;
            }
            let want = if all_off { None } else { self.desired(&stream) };
            self.apply_app(&stream, want);
        }
    }

    /// The endpoint an app should be persisted to, if any.
    fn desired(&self, stream: &Stream) -> Option<String> {
        let choice = self.explicit.get(&stream.exe_key).copied().or_else(|| {
            self.rules
                .iter()
                .find(|rule| {
                    rule_matches(
                        &rule.app,
                        [stream.display_name.as_deref(), stream.binary.as_deref()],
                    )
                })
                .map(|rule| rule.sink)
        })?;
        // A route to an endpoint that is not there must not pin the app
        // anywhere: it is routed again when the endpoint appears.
        self.endpoint_id(choice)
    }

    fn apply_app(&mut self, stream: &Stream, want: Option<String>) {
        let key = stream.exe_key.clone();
        let exe = stream.exe.clone().unwrap_or_else(|| stream.label());
        let entry = self.apps.apps.get(&key).cloned();
        let warn_key = format!("app-route-{key}");
        match (want, entry) {
            (Some(id), entry) => {
                if entry
                    .as_ref()
                    .is_some_and(|e| e.written.eq_ignore_ascii_case(&id))
                {
                    return;
                }
                let previous = match entry {
                    Some(e) => e.previous,
                    None => match self.backend.app_endpoint(stream.pid) {
                        Ok(previous) => previous,
                        Err(err) => {
                            self.warn_once(&warn_key, || {
                                format!("cannot read the output of {exe}: {err}")
                            });
                            return;
                        }
                    },
                };
                // Journaled before the write: a crash after it is repaired.
                let route = AppRoute {
                    exe: exe.clone(),
                    previous,
                    written: id.clone(),
                };
                self.apps.apps.insert(key.clone(), route);
                self.save_apps();
                match self.backend.set_app_endpoint(stream.pid, Some(&id)) {
                    Ok(()) => {
                        log::info!("routing {} to {}", stream.label(), self.endpoint_name(&id));
                        self.cleared(&warn_key);
                    }
                    Err(err) => {
                        let target = self.endpoint_name(&id);
                        self.warn_once(&warn_key, || {
                            format!("cannot route {} to {target}: {err}", stream.label())
                        });
                        self.apps.apps.remove(&key);
                        self.save_apps();
                    }
                }
            }
            (None, Some(route)) => {
                match self.backend.app_endpoint(stream.pid) {
                    Ok(now)
                        if now
                            .as_deref()
                            .is_some_and(|n| n.eq_ignore_ascii_case(&route.written)) =>
                    {
                        match self
                            .backend
                            .set_app_endpoint(stream.pid, route.previous.as_deref())
                        {
                            Ok(()) => log::info!(
                                "{} goes back to {}",
                                stream.label(),
                                route
                                    .previous
                                    .as_deref()
                                    .map(|id| self.endpoint_name(id))
                                    .unwrap_or_else(|| "the default output".into())
                            ),
                            Err(err) => {
                                self.warn_once(&warn_key, || {
                                    format!("cannot give {} its output back: {err}", stream.label())
                                });
                                return;
                            }
                        }
                    }
                    Ok(_) => log::info!(
                        "leaving the output of {} alone: it was changed since we set it",
                        stream.label()
                    ),
                    Err(err) => {
                        self.warn_once(&warn_key, || {
                            format!("cannot read the output of {exe}: {err}")
                        });
                        return;
                    }
                }
                self.cleared(&warn_key);
                self.apps.apps.remove(&key);
                self.save_apps();
            }
            (None, None) => {}
        }
    }

    fn save_apps(&self) {
        let Some(path) = &self.opts.apps_path else {
            return;
        };
        let result = if self.apps.apps.is_empty() {
            journal::remove(path);
            Ok(())
        } else {
            journal::save(path, &self.apps)
        };
        if let Err(err) = result {
            log::warn!(
                "cannot save the app routes to {}: {err} (a crash will not be repaired)",
                path.display()
            );
        }
    }

    // ------------------------------------------------------------ volumes

    fn set_stream_volume(
        &mut self,
        node: u32,
        volume_db: Option<f64>,
        muted: Option<bool>,
    ) -> Result<StreamVolume, RpcError> {
        let Some(stream) = self.streams().into_iter().find(|s| s.node == node) else {
            return Err(RpcError {
                code: RpcError::INVALID_PARAMS,
                message: format!("no stream with node id {node} (see `avdsp ctl streams`)"),
            });
        };
        if self.choice_of(&stream.endpoint).is_none() {
            return Err(RpcError {
                code: RpcError::BAD_STATE,
                message: format!(
                    "stream {node} ({}) is not playing on an Audivane output; only streams on \
                     Audivane DSP or Audivane Direct can be set here (move it with `avdsp ctl \
                     route`)",
                    stream.label()
                ),
            });
        }
        let guard = self.volume_guard;
        let level = stream.level.map(|l| [l]);
        let plan = plan_stream_volume(
            &guard,
            node,
            level.as_ref().map(|l| &l[..]),
            None,
            stream.muted,
            volume_db,
            muted,
        )?;
        if plan.channels.is_none() && plan.mute.is_none() {
            return Ok(plan.reply);
        }
        let new_level = plan.channels.as_ref().and_then(|c| c.first().copied());
        self.write_sessions(&stream, new_level, plan.mute)
            .map_err(|err| RpcError {
                code: RpcError::IO,
                message: format!("cannot set the volume of stream {node}: {err}"),
            })?;
        let now = Instant::now();
        if volume_db.is_some() {
            let appeared = self.appeared.get(&node).copied().unwrap_or(now);
            self.stream_guards
                .adopt(&guard, node, plan.applied_db, appeared, now);
            if let (Some(requested), Some(log)) = (plan.capped_from, &self.volume_log) {
                log.record(
                    VolumeSource::Stream {
                        node,
                        app: stream.app().map(str::to_string),
                    },
                    requested,
                    plan.applied_db,
                    BlockReason::Capped,
                );
            }
        }
        let line = format!(
            "stream {node} ({}): set to {:.2} dB{}",
            stream.label(),
            plan.reply.volume_db,
            match plan.mute {
                Some(true) => ", muted",
                Some(false) => ", unmuted",
                None => "",
            }
        );
        log::debug!("{line}");
        self.stream_log.note(node, line, now);
        self.publish();
        Ok(plan.reply)
    }

    /// Set every session of `stream` on its endpoint, and keep the facts in
    /// step without waiting for the notification.
    fn write_sessions(
        &mut self,
        stream: &Stream,
        level: Option<f32>,
        muted: Option<bool>,
    ) -> Result<(), String> {
        for key in &stream.keys {
            self.backend.set_session_volume(key, level, muted)?;
            if let Some(session) = self.sessions.iter_mut().find(|s| &s.key == key) {
                if let Some(level) = level {
                    session.volume = Some(level);
                }
                if let Some(muted) = muted {
                    session.muted = muted;
                }
            }
        }
        Ok(())
    }

    pub(super) fn guarding(&self) -> bool {
        self.volume_guard.mode != GuardMode::Off
    }

    /// Streams on our endpoints with a known level: (stream, guard input).
    fn guarded(&self) -> Vec<(Stream, f64)> {
        self.streams()
            .into_iter()
            .filter(|s| self.choice_of(&s.endpoint).is_some())
            .filter_map(|s| {
                let level = guarded_level_db(&[s.level?], None);
                let db = level_for_guard(self.stream_guards.knows(s.node), level)?;
                Some((s, db))
            })
            .collect()
    }

    fn guard_streams(&mut self) {
        if !self.guarding() {
            return;
        }
        let guard = self.volume_guard;
        let now = Instant::now();
        for (stream, db) in self.guarded() {
            let appeared = self.appeared.get(&stream.node).copied().unwrap_or(now);
            if let Some(write) = self
                .stream_guards
                .observe(&guard, stream.node, db, appeared, now)
            {
                self.write_stream_volume(write);
            }
        }
    }

    fn seed_guards(&mut self) {
        if !self.guarding() {
            return;
        }
        let guard = self.volume_guard;
        let now = Instant::now();
        for (stream, db) in self.guarded() {
            let appeared = self.appeared.get(&stream.node).copied().unwrap_or(now);
            if let Some(write) = self
                .stream_guards
                .seed(&guard, stream.node, db, appeared, now)
            {
                self.write_stream_volume(write);
            }
        }
    }

    pub(super) fn guard_tick(&mut self) {
        for line in self.stream_log.due(Instant::now()) {
            log::info!("{line}");
        }
        if !self.guarding() {
            return;
        }
        let guard = self.volume_guard;
        for write in self.stream_guards.tick(&guard, Instant::now()) {
            self.write_stream_volume(write);
        }
    }

    fn write_stream_volume(&mut self, write: StreamWrite) {
        let Some(stream) = self.streams().into_iter().find(|s| s.node == write.node) else {
            return;
        };
        let Some(level) = stream.level else {
            return;
        };
        let scaled = guarded_channels(&[level], None, write.volume_db);
        let Some(&new_level) = scaled.first() else {
            return;
        };
        if let Err(err) = self.write_sessions(&stream, Some(new_level), None) {
            log::warn!("cannot hold the volume of stream {}: {err}", write.node);
            return;
        }
        let played = played_db(&scaled, None).unwrap_or(VOLUME_MIN_DB);
        self.stream_guards.wrote(write.node, played, Instant::now());
        if let (Some(reason), Some(log)) = (write.reason, &self.volume_log) {
            log.record(
                VolumeSource::Stream {
                    node: write.node,
                    app: stream.app().map(str::to_string),
                },
                write.requested_db,
                write.volume_db,
                reason,
            );
        }
        self.publish();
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
