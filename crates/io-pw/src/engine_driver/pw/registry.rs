//! PipeWire registry: client/link tracking, rate arbitration and the
//! settings metadata writer.

use super::super::*;
use crate::clock::EventFd;
use crate::error::{PwError, Result};
use crate::metadata::{MetadataOp, MetadataTracker};
use crate::rate_arbiter::{FLAP_GRACE, RateArbiter, RateClient, RateInputs, Verdict};
use audivane_protocol::ipc::{EngineState, RatePolicy};
use pipewire as pw;
use pw::spa;
use spa::param::audio::{AudioFormat, AudioInfoRaw};
use spa::pod::Pod;
use spa::utils::result::AsyncSeq;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io::Cursor;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

/// The node name of the daemon's measurement carrier (`measure_play`): a
/// silent stream that only keeps the DSP sink running. It counts as a
/// running client but never takes part in rate arbitration.
pub const MEASURE_CARRIER_NODE: &str = "audivane_measure";

/// Whether a client node (by `node.name`) is left out of rate arbitration.
pub(crate) fn rate_exempt(node_name: Option<&str>) -> bool {
    node_name == Some(MEASURE_CARRIER_NODE)
}

/// Discover settings metadata, client nodes and links for this session.
pub(super) fn register_registry_listener(
    core: &pw::core::CoreRc,
    registry: &pw::registry::RegistryRc,
    tracker: &Rc<RefCell<RegistryTracker>>,
    pending_init_sync: &Rc<Cell<Option<AsyncSeq>>>,
    startup_synced: &Rc<Cell<bool>>,
) -> pw::registry::Listener {
    let reg_weak = registry.downgrade();
    let core_global = core.clone();
    let init_sync_global = Rc::clone(pending_init_sync);
    let synced_global = Rc::clone(startup_synced);
    let tracker_global = Rc::clone(tracker);
    let tracker_remove = Rc::clone(tracker);
    registry
        .add_listener_local()
        .global(move |global| {
            let Some(reg) = reg_weak.upgrade() else {
                return;
            };
            match global.type_ {
                pw::types::ObjectType::Metadata => {
                    let is_settings = global
                        .props
                        .is_some_and(|p| p.get("metadata.name") == Some("settings"));
                    if is_settings && let Ok(meta) = reg.bind::<pw::metadata::Metadata, _>(global) {
                        RegistryTracker::track_settings(&tracker_global, global.id, meta);
                        if let Ok(seq) = core_global.sync(0) {
                            synced_global.set(false);
                            init_sync_global.set(Some(seq));
                        }
                    }
                }
                pw::types::ObjectType::Node => {
                    let is_audio_stream = global
                        .props
                        .is_some_and(|p| p.get("media.class") == Some("Stream/Output/Audio"));
                    if is_audio_stream && let Ok(node) = reg.bind::<pw::node::Node, _>(global) {
                        let nid = global.id;
                        let rate_exempt =
                            rate_exempt(global.props.and_then(|p| p.get("node.name")));
                        let name = global
                            .props
                            .and_then(|p| {
                                ["application.name", "node.description", "node.name"]
                                    .into_iter()
                                    .find_map(|k| p.get(k).filter(|v| !v.is_empty()))
                            })
                            .map_or_else(|| format!("node {nid}"), str::to_string);
                        RegistryTracker::track_client(
                            &tracker_global,
                            nid,
                            node,
                            name,
                            rate_exempt,
                        );
                    }
                }
                pw::types::ObjectType::Link => {
                    if let Ok(link) = reg.bind::<pw::link::Link, _>(global) {
                        RegistryTracker::track_link(&tracker_global, global.id, link);
                    }
                }
                _ => {}
            }
        })
        .global_remove(move |id| {
            let mut t = tracker_remove.borrow_mut();
            let mut changed = false;
            if t.clients.remove(&id).is_some() {
                changed = true;
            }
            if t.links.remove(&id).is_some() {
                t.links_by_id.remove(&id);
                changed = true;
            }
            if let Some((mid, _, _)) = &t.metadata
                && *mid == id
            {
                t.metadata = None;
            }
            if changed {
                t.recompute_routing_and_rate();
            }
        })
        .register()
}

pub(crate) struct ClientNodeEntry {
    pub(crate) running: bool,
    pub(crate) native_rate: Option<u32>,
    /// Left out of rate arbitration (the measurement carrier).
    pub(crate) rate_exempt: bool,
    /// `application.name` (or the node's description/name), for logs.
    pub(crate) name: String,
    /// Start order while running (see `RateArbiter::update_since`).
    pub(crate) since: Option<u64>,
    _listener: pw::node::NodeListener,
    _node: pw::node::Node,
}

