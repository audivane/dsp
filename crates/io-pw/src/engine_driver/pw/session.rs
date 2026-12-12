//! PipeWire connection, sink stream callbacks and listener lifetimes.

use super::super::rt::graph::process_sink_buffer;
use super::super::{
    EngineDriverConfig, PW_DAC_GROUP, PW_DIRECT_SESSION_PRIORITY, PW_DSP_SESSION_PRIORITY,
    PW_STREAM_DRIVER_PRIORITY, SendRawStream, SharedEngineState,
};
use super::registry::{
    RegistryTracker, allowed_rates_prop, connect_both_streams, node_latency,
    register_registry_listener, update_stream_format_rate,
};
use crate::clock::EventFd;
use crate::error::{PwError, Result};
use crate::sink_volume;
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
use std::sync::Arc;
use std::sync::atomic::Ordering;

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

/// Owns the objects for one PipeWire connection on the PipeWire thread.
pub(super) struct PwSession {
    pub(super) tracker: Rc<RefCell<RegistryTracker>>,
    startup_synced: Rc<Cell<bool>>,
    pending_init_sync: Rc<Cell<Option<AsyncSeq>>>,
    dead: Rc<Cell<bool>>,
    // Drop listener handles before their streams, registry and core.
    _core_listener: pw::core::Listener,
    _reg_listener: pw::registry::Listener,
    _dsp_listener: pw::stream::StreamListener<StreamSideData>,
    _direct_listener: pw::stream::StreamListener<StreamSideData>,
    dsp_stream: pw::stream::StreamRc,
    direct_stream: pw::stream::StreamRc,
    channels: usize,
    shared: Arc<SharedEngineState>,
    _registry: pw::registry::RegistryRc,
    core: pw::core::CoreRc,
    _context: pw::context::ContextRc,
}

