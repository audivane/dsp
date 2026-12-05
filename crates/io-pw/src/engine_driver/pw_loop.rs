//! PipeWire thread: sink streams, session teardown and the message loop.

use super::*;
use crate::clock::EventFd;
use crate::error::{PwError, Result};
use crate::sink_volume::{self};
use audivane_protocol::ipc::SinkChoice;
use pipewire as pw;
use pw::spa;
use spa::param::audio::AudioInfoRaw;
use spa::param::format::{MediaSubtype, MediaType};
use spa::param::format_utils;
use spa::utils::result::AsyncSeq;
use std::cell::{Cell, RefCell};
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

// ---------------------------------------------------------------- PipeWire loop + Registry

pub(crate) struct StreamSideData {
    pub(crate) is_direct: bool,
    /// The owned sink volume was written on this stream after it connected.
    pub(crate) volume_asserted: bool,
    pub(crate) channels: usize,
    pub(crate) format_rate: Option<Rc<Cell<Option<u32>>>>,
    pub(crate) peer_direct: Option<pw::stream::StreamRc>,
    pub(crate) shared: Arc<SharedEngineState>,
    pub(crate) cmd_efd: Arc<EventFd>,
    pub(crate) data_efd: Arc<EventFd>,
    pub(crate) prod: rtrb::Producer<f32>,
}

impl StreamSideData {
    pub(crate) fn sink_choice(&self) -> SinkChoice {
        if self.is_direct {
            SinkChoice::Direct
        } else {
            SinkChoice::Dsp
        }
    }
}
pub(crate) struct PwSession {
    pub(crate) tracker: Rc<RefCell<RegistryTracker>>,
    pub(crate) pending_init_sync: Rc<std::cell::Cell<Option<AsyncSeq>>>,
    pub(crate) startup_synced: Rc<std::cell::Cell<bool>>,
    pub(crate) _core_listener: pw::core::Listener,
    pub(crate) _reg_listener: pw::registry::Listener,
    pub(crate) _dsp_listener: pw::stream::StreamListener<StreamSideData>,
    pub(crate) _direct_listener: pw::stream::StreamListener<StreamSideData>,
    pub(crate) dsp_stream: pw::stream::StreamRc,
    pub(crate) direct_stream: pw::stream::StreamRc,
    pub(crate) channels: usize,
    pub(crate) shared: Arc<SharedEngineState>,
    pub(crate) _registry: pw::registry::RegistryRc,
    pub(crate) core: pw::core::CoreRc,
    pub(crate) _context: pw::context::ContextRc,
}

impl PwSession {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn create(
        mainloop: &pw::main_loop::MainLoopRc,
        config: &EngineDriverConfig,
        init_rate: u32,
        init_quantum: u32,
        shared: &Arc<SharedEngineState>,
        cmd_efd: &Arc<EventFd>,
        data_efd: &Arc<EventFd>,
        dsp_prod: rtrb::Producer<f32>,
        direct_prod: rtrb::Producer<f32>,
        on_core_done: Rc<dyn Fn(AsyncSeq)>,
    ) -> Result<(Self, SendRawStream)> {
        let context = crate::rt_context::new_context(mainloop).map_err(PwError::PipeWire)?;
        let core = context.connect_rc(None).map_err(PwError::PipeWire)?;
        let registry = core.get_registry_rc().map_err(PwError::PipeWire)?;

        let channels = config.channels.max(1);
        let (dsp_stream, direct_stream) =
            create_sink_streams(&core, config, shared, init_rate, init_quantum, channels)?;

        let tracker = Rc::new(RefCell::new(RegistryTracker::new(
            Arc::clone(shared),
            Arc::clone(cmd_efd),
            config.rate_policy.clone(),
            init_rate,
            init_quantum,
            channels,
            dsp_stream.clone(),
            direct_stream.clone(),
        )));

        let pending_init_sync = Rc::new(std::cell::Cell::new(None::<AsyncSeq>));
        let startup_synced = Rc::new(std::cell::Cell::new(false));

        let (core_listener, reg_listener) = bind_registry(
            &core,
            &registry,
            &tracker,
            &pending_init_sync,
            &startup_synced,
            &on_core_done,
        );

        // Issue initial registry sync barrier; if `settings` metadata is bound
        // during registry enumeration, `global` updates `pending_init_sync` to
        // a fresh `core.sync(0)` so initial property events settle first.
        if let Ok(seq) = core.sync(0)
            && pending_init_sync.get().is_none()
        {
            pending_init_sync.set(Some(seq));
        }

        let dsp_listener = register_stream_callbacks(
            &dsp_stream,
            false,
            Some(direct_stream.clone()),
            dsp_prod,
            channels as usize,
            Some(Rc::clone(&tracker.borrow().format_rate)),
            shared,
            cmd_efd,
            data_efd,
        )?;
        let direct_listener = register_stream_callbacks(
            &direct_stream,
            true,
            None,
            direct_prod,
            channels as usize,
            None,
            shared,
            cmd_efd,
            data_efd,
        )?;
        connect_both_streams(&dsp_stream, &direct_stream, channels, &config.rate_policy)?;
        let raw = NonNull::new(dsp_stream.as_raw_ptr()).expect("dsp stream non-null");

        Ok((
            Self {
                tracker,
                pending_init_sync,
                startup_synced,
                _core_listener: core_listener,
                _reg_listener: reg_listener,
                _dsp_listener: dsp_listener,
                _direct_listener: direct_listener,
                dsp_stream,
                direct_stream,
                channels: channels as usize,
                shared: Arc::clone(shared),
                _registry: registry,
                core,
                _context: context,
            },
            SendRawStream(raw),
        ))
    }