pub(crate) struct LinkEntry {
    _listener: pw::link::LinkListener,
    _link: pw::link::Link,
}

pub(crate) fn apply_metadata_writes_with<F>(
    meta_tracker: &mut MetadataTracker,
    shared: &SharedEngineState,
    rate_following_disabled: &mut bool,
    writes: &[(&str, &str, &str)],
    send_ops: F,
) -> bool
where
    F: FnOnce(&[MetadataOp]),
{
    match meta_tracker.plan_writes(writes) {
        Ok(ops) => {
            *rate_following_disabled = false;
            shared.clear_metadata_warning();
            if !ops.is_empty() {
                send_ops(&ops);
            }
            true
        }
        Err(e) => {
            *rate_following_disabled = true;
            let msg = format!(
                "PipeWire settings restore durability failed ({}): {e}; rate following disabled",
                meta_tracker.restore_path().display()
            );
            log::error!("{msg}");
            shared.set_metadata_warning(msg);
            false
        }
    }
}

/// The last latency sent to both sinks. Give a predicted switch time to
/// land before using a clock sample from the old graph.
struct LatencyRequest {
    frames: u32,
    rate: u32,
    waiting_until: Option<Instant>,
}

impl LatencyRequest {
    fn new(frames: u32, rate: u32, now: Instant) -> Self {
        Self {
            frames,
            rate,
            waiting_until: Some(now + FLAP_GRACE),
        }
    }

    fn predict(&mut self, now: Instant) {
        self.waiting_until = Some(now + FLAP_GRACE);
    }

    fn reconcile(
        &mut self,
        now: Instant,
        streaming: bool,
        clock_rate: Option<u32>,
        format_rate: &Cell<Option<u32>>,
    ) -> u32 {
        // While paused, the clock can still hold the last playback rate.
        // Keep the Format event until the running graph observes a rate.
        let observed = if let Some(rate) = clock_rate.filter(|_| streaming) {
            format_rate.take();
            Some(rate)
        } else {
            format_rate.get()
        };
        if let Some(rate) = observed
            && (rate == self.rate || self.waiting_until.is_none_or(|until| now >= until))
        {
            self.waiting_until = None;
            return rate;
        }
        self.rate
    }

    fn update(&mut self, quantum_48k: u32, rate: u32) -> Option<String> {
        let frames = scaled_quantum(quantum_48k, rate);
        if (frames, rate) == (self.frames, self.rate) {
            return None;
        }
        self.frames = frames;
        self.rate = rate;
        Some(node_latency(frames, rate))
    }
}

pub(crate) fn node_latency(frames: u32, rate: u32) -> String {
    format!("{frames}/{rate}")
}

pub(crate) struct RegistryTracker {
    pub(crate) shared: Arc<SharedEngineState>,
    pub(crate) settings_ready: bool,
    tearing_down: bool,
    pub(crate) cmd_efd: Arc<EventFd>,
    pub(crate) policy: RatePolicy,
    pub(crate) forced_rate: u32,
    pub(crate) channels: u32,
    latency: LatencyRequest,
    pub(crate) format_rate: Rc<Cell<Option<u32>>>,
    pub(crate) dsp_stream: pw::stream::StreamRc,
    pub(crate) direct_stream: pw::stream::StreamRc,
    pub(crate) metadata: Option<(u32, pw::metadata::MetadataListener, pw::metadata::Metadata)>,
    pub(crate) meta_tracker: MetadataTracker,
    pub(crate) rate_following_disabled: bool,
    pub(crate) clients: HashMap<u32, ClientNodeEntry>,
    pub(crate) links: HashMap<u32, LinkEntry>,
    pub(crate) links_by_id: HashMap<u32, (u32, u32)>,
    pub(crate) arbiter: RateArbiter,
    /// A held-back rate switch to look at again (polled by the PW thread's
    /// fallback timer).
    pub(crate) rate_recheck_at: Option<Instant>,
    /// Last rate decision logged, so each distinct decision is logged once.
    pub(crate) last_rate_log: Option<String>,
    /// While the Direct sink decides the rate: the native rates it may run
    /// at. With rate following off, the graph leaves `default_rate` for one
    /// of these when the default is not native.
    pub(crate) direct_rates: Option<Vec<u32>>,
}