impl PwSession {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn create(
        mainloop: &pw::main_loop::MainLoopRc,
        config: &EngineDriverConfig,
        init_rate: u32,
        init_quantum: u32,
        shared: &Arc<SharedEngineState>,
        cmd_efd: &Arc<EventFd>,
        data_efd: &Arc<EventFd>,
        dsp_prod: rtrb::Producer<f32>,
        direct_prod: rtrb::Producer<f32>,
        on_core_done: OnCoreDoneCb,
    ) -> Result<(Self, SendRawStream)> {
        let context = crate::rt_context::new_context(mainloop).map_err(PwError::PipeWire)?;
        let core = context.connect_rc(None).map_err(PwError::PipeWire)?;
        Self::create_on_core(
            context,
            core,
            config,
            init_rate,
            init_quantum,
            shared,
            cmd_efd,
            data_efd,
            dsp_prod,
            direct_prod,
            on_core_done,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn create_on_core(
        context: pw::context::ContextRc,
        core: pw::core::CoreRc,
        config: &EngineDriverConfig,
        init_rate: u32,
        init_quantum: u32,
        shared: &Arc<SharedEngineState>,
        cmd_efd: &Arc<EventFd>,
        data_efd: &Arc<EventFd>,
        dsp_prod: rtrb::Producer<f32>,
        direct_prod: rtrb::Producer<f32>,
        on_core_done: OnCoreDoneCb,
    ) -> Result<(Self, SendRawStream)> {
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

        let pending_init_sync = Rc::new(Cell::new(None::<AsyncSeq>));
        let startup_synced = Rc::new(Cell::new(false));

        let dead = Rc::new(Cell::new(false));
        let generation = shared.pipewire_loss.load(Ordering::Acquire);
        let core_listener = register_core_listener(
            &core,
            &tracker,
            &pending_init_sync,
            &startup_synced,
            &on_core_done,
            &dead,
            data_efd,
        );
        let reg_listener = register_registry_listener(
            &core,
            &registry,
            &tracker,
            &pending_init_sync,
            &startup_synced,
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
            StreamSideData {
                is_direct: false,
                volume_asserted: false,
                channels: channels as usize,
                peer_direct: Some(direct_stream.clone()),
                format_rate: Some(Rc::clone(&tracker.borrow().format_rate)),
                shared: Arc::clone(shared),
                cmd_efd: Arc::clone(cmd_efd),
                data_efd: Arc::clone(data_efd),
                prod: dsp_prod,
            },
        )?;
        let direct_listener = register_stream_callbacks(
            &direct_stream,
            StreamSideData {
                is_direct: true,
                volume_asserted: false,
                channels: channels as usize,
                peer_direct: None,
                format_rate: None,
                shared: Arc::clone(shared),
                cmd_efd: Arc::clone(cmd_efd),
                data_efd: Arc::clone(data_efd),
                prod: direct_prod,
            },
        )?;
        connect_both_streams(&dsp_stream, &direct_stream, channels, &config.rate_policy)?;
        let raw = NonNull::new(dsp_stream.as_raw_ptr()).expect("dsp stream non-null");

        Ok((
            Self {
                tracker,
                startup_synced,
                pending_init_sync,
                dead,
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
            SendRawStream(raw, generation),
        ))
    }

    pub(super) fn is_dead(&self) -> bool {
        self.dead.get()
    }

    pub(super) fn startup_synced(&self) -> bool {
        self.startup_synced.get()
    }

    /// Show the engine's volume on both sinks (or release them).
    pub(super) fn apply_sink_volume(&self, follow_changed: bool) {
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

    pub(super) fn begin_teardown(&self) -> Option<AsyncSeq> {
        // Registry events and the startup sync may still arrive before
        // teardown is acknowledged. Keep them from writing new clock policy.
        self.tracker.borrow_mut().stop_metadata_writes();
        let _ = self.direct_stream.disconnect();
        let _ = self.dsp_stream.disconnect();
        clear_graph_state(&self.shared);
        self.tracker.borrow_mut().restore_metadata();
        self.core.sync(0).ok()
    }

    pub(super) fn has_pending_startup_sync(&self) -> bool {
        self.pending_init_sync.get().is_some()
    }

    pub(super) fn finish_teardown(self, acknowledged: bool) {
        let tracker = self.tracker.borrow();
        if acknowledged && !self.dead.get() && tracker.meta_tracker.is_snapshot_synced() {
            tracker.meta_tracker.remove_restore_file();
        }
    }
}

#[cfg(test)]
impl PwSession {
    pub(super) fn local_with_clock_policy(
        mainloop: &pw::main_loop::MainLoopRc,
        config: &EngineDriverConfig,
        shared: &Arc<SharedEngineState>,
        event: &Arc<EventFd>,
        journal: std::path::PathBuf,
    ) -> (Self, SendRawStream, std::os::unix::net::UnixStream) {
        use crate::metadata::MetadataTracker;
        use std::os::unix::net::UnixStream;

        let context = pw::context::ContextRc::new(mainloop, None).unwrap();
        let (client, peer) = UnixStream::pair().unwrap();
        let core = context.connect_fd_rc(client.into(), None).unwrap();
        let (session, raw) = Self::create_on_core(
            context,
            core,
            config,
            config.rate_policy.default_rate,
            config.quantum,
            shared,
            event,
            event,
            rtrb::RingBuffer::new(8).0,
            rtrb::RingBuffer::new(8).0,
            Rc::new(|_| {}),
        )
        .unwrap();
        RegistryTracker::track_settings(
            &session.tracker,
            1,
            session
                .core
                .create_object("metadata", &pw::properties::PropertiesBox::new())
                .unwrap(),
        );
        let mut tracker = session.tracker.borrow_mut();
        tracker.meta_tracker = MetadataTracker::with_path(journal);
        tracker.meta_tracker.on_property(
            0,
            Some("clock.force-rate"),
            Some("Spa:String:JSON"),
            Some("0"),
        );
        assert!(!tracker.complete_startup_sync(&session.startup_synced));
        assert!(tracker.meta_tracker.is_dirty());
        drop(tracker);
        session.pending_init_sync.set(None);
        (session, raw, peer)
    }
}

pub(in crate::engine_driver) fn record_connection_loss(
    shared: &SharedEngineState,
    dead: &Cell<bool>,
    id: u32,
    result: i32,
) -> bool {
    if !crate::reconnect::is_connection_loss(id, result) || dead.replace(true) {
        return false;
    }
    shared.pipewire_loss.fetch_add(1, Ordering::AcqRel);
    shared.clear_pipewire_stream_error();
    clear_graph_state(shared);
    true
}

pub(super) fn clear_graph_state(shared: &SharedEngineState) {
    shared.active_sink.store(0, Ordering::Release);
    shared.direct_streaming.store(false, Ordering::Release);
    shared.dsp_streaming.store(false, Ordering::Release);
    shared.driving.store(false, Ordering::Release);
    shared
        .direct_node_id
        .store(pw::constants::ID_ANY, Ordering::Release);
    shared
        .dsp_node_id
        .store(pw::constants::ID_ANY, Ordering::Release);
    shared.direct_has_links.store(false, Ordering::Release);
    shared.dsp_has_links.store(false, Ordering::Release);
    shared.direct_client_running.store(false, Ordering::Release);
    shared.dsp_client_running.store(false, Ordering::Release);
    shared.io.clear_all();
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

pub(super) type OnCoreDoneCb = Rc<dyn Fn(AsyncSeq)>;

fn register_core_listener(
    core: &pw::core::CoreRc,
    tracker: &Rc<RefCell<RegistryTracker>>,
    pending_init_sync: &Rc<Cell<Option<AsyncSeq>>>,
    startup_synced: &Rc<Cell<bool>>,
    on_core_done: &OnCoreDoneCb,
    dead: &Rc<Cell<bool>>,
    data_efd: &Arc<EventFd>,
) -> pw::core::Listener {
    let tracker_done = Rc::clone(tracker);
    let init_sync_done = Rc::clone(pending_init_sync);
    let synced_done = Rc::clone(startup_synced);
    let on_core_done_cb = Rc::clone(on_core_done);
    let tracker_info = Rc::clone(tracker);
    let core_done = core.downgrade();
    let dead_done = Rc::clone(dead);
    let shared = Arc::clone(&tracker.borrow().shared);
    let cmd_efd = Arc::clone(&tracker.borrow().cmd_efd);
    let dead = Rc::clone(dead);
    let data_efd = Arc::clone(data_efd);
    core.add_listener_local()
        .info(move |info| {
            tracker_info
                .borrow_mut()
                .meta_tracker
                .set_server_cookie(info.cookie());
        })
        .error(move |id, _seq, res, message| {
            if !record_connection_loss(&shared, &dead, id, res) {
                return;
            }
            log::warn!("PipeWire driver connection lost: {message}");
            cmd_efd.signal();
            data_efd.signal();
        })
        .done(move |id, seq| {
            if id != pw::core::PW_ID_CORE || dead_done.get() {
                return;
            }
            if init_sync_done.get() == Some(seq) {
                if tracker_done
                    .borrow_mut()
                    .complete_startup_sync(&synced_done)
                {
                    if let Some(core) = core_done.upgrade()
                        && let Ok(seq) = core.sync(0)
                    {
                        init_sync_done.set(Some(seq));
                    }
                    // If sync fails, keep the pending marker so teardown
                    // times out and leaves the journal for the next session.
                    return;
                }
                init_sync_done.set(None);
            }
            on_core_done_cb(seq);
        })
        .register()
}

/// Register one sink's callbacks. The listener owns the callback data and
/// its ring producer until it is dropped.
fn register_stream_callbacks(
    stream: &pw::stream::StreamRc,
    data: StreamSideData,
) -> Result<pw::stream::StreamListener<StreamSideData>> {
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
                    if !data.shared.pipewire_reconnecting() {
                        data.shared.set_error(format!("PipeWire sink error: {msg}"));
                    }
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