    /// Show the engine's volume on both sinks (or release them).
    pub(crate) fn apply_sink_volume(&self, follow_changed: bool) {
        let shared = &self.shared.sink_volume;
        for (stream, sink) in [
            (&self.dsp_stream, SinkChoice::Dsp),
            (&self.direct_stream, SinkChoice::Direct),
        ] {
            if follow_changed {
                sink_volume::update_restore_props(stream, shared.follow());
            }
            sink_volume::assert_owned(stream, shared, sink, self.channels, follow_changed);
        }
    }

    pub(crate) fn force_initial_synced(&self) {
        if !self.startup_synced.get() {
            self.pending_init_sync.set(None);
            self.startup_synced.set(true);
            self.tracker.borrow_mut().on_initial_metadata_synced();
        }
    }

    pub(crate) fn begin_teardown(&self) -> (Option<AsyncSeq>, bool) {
        let _ = self.direct_stream.disconnect();
        let _ = self.dsp_stream.disconnect();
        self.shared.direct_streaming.store(false, Ordering::Release);
        self.shared.dsp_streaming.store(false, Ordering::Release);
        self.shared.driving.store(false, Ordering::Release);
        self.shared
            .direct_node_id
            .store(pw::constants::ID_ANY, Ordering::Release);
        self.shared
            .dsp_node_id
            .store(pw::constants::ID_ANY, Ordering::Release);
        self.shared.direct_has_links.store(false, Ordering::Release);
        self.shared.dsp_has_links.store(false, Ordering::Release);
        self.shared
            .direct_client_running
            .store(false, Ordering::Release);
        self.shared
            .dsp_client_running
            .store(false, Ordering::Release);
        self.shared.io.clear_all();
        let meta_dirty = self.tracker.borrow_mut().restore_metadata();
        (self.core.sync(0).ok(), meta_dirty)
    }

    pub(crate) fn finish_teardown(self, remove_restore_file: bool) {
        if remove_restore_file {
            self.tracker.borrow_mut().meta_tracker.remove_restore_file();
        }
    }
}

/// The two sink streams, each with its properties: the DSP sink is the
/// DAC-paced group driver, Direct the bit-exact follower in the same group.
fn create_sink_streams(
    core: &pw::core::CoreRc,
    config: &EngineDriverConfig,
    shared: &Arc<SharedEngineState>,
    init_rate: u32,
    init_quantum: u32,
    channels: u32,
) -> Result<(pw::stream::StreamRc, pw::stream::StreamRc)> {
    // `config.rate_policy` is already restricted to the device here.
    let allowed_str = allowed_rates_prop(&config.rate_policy.allowed_rates, init_rate);

    // Sink 1: Audivane DSP (DAC-paced group driver).
    let mut dsp_props = pw::properties::properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CLASS => "Audio/Sink",
        *pw::keys::NODE_NAME => "audivane_dsp",
        *pw::keys::NODE_DESCRIPTION => "Audivane DSP",
        *pw::keys::NODE_DRIVER => "true",
        *pw::keys::PRIORITY_DRIVER => PW_STREAM_DRIVER_PRIORITY,
        *pw::keys::PRIORITY_SESSION => PW_DSP_SESSION_PRIORITY,
        *pw::keys::NODE_GROUP => PW_DAC_GROUP,
        *pw::keys::NODE_LINK_GROUP => PW_DAC_GROUP,
    };
    dsp_props.insert(
        *pw::keys::NODE_LATENCY,
        node_latency(init_quantum, init_rate),
    );
    dsp_props.insert(*pw::keys::AUDIO_CHANNELS, format!("{channels}"));
    dsp_props.insert(*pw::keys::AUDIO_ALLOWED_RATES, allowed_str.clone());
    if !config.rate_policy.follow_source {
        dsp_props.insert(*pw::keys::NODE_RATE, format!("1/{init_rate}"));
    }

    if shared.sink_volume.follow() {
        dsp_props.insert(sink_volume::RESTORE_PROPS_KEY, "false");
    }
    let dsp_stream = pw::stream::StreamRc::new(core.clone(), "Audivane DSP", dsp_props)
        .map_err(PwError::PipeWire)?;

    // Sink 2: Audivane Direct (follower in the same node.group, bit-exact path).
    let mut direct_props = pw::properties::properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CLASS => "Audio/Sink",
        *pw::keys::NODE_NAME => "audivane_direct",
        *pw::keys::NODE_DESCRIPTION => "Audivane Direct",
        *pw::keys::PRIORITY_SESSION => PW_DIRECT_SESSION_PRIORITY,
        *pw::keys::NODE_GROUP => PW_DAC_GROUP,
        *pw::keys::NODE_LINK_GROUP => PW_DAC_GROUP,
    };
    direct_props.insert(
        *pw::keys::NODE_LATENCY,
        node_latency(init_quantum, init_rate),
    );
    direct_props.insert(*pw::keys::AUDIO_CHANNELS, format!("{channels}"));
    direct_props.insert(*pw::keys::AUDIO_ALLOWED_RATES, allowed_str);

    if shared.sink_volume.follow() {
        direct_props.insert(sink_volume::RESTORE_PROPS_KEY, "false");
    }
    let direct_stream = pw::stream::StreamRc::new(core.clone(), "Audivane Direct", direct_props)
        .map_err(PwError::PipeWire)?;

    Ok((dsp_stream, direct_stream))
}