impl RegistryTracker {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        shared: Arc<SharedEngineState>,
        cmd_efd: Arc<EventFd>,
        policy: RatePolicy,
        initial_rate: u32,
        initial_quantum: u32,
        channels: u32,
        dsp_stream: pw::stream::StreamRc,
        direct_stream: pw::stream::StreamRc,
    ) -> Self {
        Self {
            shared,
            settings_ready: false,
            tearing_down: false,
            cmd_efd,
            policy,
            forced_rate: initial_rate,
            channels,
            latency: LatencyRequest::new(initial_quantum, initial_rate, Instant::now()),
            format_rate: Rc::new(Cell::new(None)),
            dsp_stream,
            direct_stream,
            metadata: None,
            meta_tracker: MetadataTracker::new(),
            rate_following_disabled: false,
            clients: HashMap::new(),
            links: HashMap::new(),
            links_by_id: HashMap::new(),
            arbiter: RateArbiter::new(),
            rate_recheck_at: None,
            last_rate_log: None,
            direct_rates: None,
        }
    }

    // The tracker owns the listeners, so their callbacks borrow it weakly.
    pub(crate) fn track_settings(
        tracker: &Rc<RefCell<Self>>,
        id: u32,
        meta: pw::metadata::Metadata,
    ) {
        let weak = Rc::downgrade(tracker);
        let listener = meta
            .add_listener_local()
            .property(move |subject, key, type_, value| {
                if let Some(tracker) = weak.upgrade() {
                    tracker
                        .borrow_mut()
                        .meta_tracker
                        .on_property(subject, key, type_, value);
                }
                0
            })
            .register();
        tracker.borrow_mut().metadata = Some((id, listener, meta));
    }

    pub(crate) fn track_client(
        tracker: &Rc<RefCell<Self>>,
        id: u32,
        node: pw::node::Node,
        name: String,
        rate_exempt: bool,
    ) {
        let weak = Rc::downgrade(tracker);
        let listener = node
            .add_listener_local()
            .info(move |info| {
                if let Some(tracker) = weak.upgrade() {
                    let running = matches!(info.state(), pw::node::NodeState::Running);
                    let parsed_rate = info
                        .props()
                        .and_then(|p| p.get("node.rate"))
                        .and_then(parse_node_rate);
                    tracker
                        .borrow_mut()
                        .on_client_info(id, running, parsed_rate);
                }
            })
            .register();
        tracker.borrow_mut().clients.insert(
            id,
            ClientNodeEntry {
                running: false,
                native_rate: None,
                rate_exempt,
                name,
                since: None,
                _listener: listener,
                _node: node,
            },
        );
    }

    pub(crate) fn track_link(tracker: &Rc<RefCell<Self>>, id: u32, link: pw::link::Link) {
        let weak = Rc::downgrade(tracker);
        let listener = link
            .add_listener_local()
            .info(move |info| {
                if let Some(tracker) = weak.upgrade() {
                    let out_node = info.output_node_id();
                    let in_node = info.input_node_id();
                    log::debug!(
                        "link {id}: {out_node} -> {in_node} state={:?}",
                        info.state()
                    );
                    let mut tracker = tracker.borrow_mut();
                    tracker.links_by_id.insert(id, (out_node, in_node));
                    tracker.recompute_routing_and_rate();
                }
            })
            .register();
        tracker.borrow_mut().links.insert(
            id,
            LinkEntry {
                _listener: listener,
                _link: link,
            },
        );
    }

    pub(crate) fn driver_switching(&self) -> bool {
        self.shared.state() == EngineState::Switching
    }

    /// A client node's info changed: update its running state, start order
    /// and native rate.
    pub(crate) fn on_client_info(&mut self, nid: u32, running: bool, rate: Option<u32>) {
        let now = Instant::now();
        let switching = self.driver_switching();
        let Some(entry) = self.clients.get_mut(&nid) else {
            return;
        };
        entry.since =
            self.arbiter
                .update_since(entry.running, running, entry.since, now, switching);
        entry.running = running;
        if let Some(r) = rate {
            entry.native_rate = Some(r);
        }
        self.recompute_routing_and_rate();
    }

    /// Called from the PW thread's periodic timer.
    pub(crate) fn poll_rate_recheck(&mut self) {
        if self.rate_recheck_at.is_some_and(|t| Instant::now() >= t) {
            self.rate_recheck_at = None;
            self.recompute_routing_and_rate();
        }
    }

    fn publish_latency(&mut self, rate: u32) {
        if let Some(latency) = self
            .latency
            .update(self.shared.quantum_48k.load(Ordering::Relaxed), rate)
        {
            update_stream_prop(&self.dsp_stream, *pw::keys::NODE_LATENCY, &latency);
            update_stream_prop(&self.direct_stream, *pw::keys::NODE_LATENCY, &latency);
        }
    }

    pub(crate) fn reconcile_latency(&mut self, now: Instant) {
        let rate = self.latency.reconcile(
            now,
            self.shared.dsp_streaming.load(Ordering::Acquire),
            self.shared.io.observed_rate(),
            &self.format_rate,
        );
        self.publish_latency(rate);
    }

    fn sync_streams_rate(&mut self, rate: u32) {
        if rate != self.forced_rate {
            self.forced_rate = rate;
            self.latency.predict(Instant::now());
            self.publish_latency(rate);
        } else {
            // Config edits use the latest graph rate even if the force-rate
            // preference could not take effect.
            self.reconcile_latency(Instant::now());
        }
        update_stream_format_rate(&self.direct_stream, self.channels, self.latency.rate);
    }

    pub(crate) fn send_metadata_ops(&self, ops: &[MetadataOp]) {
        let Some((_, _, ref meta)) = self.metadata else {
            return;
        };
        for op in ops {
            meta.set_property(0, &op.key, op.type_name.as_deref(), op.value.as_deref());
        }
    }

    pub(super) fn stop_metadata_writes(&mut self) {
        self.tearing_down = true;
    }

    /// Returns true when recovery writes need a second barrier before
    /// applying policy or acknowledging teardown.
    pub(super) fn complete_startup_sync(&mut self, startup_synced: &Cell<bool>) -> bool {
        if self.metadata.is_some() && !self.meta_tracker.is_snapshot_synced() {
            let recovery_ops = self.meta_tracker.complete_initial_sync_and_recover();
            self.send_metadata_ops(&recovery_ops);
            if !recovery_ops.is_empty() {
                return true;
            }
        }
        if self.tearing_down {
            return false;
        }
        startup_synced.set(true);
        if self.metadata.is_some() {
            self.settings_ready = true;
            self.apply_policy_to_metadata(None);
        }
        false
    }

    pub(crate) fn apply_policy_to_metadata(&mut self, set_force_rate: Option<u32>) {
        if self.tearing_down {
            return;
        }
        let target_force = if !self.policy.follow_source {
            match (&self.direct_rates, set_force_rate) {
                (Some(native), Some(r))
                    if native.contains(&r) && !native.contains(&self.policy.default_rate) =>
                {
                    r
                }
                _ => self.policy.default_rate,
            }
        } else if let Some(r) = set_force_rate {
            r
        } else {
            self.forced_rate
        };

        if self.metadata.is_none() || !self.settings_ready {
            self.sync_streams_rate(target_force);
            return;
        }
        let allowed_val = if !self.policy.follow_source {
            format!("[ {target_force} ]")
        } else {
            allowed_rates_prop(&self.policy.allowed_rates, target_force)
        };
        let force_str = target_force.to_string();
        let meta_ref = self.metadata.as_ref();
        let persisted = apply_metadata_writes_with(
            &mut self.meta_tracker,
            &self.shared,
            &mut self.rate_following_disabled,
            &[
                ("clock.allowed-rates", "Spa:String:JSON", &allowed_val),
                ("clock.force-rate", "Spa:String:JSON", &force_str),
            ],
            |ops| {
                if let Some((_, _, meta)) = meta_ref {
                    for op in ops {
                        meta.set_property(0, &op.key, op.type_name.as_deref(), op.value.as_deref());
                    }
                }
            },
        );
        if persisted {
            self.sync_streams_rate(target_force);
        } else {
            self.reconcile_latency(Instant::now());
        }
    }

    /// Re-publish `audio.allowed-rates` and the DSP sink's format pod after
    /// the allowed set changed (new device with other capabilities).
    pub(crate) fn publish_allowed_rates_on_streams(&self) {
        let allowed = allowed_rates_prop(&self.policy.allowed_rates, self.forced_rate);
        update_stream_prop(&self.dsp_stream, *pw::keys::AUDIO_ALLOWED_RATES, &allowed);
        update_stream_prop(
            &self.direct_stream,
            *pw::keys::AUDIO_ALLOWED_RATES,
            &allowed,
        );
        if let Ok(pod_bytes) = build_sink_format_pod(
            self.channels,
            &self.policy.allowed_rates,
            self.policy.default_rate,
        ) && let Some(pod) = Pod::from_bytes(&pod_bytes)
        {
            let mut params = [pod];
            let _ = self.dsp_stream.update_params(&mut params);
        }
    }

    pub(crate) fn restore_metadata(&mut self) {
        let ops = self.meta_tracker.plan_restore();
        self.send_metadata_ops(&ops);
    }

    pub(crate) fn recompute_routing_and_rate(&mut self) {
        let direct_id = self.shared.direct_node_id.load(Ordering::Acquire);
        let dsp_id = self.shared.dsp_node_id.load(Ordering::Acquire);

        let mut direct_has_link = false;
        let mut dsp_has_link = false;
        let mut direct_client_running = false;
        let mut dsp_client_running = false;
        // Keyed by client node: a stereo client has one link per channel.
        let mut direct_clients: HashMap<u32, RateClient> = HashMap::new();
        let mut dsp_clients: HashMap<u32, RateClient> = HashMap::new();

        for &(out_node, in_node) in self.links_by_id.values() {
            let to_direct = in_node == direct_id && direct_id != pw::constants::ID_ANY;
            let to_dsp = in_node == dsp_id && dsp_id != pw::constants::ID_ANY;
            if !to_direct && !to_dsp {
                continue;
            }
            if to_direct {
                direct_has_link = true;
            } else {
                dsp_has_link = true;
            }
            let Some(c) = self.clients.get(&out_node).filter(|c| c.running) else {
                continue;
            };
            if to_direct {
                direct_client_running = true;
            } else {
                dsp_client_running = true;
            }
            if c.rate_exempt {
                continue;
            }
            let Some(native_rate) = c.native_rate else {
                continue;
            };
            let rc = RateClient {
                id: out_node,
                name: c.name.clone(),
                native_rate,
                since: c.since.unwrap_or(u64::MAX),
            };
            if to_direct {
                direct_clients.insert(out_node, rc);
            } else {
                dsp_clients.insert(out_node, rc);
            }
        }

        self.shared
            .direct_has_links
            .store(direct_has_link, Ordering::Release);
        self.shared
            .dsp_has_links
            .store(dsp_has_link, Ordering::Release);
        self.shared
            .direct_client_running
            .store(direct_client_running, Ordering::Release);
        self.shared
            .dsp_client_running
            .store(dsp_client_running, Ordering::Release);

        if !self.rate_following_disabled {
            let direct: Vec<RateClient> = direct_clients.into_values().collect();
            let dsp: Vec<RateClient> = dsp_clients.into_values().collect();
            let policies = self.shared.sink_policies();
            let direct_policy = policies.as_ref().map(|p| &p.direct);
            // Direct's rates apply while a running client feeds it (as for
            // sink selection, `SharedEngineState::pick_sink`): a paused one
            // that stays linked leaves the graph to the DSP sink's clients.
            let direct_active = direct_client_running;
            self.direct_rates = match (direct_policy, direct_active) {
                (Some(p), true) if !p.allowed_rates.is_empty() => Some(p.allowed_rates.clone()),
                _ => None,
            };
            let inputs = RateInputs {
                policy: &self.policy,
                current: self.forced_rate,
                direct_active,
                direct: &direct,
                dsp: &dsp,
                direct_policy,
                dsp_policy: policies.as_ref().map(|p| &p.dsp),
                direct_native: policies.as_ref().map(|p| &p.direct_native),
                dsp_native: policies.as_ref().map(|p| &p.dsp_native),
            };
            let now = Instant::now();
            let verdict = self.arbiter.decide(&inputs, now, self.driver_switching());
            self.apply_rate_verdict(verdict, now);
        }

        self.cmd_efd.signal();
    }

    pub(crate) fn apply_rate_verdict(&mut self, verdict: Verdict, now: Instant) {
        let current = self.forced_rate;
        let line = verdict.describe(current);
        if verdict.is_notable()
            && let Some(ref l) = line
            && line != self.last_rate_log
        {
            log::info!("Rate: {l}");
        }
        // Clients briefly stopping during our own switch must not make the
        // same decision log again once they resume.
        let flap = self.arbiter.in_flap_window(now, self.driver_switching());
        if line.is_some() || !flap {
            self.last_rate_log = line;
        }
        match verdict {
            Verdict::Idle => {
                self.rate_recheck_at = None;
            }
            Verdict::Keep(choice) => {
                self.rate_recheck_at = None;
                self.shared
                    .desired_client_rate
                    .store(choice.native.unwrap_or(choice.rate), Ordering::Relaxed);
            }
            Verdict::Switch(choice) => {
                self.rate_recheck_at = None;
                self.shared
                    .desired_client_rate
                    .store(choice.native.unwrap_or(choice.rate), Ordering::Relaxed);
                self.apply_policy_to_metadata(Some(choice.rate));
                if self.forced_rate != current {
                    self.arbiter.note_switch(now);
                }
            }
            Verdict::Wait { until, .. } => {
                self.rate_recheck_at = Some(until);
            }
        }
    }
}

pub(crate) fn parse_node_rate(s: &str) -> Option<u32> {
    if let Some((_, denom)) = s.split_once('/') {
        denom.trim().parse::<u32>().ok().filter(|&r| r >= 8000)
    } else {
        s.trim().parse::<u32>().ok().filter(|&r| r >= 8000)
    }
}

pub(crate) fn build_sink_format_pod(
    channels: u32,
    allowed_rates: &[u32],
    default_rate: u32,
) -> Result<Vec<u8>> {
    let mut audio_info = AudioInfoRaw::new();
    audio_info.set_format(AudioFormat::F32LE);
    audio_info.set_channels(channels);
    if allowed_rates.len() <= 1 {
        let rate = allowed_rates.first().copied().unwrap_or(default_rate);
        audio_info.set_rate(rate);
    }
    let mut properties: Vec<spa::pod::Property> = audio_info.into();
    if allowed_rates.len() > 1 {
        // Several rates: an enum choice, default first (PipeWire's
        // convention lists the default again among the alternatives).
        let default = if allowed_rates.contains(&default_rate) {
            default_rate
        } else {
            allowed_rates[0]
        };
        properties.push(spa::pod::Property {
            key: spa::sys::SPA_FORMAT_AUDIO_rate,
            flags: spa::pod::PropertyFlags::empty(),
            value: spa::pod::Value::Choice(spa::pod::ChoiceValue::Int(spa::utils::Choice(
                spa::utils::ChoiceFlags::empty(),
                spa::utils::ChoiceEnum::Enum {
                    default: default as i32,
                    alternatives: allowed_rates.iter().map(|&r| r as i32).collect(),
                },
            ))),
        });
    }
    let obj = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: spa::param::ParamType::EnumFormat.as_raw(),
        properties,
    };
    spa::pod::serialize::PodSerializer::serialize(
        Cursor::new(Vec::new()),
        &spa::pod::Value::Object(obj),
    )
    .map(|(c, _)| c.into_inner())
    .map_err(|e| PwError::Init(format!("pod serialize failed: {e:?}")))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn connect_both_streams(
    dsp_stream: &pw::stream::StreamRc,
    direct_stream: &pw::stream::StreamRc,
    channels: u32,
    policy: &RatePolicy,
) -> Result<()> {
    let pod_bytes = build_sink_format_pod(channels, &policy.allowed_rates, policy.default_rate)?;
    let mut params_dsp = [Pod::from_bytes(&pod_bytes).expect("valid serialized SPA pod")];
    let dsp_flags = pw::stream::StreamFlags::DRIVER
        | pw::stream::StreamFlags::MAP_BUFFERS
        | pw::stream::StreamFlags::RT_PROCESS;
    dsp_stream.connect(
        spa::utils::Direction::Input,
        None,
        dsp_flags,
        &mut params_dsp,
    )?;

    let mut params_dir = [Pod::from_bytes(&pod_bytes).expect("valid serialized SPA pod")];
    let dir_flags = pw::stream::StreamFlags::MAP_BUFFERS | pw::stream::StreamFlags::RT_PROCESS;
    direct_stream.connect(
        spa::utils::Direction::Input,
        None,
        dir_flags,
        &mut params_dir,
    )?;
    Ok(())
}