/// The core's done callback and the registry listeners: discover the
/// `settings` metadata, client nodes, and links.
type OnCoreDoneCb = Rc<dyn Fn(AsyncSeq)>;

fn bind_registry(
    core: &pw::core::CoreRc,
    registry: &pw::registry::RegistryRc,
    tracker: &Rc<RefCell<RegistryTracker>>,
    pending_init_sync: &Rc<std::cell::Cell<Option<AsyncSeq>>>,
    startup_synced: &Rc<std::cell::Cell<bool>>,
    on_core_done: &OnCoreDoneCb,
) -> (pw::core::Listener, pw::registry::Listener) {
    let tracker_done = Rc::clone(tracker);
    let init_sync_done = Rc::clone(pending_init_sync);
    let synced_done = Rc::clone(startup_synced);
    let on_core_done_cb = Rc::clone(on_core_done);
    let core_listener = core
        .add_listener_local()
        .done(move |_id, seq| {
            if init_sync_done.get() == Some(seq) {
                init_sync_done.set(None);
                synced_done.set(true);
                tracker_done.borrow_mut().on_initial_metadata_synced();
            }
            on_core_done_cb(seq);
        })
        .register();

    // Register registry listener to discover `settings` metadata, client nodes, and links.
    let reg_weak = registry.downgrade();
    let core_global = core.clone();
    let init_sync_global = Rc::clone(pending_init_sync);
    let synced_global = Rc::clone(startup_synced);
    let tracker_global = Rc::clone(tracker);
    let tracker_remove = Rc::clone(tracker);
    let reg_listener = registry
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
                        let t_meta = Rc::clone(&tracker_global);
                        let meta_id = global.id;
                        let listener = meta
                            .add_listener_local()
                            .property(move |subject, key, type_, value| {
                                t_meta
                                    .borrow_mut()
                                    .meta_tracker
                                    .on_property(subject, key, type_, value);
                                0
                            })
                            .register();
                        {
                            let mut t = tracker_global.borrow_mut();
                            t.metadata = Some((meta_id, meta, listener));
                        }
                        if !synced_global.get() {
                            if let Ok(seq) = core_global.sync(0) {
                                init_sync_global.set(Some(seq));
                            }
                        } else {
                            let init = tracker_global.borrow().forced_rate;
                            tracker_global
                                .borrow_mut()
                                .apply_policy_to_metadata(Some(init));
                        }
                    }
                }
                pw::types::ObjectType::Node => {
                    let is_audio_stream = global
                        .props
                        .is_some_and(|p| p.get("media.class") == Some("Stream/Output/Audio"));
                    if is_audio_stream && let Ok(node) = reg.bind::<pw::node::Node, _>(global) {
                        let nid = global.id;
                        let initial_rate = global
                            .props
                            .and_then(|p| p.get("node.rate"))
                            .and_then(parse_node_rate);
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
                        let t_node = Rc::clone(&tracker_global);
                        let listener = node
                            .add_listener_local()
                            .info(move |info| {
                                let running = matches!(info.state(), pw::node::NodeState::Running);
                                let parsed_rate = info
                                    .props()
                                    .and_then(|p| p.get("node.rate"))
                                    .and_then(parse_node_rate);
                                t_node
                                    .borrow_mut()
                                    .on_client_info(nid, running, parsed_rate);
                            })
                            .register();
                        let mut t = tracker_global.borrow_mut();
                        t.clients.insert(
                            nid,
                            ClientNodeEntry {
                                running: false,
                                native_rate: initial_rate,
                                rate_exempt,
                                name,
                                since: None,
                                _node: node,
                                _listener: listener,
                            },
                        );
                    }
                }
                pw::types::ObjectType::Link => {
                    if let Ok(link) = reg.bind::<pw::link::Link, _>(global) {
                        let lid = global.id;
                        let t_link = Rc::clone(&tracker_global);
                        let listener = link
                            .add_listener_local()
                            .info(move |info| {
                                let out_node = info.output_node_id();
                                let in_node = info.input_node_id();
                                let state = info.state();
                                log::debug!("link {lid}: {out_node} -> {in_node} state={state:?}");
                                let mut t = t_link.borrow_mut();
                                t.links_by_id.insert(lid, (out_node, in_node));
                                t.recompute_routing_and_rate();
                            })
                            .register();
                        let mut t = tracker_global.borrow_mut();
                        t.links.insert(
                            lid,
                            LinkEntry {
                                _link: link,
                                _listener: listener,
                            },
                        );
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
        .register();
    (core_listener, reg_listener)
}

/// One sink stream's callbacks: its state, I/O areas, format (volume and
/// rate) and process function.
#[allow(clippy::too_many_arguments)]
fn register_stream_callbacks(
    stream: &pw::stream::StreamRc,
    is_direct: bool,
    peer_direct: Option<pw::stream::StreamRc>,
    prod: rtrb::Producer<f32>,
    channels: usize,
    format_rate: Option<Rc<Cell<Option<u32>>>>,
    shared: &Arc<SharedEngineState>,
    cmd_efd: &Arc<EventFd>,
    data_efd: &Arc<EventFd>,
) -> Result<pw::stream::StreamListener<StreamSideData>> {
    let data = StreamSideData {
        is_direct,
        volume_asserted: false,
        channels,
        format_rate,
        peer_direct,
        shared: Arc::clone(shared),
        cmd_efd: Arc::clone(cmd_efd),
        data_efd: Arc::clone(data_efd),
        prod,
    };
    stream
        .add_local_listener_with_user_data(data)
        .state_changed(|stream, data, _old, new| {
            use pw::stream::StreamState as S;
            let nid = stream.node_id();
            if nid != pw::constants::ID_ANY {
                if data.is_direct {
                    data.shared.direct_node_id.store(nid, Ordering::Release);
                } else {
                    data.shared.dsp_node_id.store(nid, Ordering::Release);
                }
            }
            if matches!(new, S::Paused | S::Streaming) && !data.volume_asserted {
                data.volume_asserted = true;
                let sink = data.sink_choice();
                data.shared.sink_volume.forget_shown(sink);
                sink_volume::assert_owned(
                    stream,
                    &data.shared.sink_volume,
                    sink,
                    data.channels,
                    false,
                );
            }
            match new {
                S::Streaming => {
                    if data.is_direct {
                        data.shared.direct_streaming.store(true, Ordering::Release);
                        data.shared
                            .stream_starts_direct
                            .fetch_add(1, Ordering::Relaxed);
                    } else {
                        let driving = stream.is_driving();
                        data.shared.driving.store(driving, Ordering::Release);
                        data.shared.dsp_streaming.store(true, Ordering::Release);
                        data.shared.io.invalidate_observed_rate();
                        data.shared
                            .stream_starts_dsp
                            .fetch_add(1, Ordering::Relaxed);
                    }
                    data.cmd_efd.signal();
                }
                S::Paused => {
                    if data.is_direct {
                        data.shared.direct_streaming.store(false, Ordering::Release);
                        data.shared
                            .stream_pauses_direct
                            .fetch_add(1, Ordering::Relaxed);
                    } else {
                        data.shared.dsp_streaming.store(false, Ordering::Release);
                        data.shared.driving.store(false, Ordering::Release);
                        data.shared.io.invalidate_observed_rate();
                        data.shared
                            .stream_pauses_dsp
                            .fetch_add(1, Ordering::Relaxed);
                    }
                    data.cmd_efd.signal();
                }
                S::Unconnected => {
                    if data.is_direct {
                        data.shared.direct_streaming.store(false, Ordering::Release);
                        data.shared
                            .direct_node_id
                            .store(pw::constants::ID_ANY, Ordering::Release);
                    } else {
                        data.shared.dsp_streaming.store(false, Ordering::Release);
                        data.shared.driving.store(false, Ordering::Release);
                        data.shared
                            .dsp_node_id
                            .store(pw::constants::ID_ANY, Ordering::Release);
                        if let Some(format_rate) = &data.format_rate {
                            format_rate.set(None);
                        }
                        data.shared.io.clear_all();
                    }
                    data.cmd_efd.signal();
                }
                S::Error(msg) => {
                    log::error!("PipeWire sink error (direct={}): {msg}", data.is_direct);
                    data.shared.set_error(format!("PipeWire error: {msg}"));
                    data.cmd_efd.signal();
                }
                _ => {}
            }
        })
        .io_changed(|_stream, data, id, area, size| {
            if data.is_direct {
                return;
            }
            // SynchronizedIo::store_* waits until ALSA reader drops old pointer.
            if id == spa::sys::SPA_IO_Position {
                if !area.is_null()
                    && (size as usize) >= std::mem::size_of::<spa::sys::spa_io_position>()
                {
                    data.shared.io.store_position(area.cast());
                } else {
                    data.shared.io.store_position(std::ptr::null_mut());
                }
            } else if id == spa::sys::SPA_IO_Clock {
                if !area.is_null()
                    && (size as usize) >= std::mem::size_of::<spa::sys::spa_io_clock>()
                {
                    data.shared.io.store_clock(area.cast());
                } else {
                    data.shared.io.store_clock(std::ptr::null_mut());
                }
            }
        })
        .param_changed(|stream, data, id, param| {
            let Some(param) = param else { return };
            if id == spa::param::ParamType::Props.as_raw() {
                sink_volume::on_props_changed(
                    stream,
                    &data.shared.sink_volume,
                    data.sink_choice(),
                    data.channels,
                    param,
                );
                return;
            }
            if id != spa::param::ParamType::Format.as_raw() {
                return;
            }
            if let Ok((MediaType::Audio, MediaSubtype::Raw)) = format_utils::parse_format(param) {
                let mut info = AudioInfoRaw::new();
                if info.parse(param).is_ok() {
                    if info.channels() > 0 {
                        data.channels = info.channels() as usize;
                    }
                    if !data.is_direct && info.rate() > 0 {
                        let r = info.rate();
                        data.shared.graph_rate.store(r, Ordering::Relaxed);
                        if let Some(format_rate) = &data.format_rate {
                            format_rate.set(Some(r));
                        }
                        if let Some(ref peer) = data.peer_direct {
                            update_stream_format_rate(peer, data.channels as u32, r);
                        }
                    }
                }
            }
        })
        .process(|stream, data| {
            process_sink_buffer(stream, data);
            data.shared
                .cycle_counter(data.is_direct)
                .fetch_add(1, Ordering::Release);
            data.data_efd.signal();
        })
        .register()
        .map_err(PwError::PipeWire)
}

pub(crate) enum TeardownAction {
    Disconnect {
        ack_tx: mpsc::SyncSender<Result<()>>,
    },
    Reconnect {
        config: Box<EngineDriverConfig>,
        last_rate: u32,
        dsp_prod: rtrb::Producer<f32>,
        direct_prod: rtrb::Producer<f32>,
        reply_tx: mpsc::SyncSender<Result<SendRawStream>>,
    },
    Stop,
}

pub(crate) struct PendingTeardown {
    pub(crate) session: PwSession,
    pub(crate) sync_seq: Option<AsyncSeq>,
    pub(crate) meta_dirty_at_teardown: bool,
    pub(crate) action: TeardownAction,
}

pub(crate) struct PendingReconnectSync {
    pub(crate) raw: SendRawStream,
    pub(crate) reply_tx: mpsc::SyncSender<Result<SendRawStream>>,
}

pub(crate) struct PwLoopState {
    pub(crate) session: Option<PwSession>,
    pub(crate) teardown: Option<PendingTeardown>,
    pub(crate) reconnect_sync: Option<PendingReconnectSync>,
    pub(crate) deadline: Option<Instant>,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_pw_loop(
    config: EngineDriverConfig,
    init_rate: u32,
    init_quantum: u32,
    shared: Arc<SharedEngineState>,
    cmd_efd: Arc<EventFd>,
    data_efd: Arc<EventFd>,
    _ctrl_efd: Arc<EventFd>,
    dsp_prod: rtrb::Producer<f32>,
    direct_prod: rtrb::Producer<f32>,
    pw_rx: pw::channel::Receiver<PwMsg>,
    ready_tx: mpsc::SyncSender<Result<SendRawStream>>,
) {
    pw::init();

    let mainloop = match pw::main_loop::MainLoopRc::new(None) {
        Ok(m) => m,
        Err(e) => {
            let _ = ready_tx.send(Err(PwError::PipeWire(e)));
            return;
        }
    };

    let state: Rc<RefCell<PwLoopState>> = Rc::new(RefCell::new(PwLoopState {
        session: None,
        teardown: None,
        reconnect_sync: None,
        deadline: None,
    }));

    let on_done_slot: Rc<RefCell<Option<OnCoreDoneCb>>> = Rc::new(RefCell::new(None));
    let on_core_done = core_done_callback(
        Rc::clone(&state),
        mainloop.clone(),
        Rc::clone(&on_done_slot),
        Arc::clone(&shared),
        Arc::clone(&cmd_efd),
        Arc::clone(&data_efd),
    );
    *on_done_slot.borrow_mut() = Some(Rc::clone(&on_core_done));

    let _fallback_timer = mainloop.loop_().add_timer({
        let st_rc = Rc::clone(&state);
        let mainloop = mainloop.clone();
        let on_done = Rc::clone(&on_core_done);
        let shared = Arc::clone(&shared);
        let cmd_efd = Arc::clone(&cmd_efd);
        let data_efd = Arc::clone(&data_efd);
        move |_exp| {
            on_fallback_timer(&st_rc, &mainloop, &on_done, &shared, &cmd_efd, &data_efd);
        }
    });
    let _ = _fallback_timer.update_timer(
        Some(Duration::from_millis(100)),
        Some(Duration::from_millis(100)),
    );

    let (init_session, raw_stream) = match PwSession::create(
        &mainloop,
        &config,
        init_rate,
        init_quantum,
        &shared,
        &cmd_efd,
        &data_efd,
        dsp_prod,
        direct_prod,
        Rc::clone(&on_core_done),
    ) {
        Ok(v) => v,
        Err(e) => {
            let _ = ready_tx.send(Err(e));
            return;
        }
    };
    state.borrow_mut().session = Some(init_session);

    wait_initial_sync(&state, &mainloop);
    if let Some(ref sess) = state.borrow().session {
        sess.force_initial_synced();
    }
    let _ = ready_tx.send(Ok(raw_stream));

    let _rx_guard = pw_rx.attach(mainloop.loop_(), {
        let mainloop = mainloop.clone();
        let st_rc = Rc::clone(&state);
        let shared = Arc::clone(&shared);
        let cmd_efd = Arc::clone(&cmd_efd);
        let data_efd = Arc::clone(&data_efd);
        let on_done = Rc::clone(&on_core_done);
        move |msg| {
            handle_pw_msg(
                msg, &st_rc, &mainloop, &on_done, &shared, &cmd_efd, &data_efd,
            );
        }
    });

    mainloop.run();

    shutdown(&state);
}

// ------------------------------------------------------ PipeWire loop phases

/// Finish a session's teardown and do what it was for.
fn complete_teardown(
    st_rc: &Rc<RefCell<PwLoopState>>,
    mainloop: &pw::main_loop::MainLoopRc,
    on_done: &OnCoreDoneCb,
    timed_out: bool,
    shared: &Arc<SharedEngineState>,
    cmd_efd: &Arc<EventFd>,
    data_efd: &Arc<EventFd>,
) {
    let taken = {
        let mut st = st_rc.borrow_mut();
        st.deadline = None;
        st.teardown.take()
    };
    let Some(td) = taken else {
        return;
    };
    let remove_restore = !timed_out || !td.meta_dirty_at_teardown;
    if timed_out && td.meta_dirty_at_teardown {
        log::error!(
            "PipeWire teardown sync timed out; preserving settings-restore.json for crash recovery"
        );
    }
    td.session.finish_teardown(remove_restore);
    match td.action {
        TeardownAction::Disconnect { ack_tx } => {
            let res = if timed_out {
                Err(PwError::Init(
                    "PipeWire teardown acknowledgement timed out".into(),
                ))
            } else {
                Ok(())
            };
            let _ = ack_tx.send(res);
        }
        TeardownAction::Reconnect {
            config,
            last_rate,
            dsp_prod,
            direct_prod,
            reply_tx,
        } => create_session_and_reply(
            st_rc,
            mainloop,
            on_done,
            shared,
            cmd_efd,
            data_efd,
            config,
            last_rate,
            dsp_prod,
            direct_prod,
            reply_tx,
        ),
        TeardownAction::Stop => {
            mainloop.quit();
        }
    }
}

/// The core's done callback: finish a teardown its sync completed, or hand a
/// reconnected session over once it synced.
#[allow(clippy::too_many_arguments)]
fn core_done_callback(
    st_rc: Rc<RefCell<PwLoopState>>,
    mainloop: pw::main_loop::MainLoopRc,
    on_done_slot: Rc<RefCell<Option<OnCoreDoneCb>>>,
    shared: Arc<SharedEngineState>,
    cmd_efd: Arc<EventFd>,
    data_efd: Arc<EventFd>,
) -> OnCoreDoneCb {
    let slot_weak = Rc::downgrade(&on_done_slot);
    Rc::new(move |seq: AsyncSeq| {
        let mut teardown_ready = false;
        let mut reconnect_ready: Option<(mpsc::SyncSender<Result<SendRawStream>>, SendRawStream)> =
            None;
        {
            let mut st = st_rc.borrow_mut();
            if let Some(ref td) = st.teardown
                && td.sync_seq == Some(seq)
            {
                teardown_ready = true;
            }
            if st.reconnect_sync.is_some()
                && st.session.as_ref().is_some_and(|s| s.startup_synced.get())
                && let Some(rc) = st.reconnect_sync.take()
            {
                st.deadline = None;
                reconnect_ready = Some((rc.reply_tx, rc.raw));
            }
        }
        if let Some((tx, raw)) = reconnect_ready {
            let _ = tx.send(Ok(raw));
        }
        if teardown_ready
            && let Some(slot_rc) = slot_weak.upgrade()
            && let Some(me) = slot_rc.borrow().clone()
        {
            complete_teardown(&st_rc, &mainloop, &me, false, &shared, &cmd_efd, &data_efd);
        }
    })
}

/// The 100 ms timer: poll the rate recheck, and finish what a deadline
/// holds up.
#[allow(clippy::too_many_arguments)]
fn on_fallback_timer(
    st_rc: &Rc<RefCell<PwLoopState>>,
    mainloop: &pw::main_loop::MainLoopRc,
    on_done: &OnCoreDoneCb,
    shared: &Arc<SharedEngineState>,
    cmd_efd: &Arc<EventFd>,
    data_efd: &Arc<EventFd>,
) {
    if let Some(ref sess) = st_rc.borrow().session {
        let mut tracker = sess.tracker.borrow_mut();
        tracker.poll_rate_recheck();
        tracker.reconcile_latency(Instant::now());
    }
    let expired = st_rc.borrow().deadline.is_some_and(|d| Instant::now() >= d);
    if !expired {
        return;
    }
    let has_teardown = st_rc.borrow().teardown.is_some();
    if has_teardown {
        complete_teardown(st_rc, mainloop, on_done, true, shared, cmd_efd, data_efd);
        return;
    }
    let reconnect = {
        let mut st = st_rc.borrow_mut();
        st.deadline = None;
        if let Some(rc) = st.reconnect_sync.take() {
            if let Some(ref sess) = st.session {
                sess.force_initial_synced();
            }
            Some(rc)
        } else {
            None
        }
    };
    if let Some(rc) = reconnect {
        let _ = rc.reply_tx.send(Ok(rc.raw));
    }
}

/// Wait for initial metadata snapshot + core.sync barrier before advertising
/// readiness, so originals + settings-restore.json are captured cleanly.
fn wait_initial_sync(state: &Rc<RefCell<PwLoopState>>, mainloop: &pw::main_loop::MainLoopRc) {
    let sync_deadline = Instant::now() + Duration::from_millis(1500);
    while Instant::now() < sync_deadline {
        let done = state
            .borrow()
            .session
            .as_ref()
            .is_some_and(|s| s.startup_synced.get());
        if done {
            break;
        }
        mainloop
            .loop_()
            .iterate(pw::loop_::Timeout::Finite(Duration::from_millis(20)));
    }
}

fn handle_pw_msg(
    msg: PwMsg,
    st_rc: &Rc<RefCell<PwLoopState>>,
    mainloop: &pw::main_loop::MainLoopRc,
    on_done: &OnCoreDoneCb,
    shared: &Arc<SharedEngineState>,
    cmd_efd: &Arc<EventFd>,
    data_efd: &Arc<EventFd>,
) {
    match msg {
        PwMsg::ApplyRatePolicy { policy, last_rate } => {
            apply_rate_policy(st_rc, shared, policy, last_rate)
        }
        PwMsg::SinkVolume { follow_changed } => {
            if let Some(ref s) = st_rc.borrow().session {
                s.apply_sink_volume(follow_changed);
            }
        }
        PwMsg::DisconnectAndRestore { ack_tx } => {
            let prev = st_rc.borrow_mut().session.take();
            if let Some(sess) = prev {
                let (sync_seq, meta_dirty) = sess.begin_teardown();
                if sync_seq.is_some() {
                    let mut st = st_rc.borrow_mut();
                    st.teardown = Some(PendingTeardown {
                        session: sess,
                        sync_seq,
                        meta_dirty_at_teardown: meta_dirty,
                        action: TeardownAction::Disconnect { ack_tx },
                    });
                    st.deadline = Some(Instant::now() + Duration::from_millis(600));
                } else {
                    sess.finish_teardown(!meta_dirty);
                    let _ = ack_tx.send(Err(PwError::Init(
                        "PipeWire teardown sync failed before acknowledgement".into(),
                    )));
                }
            } else {
                let _ = ack_tx.send(Ok(()));
            }
        }
        PwMsg::Reconnect {
            config,
            last_rate,
            dsp_prod,
            direct_prod,
            reply_tx,
        } => {
            let prev = st_rc.borrow_mut().session.take();
            if let Some(old) = prev {
                let (sync_seq, meta_dirty) = old.begin_teardown();
                if sync_seq.is_some() {
                    let mut st = st_rc.borrow_mut();
                    st.teardown = Some(PendingTeardown {
                        session: old,
                        sync_seq,
                        meta_dirty_at_teardown: meta_dirty,
                        action: TeardownAction::Reconnect {
                            config,
                            last_rate,
                            dsp_prod,
                            direct_prod,
                            reply_tx,
                        },
                    });
                    st.deadline = Some(Instant::now() + Duration::from_millis(600));
                    return;
                }
                old.finish_teardown(!meta_dirty);
            }

            create_session_and_reply(
                st_rc,
                mainloop,
                on_done,
                shared,
                cmd_efd,
                data_efd,
                config,
                last_rate,
                dsp_prod,
                direct_prod,
                reply_tx,
            );
        }
        PwMsg::Stop => {
            let prev = st_rc.borrow_mut().session.take();
            if let Some(sess) = prev {
                let (sync_seq, meta_dirty) = sess.begin_teardown();
                if sync_seq.is_some() {
                    let mut st = st_rc.borrow_mut();
                    st.teardown = Some(PendingTeardown {
                        session: sess,
                        sync_seq,
                        meta_dirty_at_teardown: meta_dirty,
                        action: TeardownAction::Stop,
                    });
                    st.deadline = Some(Instant::now() + Duration::from_millis(600));
                } else {
                    sess.finish_teardown(!meta_dirty);
                    mainloop.quit();
                }
            } else {
                mainloop.quit();
            }
        }
    }
}

fn apply_rate_policy(
    st_rc: &Rc<RefCell<PwLoopState>>,
    shared: &Arc<SharedEngineState>,
    policy: audivane_protocol::ipc::RatePolicy,
    last_rate: u32,
) {
    if let Some(ref s) = st_rc.borrow().session {
        let mut t = s.tracker.borrow_mut();
        let rates_changed = t.policy.allowed_rates != policy.allowed_rates
            || t.policy.default_rate != policy.default_rate;
        t.policy = policy.clone();
        t.rate_following_disabled = false;
        if rates_changed {
            t.publish_allowed_rates_on_streams();
        }
        let before = t.forced_rate;
        // Never force a rate outside the (device-restricted) set,
        // and move to a native one (never to a rate the engine
        // bypass resampler converts).
        let follow_rate = if policy.allowed_rates.is_empty() {
            last_rate
        } else {
            let native = shared.sink_policies().map(|p| p.dsp_native);
            crate::rate_arbiter::sink_rate(last_rate, &policy, native.as_ref())
        };
        // With following off this is still the default rate,
        // unless the Direct sink had to open at a native rate.
        t.apply_policy_to_metadata(if policy.follow_source {
            Some(follow_rate)
        } else {
            Some(last_rate)
        });
        if t.forced_rate != before {
            t.arbiter.note_switch(Instant::now());
        }
        // The conflict mode may have changed: decide again.
        t.recompute_routing_and_rate();
    }
}

#[allow(clippy::too_many_arguments)]
fn create_session_and_reply(
    st_rc: &Rc<RefCell<PwLoopState>>,
    mainloop: &pw::main_loop::MainLoopRc,
    on_done: &OnCoreDoneCb,
    shared: &Arc<SharedEngineState>,
    cmd_efd: &Arc<EventFd>,
    data_efd: &Arc<EventFd>,
    config: Box<EngineDriverConfig>,
    last_rate: u32,
    dsp_prod: rtrb::Producer<f32>,
    direct_prod: rtrb::Producer<f32>,
    reply_tx: mpsc::SyncSender<Result<SendRawStream>>,
) {
    let q = scaled_quantum(config.quantum, last_rate);
    match PwSession::create(
        mainloop,
        &config,
        last_rate,
        q,
        shared,
        cmd_efd,
        data_efd,
        dsp_prod,
        direct_prod,
        Rc::clone(on_done),
    ) {
        Ok((sess, raw)) => {
            let synced = sess.startup_synced.get();
            let mut st = st_rc.borrow_mut();
            st.session = Some(sess);
            if synced {
                drop(st);
                let _ = reply_tx.send(Ok(raw));
            } else {
                st.reconnect_sync = Some(PendingReconnectSync { raw, reply_tx });
                st.deadline = Some(Instant::now() + Duration::from_millis(1000));
            }
        }
        Err(e) => {
            let _ = reply_tx.send(Err(e));
        }
    }
}

/// Ensure session/restore state is cleaned up even if loop exited early.
fn shutdown(state: &Rc<RefCell<PwLoopState>>) {
    if let Some(td) = state.borrow_mut().teardown.take() {
        td.session.finish_teardown(!td.meta_dirty_at_teardown);
    }
    if let Some(sess) = state.borrow_mut().session.take() {
        let (_seq, meta_dirty) = sess.begin_teardown();
        sess.finish_teardown(!meta_dirty);
    }
}

// ---------------------------------------------------------------- Control thread