/// `audio.allowed-rates` / `clock.allowed-rates` JSON value.
pub(crate) fn allowed_rates_prop(allowed: &[u32], fallback: u32) -> String {
    if allowed.is_empty() {
        format!("[ {fallback} ]")
    } else {
        let parts: Vec<String> = allowed.iter().map(u32::to_string).collect();
        format!("[ {} ]", parts.join(" "))
    }
}

pub(crate) fn update_stream_prop(stream: &pw::stream::Stream, key: &str, value: &str) {
    let mut props = pw::properties::PropertiesBox::new();
    props.insert(key, value.to_string());
    // Safety: `stream.as_raw_ptr()` is valid on the PipeWire mainloop thread
    // and `props.as_raw_ptr()` points to a valid `pw_properties` whose first
    // member is `struct spa_dict dict`.
    unsafe {
        let dict_ptr = &(*props.as_raw_ptr()).dict as *const pw::spa::sys::spa_dict;
        pw::sys::pw_stream_update_properties(stream.as_raw_ptr(), dict_ptr);
    }
}

pub(crate) fn update_stream_format_rate(stream: &pw::stream::Stream, channels: u32, rate: u32) {
    if let Ok(pod_bytes) = build_sink_format_pod(channels, &[rate], rate)
        && let Some(pod) = Pod::from_bytes(&pod_bytes)
    {
        let mut params = [pod];
        let _ = stream.update_params(&mut params);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::os::unix::net::UnixStream;

    fn local_core() -> (pw::context::ContextRc, pw::core::CoreRc, UnixStream) {
        // Create client-side PipeWire objects without a real server or DAC.
        pw::init();
        let main_loop = pw::main_loop::MainLoopRc::new(None).unwrap();
        let context = pw::context::ContextRc::new(&main_loop, None).unwrap();
        let (client, peer) = UnixStream::pair().unwrap();
        let core = context.connect_fd_rc(client.into(), None).unwrap();
        (context, core, peer)
    }

    fn local_tracker(core: &pw::core::CoreRc) -> Rc<RefCell<RegistryTracker>> {
        let dsp = pw::stream::StreamRc::new(
            core.clone(),
            "test dsp",
            pw::properties::PropertiesBox::new(),
        )
        .unwrap();
        let direct = pw::stream::StreamRc::new(
            core.clone(),
            "test direct",
            pw::properties::PropertiesBox::new(),
        )
        .unwrap();
        let config = EngineDriverConfig::default();
        let tracker = Rc::new(RefCell::new(RegistryTracker::new(
            Arc::new(SharedEngineState::new(&config)),
            Arc::new(EventFd::new().unwrap()),
            config.rate_policy,
            48_000,
            config.quantum,
            config.channels,
            dsp,
            direct,
        )));
        RegistryTracker::track_settings(
            &tracker,
            1,
            core.create_object("metadata", &pw::properties::PropertiesBox::new())
                .unwrap(),
        );
        tracker
    }

    #[test]
    fn registered_callbacks_do_not_keep_a_session_tracker_alive() {
        let (context, core, _peer) = local_core();
        let context_weak = context.downgrade();
        let tracker = local_tracker(&core);
        let props = pw::properties::PropertiesBox::new();
        RegistryTracker::track_client(
            &tracker,
            2,
            core.create_object("adapter", &props).unwrap(),
            "test".into(),
            false,
        );
        RegistryTracker::track_link(
            &tracker,
            3,
            core.create_object("link-factory", &props).unwrap(),
        );

        let tracker_weak = Rc::downgrade(&tracker);
        drop(tracker);
        drop(core);
        drop(context);
        assert!(tracker_weak.upgrade().is_none());
        assert!(context_weak.upgrade().is_none());
    }

    #[test]
    fn startup_sync_after_teardown_cannot_publish_clock_policy() {
        let (_context, core, _peer) = local_core();
        let tracker = local_tracker(&core);
        let mut tracker = tracker.borrow_mut();
        let dir = std::env::temp_dir().join(format!("audivane-late-sync-{}", std::process::id()));
        let journal = dir.join("settings-restore.json");
        tracker.meta_tracker = MetadataTracker::with_path(journal.clone());
        tracker.meta_tracker.on_property(
            0,
            Some("clock.force-rate"),
            Some("Spa:String:JSON"),
            Some("0"),
        );
        tracker.meta_tracker.on_property(
            0,
            Some("clock.allowed-rates"),
            Some("Spa:String:JSON"),
            Some("[ 44100 48000 ]"),
        );

        // Release started before the outstanding snapshot's done callback.
        tracker.stop_metadata_writes();
        tracker.restore_metadata();
        let startup_synced = Cell::new(false);
        assert!(!tracker.complete_startup_sync(&startup_synced));

        let published_policy = tracker.meta_tracker.is_dirty() || journal.exists();
        tracker.meta_tracker.remove_restore_file();
        let _ = std::fs::remove_dir(dir);
        assert!(
            !published_policy,
            "the closing session wrote a clock policy"
        );
        assert!(!startup_synced.get());
        assert!(!tracker.settings_ready);
    }

    #[test]
    fn late_settings_snapshot_during_teardown_requests_recovery_fence() {
        let (_context, core, _peer) = local_core();
        let tracker = local_tracker(&core);
        let mut tracker = tracker.borrow_mut();
        let dir =
            std::env::temp_dir().join(format!("audivane-late-recovery-{}", std::process::id()));
        let journal = dir.join("settings-restore.json");
        let mut previous = MetadataTracker::with_path(journal.clone());
        let originals = [
            ("clock.allowed-rates", "[ 44100 48000 ]"),
            ("clock.force-rate", "0"),
        ];
        let installed = [
            ("clock.allowed-rates", "[ 96000 ]"),
            ("clock.force-rate", "96000"),
        ];
        for (key, value) in originals {
            previous.on_property(0, Some(key), Some("Spa:String:JSON"), Some(value));
        }
        assert!(previous.complete_initial_sync_and_recover().is_empty());
        let saved = previous
            .plan_writes(&installed.map(|(key, value)| (key, "Spa:String:JSON", value)))
            .unwrap();
        assert_eq!(saved.len(), 2);
        let restore_file = std::fs::read(&journal).unwrap();

        tracker.meta_tracker = MetadataTracker::with_path(journal.clone());
        tracker.stop_metadata_writes();
        tracker.restore_metadata();
        for (key, value) in installed {
            tracker
                .meta_tracker
                .on_property(0, Some(key), Some("Spa:String:JSON"), Some(value));
        }
        let startup_synced = Cell::new(false);
        let needs_fence = tracker.complete_startup_sync(&startup_synced);
        let current_restore_file = std::fs::read(&journal).unwrap();
        tracker.meta_tracker.remove_restore_file();
        std::fs::remove_dir(dir).unwrap();

        assert!(needs_fence, "late clock recovery must be sent and fenced");
        assert_eq!(current_restore_file, restore_file);
        assert!(!tracker.meta_tracker.is_dirty());
        assert!(!startup_synced.get());
    }

    #[test]
    fn request_tracks_rate_moves_and_config_edits() {
        let now = Instant::now();
        let format_rate = Cell::new(None);
        let mut request = LatencyRequest::new(1024, 48_000, now);
        assert_eq!(node_latency(request.frames, request.rate), "1024/48000");
        assert_eq!(request.update(1024, 48_000), None);

        request.predict(now);
        assert_eq!(request.update(1024, 44_100).as_deref(), Some("1024/44100"));
        assert_eq!(
            request.reconcile(now, true, Some(48_000), &format_rate),
            44_100
        );
        assert_eq!(
            request.reconcile(now, true, Some(44_100), &format_rate),
            44_100
        );
        assert_eq!(request.update(128, 44_100).as_deref(), Some("128/44100"));
        assert_eq!(request.update(128, 44_100), None);

        request.predict(now);
        assert_eq!(request.update(128, 48_000).as_deref(), Some("128/48000"));
        assert_eq!(
            request.reconcile(now, true, Some(44_100), &format_rate),
            48_000
        );
        let actual = request.reconcile(now + FLAP_GRACE, true, Some(44_100), &format_rate);
        assert_eq!(request.update(128, actual).as_deref(), Some("128/44100"));
        assert_eq!(request.update(128, actual), None);
        let actual = request.reconcile(now + FLAP_GRACE, true, Some(48_000), &format_rate);
        assert_eq!(request.update(128, actual).as_deref(), Some("128/48000"));
    }

    #[test]
    fn idle_format_update_is_not_discarded_by_a_cached_clock_sample() {
        let now = Instant::now();
        let mut request = LatencyRequest::new(1024, 48_000, now);
        let format = Cell::new(Some(48_000));
        let cached = Some(48_000);
        assert_eq!(request.reconcile(now, true, cached, &format), 48_000);
        assert_eq!(format.get(), None);

        // A last RT iteration can still leave a sample when playback pauses.
        format.set(Some(44_100));
        let actual = request.reconcile(now, false, cached, &format);
        assert_eq!(request.update(1024, actual).as_deref(), Some("1024/44100"));
        assert_eq!(request.reconcile(now, false, cached, &format), 44_100);
        assert_eq!(format.get(), Some(44_100));

        assert_eq!(request.reconcile(now, true, Some(44_100), &format), 44_100);
        assert_eq!(format.get(), None);
    }
}
