//! The control thread: the open decisions, the engine's negotiation, config
//! updates, release and reacquire, and the wait for a missing device.
//!
//! The audio thread owns the stream, so an open is a request to it
//! ([`RtCmd::Open`]) and a wait for its reply; the chain negotiation (which
//! may take seconds) runs here, then [`RtCmd::Resume`] lets the audio
//! thread play. The bypass fallback ([`open_and_keep`]), the ratio ladders
//! and the rate policies are the platform-neutral ones; there is no graph
//! to move on Windows, so a rate the device cannot play for the route is
//! an error with the reason and what to do instead of a move.
//!
//! The rates each route plays ([`route_rates`]) come from the same open
//! ladder an open lands with, so what players are offered, what status
//! shows and what opens agree.

use crate::endpoint::WINDOWS_ENDPOINT_MAX_RATE;
use crate::rt::{OpenedOutput, Resume, RtCmd, RtEvent};
use crate::shared::Shared;
use crate::stats::StreamWatch;
use crate::system::{CmdEvent, DacError, DacSystem, OpenRequest};
use audivane_io_core::driver::{
    EngineDriverConfig, NegotiatedChain, RatioNegotiator, ReleaseKind, compute_effective_policy,
    engine_probe_rates,
};
use audivane_io_core::lifecycle::{
    BypassHeld, BypassMiss, BypassNote, BypassOpen, DesiredDspConfig, DeviceRates, NegotiatedKey,
    Rungs, bypass_note, negotiated_key, open_and_keep,
};
use audivane_io_core::rate_caps::rate_policies;
use audivane_protocol::ipc::{DeviceCapabilities, EngineState, SinkChoice};
use audivane_protocol::scaled_quantum;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError};
use std::time::{Duration, Instant};

/// How long an open on the audio thread may take before it counts as
/// failed.
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);
/// How often a missing device is looked for.
const PRESENCE_POLL: Duration = Duration::from_secs(1);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(8);

enum OpenFailure<E> {
    Other(String),
    /// The device cannot play the rate for the sink.
    Unplayable(String),
    Absent,
    Device(E),
}

pub(crate) type Reply = SyncSender<Result<(), String>>;

/// Inhibit the reopen heartbeat from release intent through the actual close.
pub(crate) struct ReleaseIntent(Arc<AtomicUsize>);

impl ReleaseIntent {
    pub(crate) fn new(inhibit: &Arc<AtomicUsize>) -> Self {
        inhibit.fetch_add(1, Ordering::AcqRel);
        Self(Arc::clone(inhibit))
    }
}

impl Drop for ReleaseIntent {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

/// Messages to the control thread: the handle's requests and the audio
/// thread's events.
pub(crate) enum CtrlMsg<E> {
    Update {
        config: Box<EngineDriverConfig>,
        force: bool,
    },
    Release(Reply, ReleaseIntent),
    Acquire(Reply),
    Bypass(BypassNote),
    Stop,
    Rt(RtEvent<E>),
}

/// The text a waiting driver shows.
pub(crate) fn waiting_text(device: &str) -> String {
    format!("Waiting for the output device '{device}'")
}

pub(crate) struct Control<S: DacSystem> {
    config: EngineDriverConfig,
    shared: Arc<Shared>,
    rx: Receiver<CtrlMsg<S::Error>>,
    /// The audio thread's events (a lock-free ring; `ctrl_event` wakes).
    events: rtrb::Consumer<RtEvent<S::Error>>,
    ctrl_event: Arc<S::Event>,
    cmds: rtrb::Producer<RtCmd>,
    cmd_event: Arc<S::Event>,
    on_negotiated: Option<RatioNegotiator>,
    desired: DesiredDspConfig,
    held: BypassHeld,
    /// The device the cached probe is for, and what it found.
    caps: Option<(String, Option<DeviceCapabilities>)>,
    /// Messages that came while waiting for the audio thread.
    stash: VecDeque<CtrlMsg<S::Error>>,
    /// Device held by the audio thread, including during an output change.
    holding: Option<String>,
    released: bool,
    missing: bool,
    retry_at: Option<Instant>,
    retry_delay: Duration,
    /// Answered once the first open finished (start-up waits for it).
    started: Option<SyncSender<()>>,
    acquire: Option<Reply>,
    streams: StreamWatch,
    /// The id of the last open or close asked of the audio thread: only
    /// its answer counts (a late answer to an expired request is dropped).
    /// A resume carries the id of the open it plays, so a later open or
    /// close (a release included) makes its `Resumed` stale too.
    request_id: u64,
    /// Audio-thread event drops already logged from the control thread.
    logged_event_drops: u64,
    /// The last open failed (the audio thread runs on its own clock): a
    /// change that may make it playable asks again.
    aborted: bool,
    /// An explicit release yielded the output group (followers closed):
    /// re-armed once the main plays again after an acquire.
    group_yielded: bool,
}

impl<S: DacSystem> Control<S> {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        config: EngineDriverConfig,
        shared: Arc<Shared>,
        rx: Receiver<CtrlMsg<S::Error>>,
        events: rtrb::Consumer<RtEvent<S::Error>>,
        ctrl_event: Arc<S::Event>,
        cmds: rtrb::Producer<RtCmd>,
        cmd_event: Arc<S::Event>,
        on_negotiated: Option<RatioNegotiator>,
        desired: DesiredDspConfig,
        started: SyncSender<()>,
    ) -> Self {
        Self {
            config,
            shared,
            rx,
            events,
            ctrl_event,
            cmds,
            cmd_event,
            on_negotiated,
            desired,
            held: BypassHeld::NONE,
            caps: None,
            stash: VecDeque::new(),
            holding: None,
            released: false,
            missing: false,
            retry_at: None,
            retry_delay: PRESENCE_POLL,
            started: Some(started),
            acquire: None,
            streams: StreamWatch::default(),
            request_id: 0,
            logged_event_drops: 0,
            aborted: false,
            group_yielded: false,
        }
    }

    fn push(&mut self, cmd: RtCmd) {
        let mut cmd = cmd;
        // The ring holds 64 commands and the audio thread drains it every
        // turn: a full ring only waits a moment.
        for _ in 0..2000 {
            match self.cmds.push(cmd) {
                Ok(()) => {
                    self.cmd_event.set();
                    return;
                }
                Err(rtrb::PushError::Full(c)) => {
                    cmd = c;
                    self.cmd_event.set();
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        }
        log::error!("audio thread command ring stayed full; command dropped");
    }

    fn next(&mut self, timeout: Duration) -> Option<CtrlMsg<S::Error>> {
        if let Some(m) = self.stash.pop_front() {
            return Some(m);
        }
        self.recv(timeout)
    }

    /// The next message (the audio thread's events first), waiting at most
    /// `timeout`. Everyone who queues a message sets `ctrl_event` after
    /// it, and both queues are checked before each wait.
    fn recv(&mut self, timeout: Duration) -> Option<CtrlMsg<S::Error>> {
        let until = Instant::now() + timeout;
        loop {
            if let Ok(ev) = self.events.pop() {
                return Some(CtrlMsg::Rt(ev));
            }
            match self.rx.try_recv() {
                Ok(m) => return Some(m),
                Err(TryRecvError::Disconnected) => return Some(CtrlMsg::Stop),
                Err(TryRecvError::Empty) => {}
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            let ms = left.as_millis().clamp(1, u128::from(u32::MAX - 1)) as u32;
            self.ctrl_event.wait(ms);
        }
    }

    fn next_request(&mut self) -> u64 {
        self.request_id += 1;
        self.request_id
    }

    pub(crate) fn run(mut self) {
        // The first open: the audio thread says what the endpoints want.
        self.push(RtCmd::Reopen);
        loop {
            match self.next(Duration::from_millis(500)) {
                Some(CtrlMsg::Stop) => break,
                Some(m) => self.handle(m),
                None => {}
            }
            self.retry_open();
            self.streams.poll(&self.shared);
            self.log_event_drops();
        }
        self.streams.finish(&self.shared);
        self.log_event_drops();
        self.finish();
    }

    fn log_event_drops(&mut self) {
        let total = self.shared.event_drops.load(Ordering::Relaxed);
        if total > self.logged_event_drops {
            let delta = total - self.logged_event_drops;
            self.logged_event_drops = total;
            log::warn!("audio thread event queue dropped {delta} events ({total} total)");
        }
    }

    fn handle(&mut self, m: CtrlMsg<S::Error>) {
        match m {
            CtrlMsg::Update { config, force } => self.on_update(*config, force),
            CtrlMsg::Release(reply, intent) => {
                let r = self.on_release();
                drop(intent);
                let _ = reply.send(r);
            }
            CtrlMsg::Acquire(reply) => self.on_acquire(reply),
            CtrlMsg::Bypass(note) => self.on_bypass(note),
            CtrlMsg::Stop => {}
            CtrlMsg::Rt(ev) => self.on_rt(ev),
        }
    }

    fn on_rt(&mut self, ev: RtEvent<S::Error>) {
        match ev {
            RtEvent::NeedReopen {
                reopen,
                rate,
                sink,
                error,
                fade_in,
            } => {
                if let Some(e) = &error {
                    log::warn!("output device failed: {e}");
                    self.forget_caps();
                }
                if let Some(device) = self.holding.take()
                    && (error.is_some() || device != self.config.device)
                {
                    let kind = if error.as_ref().is_some_and(DacError::is_lost) {
                        ReleaseKind::Lost
                    } else {
                        ReleaseKind::HandOver
                    };
                    self.shared.run_release_hook(kind, &device);
                }
                if self.released {
                    return;
                }
                self.reopen(reopen, rate, sink, fade_in);
            }
            // Only the resume of the current open plays: one that a
            // release, a close or a newer open overtook (its answer may
            // have been kept during that wait) answers nothing.
            RtEvent::Resumed { id } if id == self.request_id && !self.released => {
                self.rearm_group();
                if let Some(reply) = self.acquire.take() {
                    let _ = reply.send(Ok(()));
                }
            }
            RtEvent::Resumed { id } => {
                log::debug!("dropping the stale resume {id}");
            }
            // Answers to requests that expired.
            RtEvent::Opened { .. } | RtEvent::Closed { .. } => {}
        }
    }

    fn finish_start(&mut self) {
        if let Some(tx) = self.started.take() {
            let _ = tx.send(());
        }
    }

    /// Probe the selected device unless it is cached. An empty probe
    /// can mean the endpoint is busy, so try opening it blind.
    fn ensure_caps(&mut self) -> Option<DeviceCapabilities> {
        let device = self.config.device.clone();
        if let Some((d, caps)) = &self.caps
            && *d == device
        {
            return caps.clone();
        }
        let caps = match S::probe(
            &device,
            self.config.min_device_channels(),
            &engine_probe_rates(self.config.max_dsp_ratio),
        ) {
            Ok(c) => {
                let c = self.config.caps_view(&c);
                log::info!("Device '{device}' supports {}", c.summary());
                self.shared
                    .probes
                    .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                (!c.formats.is_empty() || !c.rates.is_empty()).then_some(c)
            }
            Err(e) => {
                log::warn!("Probing '{device}' failed ({e}); trying rates blind");
                None
            }
        };
        self.shared.set_caps(caps.clone());
        self.caps = Some((device, caps.clone()));
        caps
    }

    /// Publish the rate policies for `desired` on the probed device.
    fn publish_policies(&mut self, caps: Option<&DeviceCapabilities>) -> Result<(), String> {
        let eff = compute_effective_policy(&self.config, self.desired, caps)?;
        let p = rate_policies(eff, caps, &self.config.formats, self.desired);
        self.shared.set_policies(Some(p));
        // The rates each route plays on this device (what `try_open`
        // lands), whoever plays now; unknown until the device is probed.
        // Player Direct plays native rates only; the Windows endpoints
        // follow the configured conversion and list rates through
        // 384 kHz.
        // A blind open may succeed, but an empty probe does not
        // establish support for any particular rate.
        let device = DeviceRates::playable(caps, &self.config.formats);
        let (players, windows) = if device.is_some() {
            let lands = |sink, player| {
                let desired = route_desired(self.desired, sink, player);
                let max = if player {
                    u32::MAX
                } else {
                    WINDOWS_ENDPOINT_MAX_RATE
                };
                route_rates(desired, sink, device, max)
            };
            (
                Some([
                    lands(SinkChoice::Dsp, true),
                    lands(SinkChoice::Direct, true),
                ]),
                Some([
                    lands(SinkChoice::Dsp, false),
                    lands(SinkChoice::Direct, false),
                ]),
            )
        } else {
            (None, None)
        };
        if let Ok(mut g) = self.shared.endpoint_rates.lock() {
            // A config change that makes a rate playable (or not) lets the
            // players try again what the DAC refused before.
            if g.lists.is_some() && players.is_some() && g.lists != players {
                g.generation = g.generation.wrapping_add(1);
            }
            g.lists = players;
            g.windows = windows;
        }
        Ok(())
    }

    /// Drop the cached probe, and what the player outputs offer from it:
    /// unknown until the next probe, under a new generation.
    fn forget_caps(&mut self) {
        self.caps = None;
        self.shared.set_caps(None);
        self.shared.set_policies(None);
        if let Ok(mut g) = self.shared.endpoint_rates.lock() {
            g.generation = g.generation.wrapping_add(1);
            g.lists = None;
            g.windows = None;
        }
    }

    /// Open for `rate` and `sink` and negotiate, or say why not.
    fn reopen(&mut self, reopen: u64, rate: u32, sink: SinkChoice, fade_in: bool) {
        *self.shared.open_endpoint_id.lock().unwrap() = None;
        let device = self.config.device.clone();
        // Use one conversion policy throughout the attempt, even if input
        // ownership changes during the device probe.
        let native_only =
            sink == SinkChoice::Direct && self.shared.direct_native_only.load(Ordering::Acquire);
        // Who asked: a player output (it refuses and picks another rate
        // itself) or a Windows input (the user has to change something).
        let player = native_only || self.shared.player_heard_on(sink);
        let result = self.try_open(reopen, rate, sink, fade_in, native_only, player);
        self.retry_at = None;
        match result {
            Ok(()) => {
                self.aborted = false;
                self.missing = false;
                self.retry_delay = PRESENCE_POLL;
                self.shared
                    .device_missing
                    .store(false, std::sync::atomic::Ordering::Release);
            }
            Err(failure) => {
                self.missing = !device.trim().is_empty() && !S::present(&device);
                self.shared
                    .device_missing
                    .store(self.missing, std::sync::atomic::Ordering::Release);
                let transient = matches!(&failure, OpenFailure::Device(e) if e.retry_open())
                    || matches!(failure, OpenFailure::Absent);
                if self.missing || transient {
                    self.forget_caps();
                    let delay = if self.missing {
                        PRESENCE_POLL
                    } else {
                        let delay = self.retry_delay;
                        self.retry_delay = (delay * 2).min(MAX_RETRY_DELAY);
                        delay
                    };
                    self.retry_at = Some(Instant::now() + delay);
                } else {
                    self.retry_delay = PRESENCE_POLL;
                }
                // The device refused the rate or format: players hear it as
                // a refusal of their stream (and pick another rate or
                // output). Other failures (exclusive mode turned off, a
                // broken setup) are not about the rate.
                let unplayable = !self.missing
                    && match &failure {
                        OpenFailure::Unplayable(_) => true,
                        OpenFailure::Device(e) => e.refuses_format(),
                        OpenFailure::Absent | OpenFailure::Other(_) => false,
                    };
                let msg = match failure {
                    OpenFailure::Absent => waiting_text(&device),
                    _ if self.missing => waiting_text(&device),
                    OpenFailure::Other(msg) | OpenFailure::Unplayable(msg) => msg,
                    OpenFailure::Device(error) => error.to_string(),
                };
                log::warn!("cannot open '{device}' for {rate} Hz: {msg}");
                self.shared.set_error(msg.clone());
                self.aborted = true;
                self.push(RtCmd::Aborted {
                    rate,
                    sink,
                    unplayable,
                    native_only,
                });
                if let Some(reply) = self.acquire.take() {
                    let _ = reply.send(Err(msg));
                }
            }
        }
        self.finish_start();
    }

    fn try_open(
        &mut self,
        reopen: u64,
        rate: u32,
        sink: SinkChoice,
        fade_in: bool,
        native_only: bool,
        player: bool,
    ) -> Result<(), OpenFailure<S::Error>> {
        let device = self.config.device.clone();
        if device.trim().is_empty() {
            return Err(OpenFailure::Other("no output device configured".into()));
        }
        if !S::present(&device) {
            return Err(OpenFailure::Absent);
        }
        let caps = self.ensure_caps();
        self.publish_policies(caps.as_ref())
            .map_err(OpenFailure::Other)?;
        let rates = DeviceRates::playable(caps.as_ref(), &self.config.formats);
        let mut desired = if native_only {
            self.desired.native_only()
        } else {
            self.desired
        };
        if desired
            .open_landing(sink, rate, rates, &Rungs::EMPTY)
            .is_none()
        {
            return Err(OpenFailure::Unplayable(cannot_play(
                &device,
                rate,
                sink,
                &self.desired,
                caps.as_ref(),
                player,
            )));
        }
        let quantum = scaled_quantum(self.config.quantum, rate);
        let base_cfg = self.config.clone();
        let base = move |keep| base_cfg.desired_dsp(0).keep_bypass(keep);
        let mut held = self.held;
        let mut opener = RemoteOpen {
            ctl: self,
            reopen,
            sink,
            rate,
            quantum,
            caps: caps.clone(),
            native_only,
            bypass_error: None,
            error: None,
        };
        let opened = open_and_keep(&mut opener, &mut desired, &mut held, base).map_err(|msg| {
            match (opener.error.take(), opener.bypass_error.take()) {
                // The native retry cannot play this rate either. Report
                // the actual conversion failure, preserving loss and busy
                // errors so the normal device recovery still runs.
                (Some(e), Some(reason)) if e.refuses_format() => OpenFailure::Unplayable(reason),
                (Some(e), _) => OpenFailure::Device(e),
                (None, reason) => OpenFailure::Other(reason.unwrap_or(msg)),
            }
        });
        if opened.is_ok() {
            // Direct's native-only open leaves the bypass leg as configured.
            desired.bypass = self.desired.bypass;
            self.desired = desired;
        }
        self.held = held;
        self.push(RtCmd::Desired(self.desired));
        let (opened, (negotiated, key)) = opened?;
        if negotiated.superseded {
            // A newer output request is queued. Close this open before playing it.
            log::info!(
                "the open of '{device}' is superseded by a newer output request; closing it"
            );
            self.close_remote(false);
            return Ok(());
        }
        self.holding = Some(device.clone());
        *self.shared.open_endpoint_id.lock().unwrap() = Some(opened.endpoint_id);
        self.shared.set_open_key(key);
        let (required_seq, hold_error, error) = self.apply_negotiated(negotiated);
        if !hold_error {
            self.shared.clear_error();
        }
        // An acquire is answered with the rebuild's failure (as on Linux);
        // otherwise once the chain is in ([`RtEvent::Resumed`]).
        if let Some(err) = error
            && let Some(reply) = self.acquire.take()
        {
            let _ = reply.send(Err(err));
        }
        log::info!(
            "'{device}' open: {rate} Hz x{}/{} -> {} Hz, {:?}, period {} frames, {:?}",
            opened.negotiation.ratio.up,
            opened.negotiation.ratio.down,
            opened.params.rate,
            opened.params.format,
            opened.params.period_frames,
            sink
        );
        self.push(RtCmd::Resume(Resume {
            // The open it plays was the last request.
            id: self.request_id,
            graph_rate: rate,
            ratio: opened.negotiation.ratio,
            sink,
            desired: self.desired,
            key,
            required_seq,
            hold_error,
            fade_in,
        }));
        Ok(())
    }

    /// A negotiation's outcome into the shared error and warning. Returns
    /// the chain to wait for, whether nothing can play, and the error.
    fn apply_negotiated(&mut self, n: NegotiatedChain) -> (Option<u64>, bool, Option<String>) {
        let generation = n.generation;
        let Some(err) = n.error else {
            self.shared.clear_chain_warning_through(generation);
            return (n.required_chain_seq, false, None);
        };
        if n.fatal {
            log::error!("DSP chain rebuild failed without a usable fallback: {err}");
            self.shared.set_error(err.clone());
        } else {
            log::warn!("DSP chain rebuild failed; playing fallback chain: {err}");
            self.shared.set_chain_warning(err.clone(), generation);
        }
        (n.required_chain_seq, n.fatal, Some(err))
    }

    /// Ask the audio thread to open and wait for its answer, keeping other
    /// messages for later.
    pub(crate) fn open_remote(
        &mut self,
        reopen: u64,
        req: OpenRequest,
    ) -> Result<OpenedOutput, S::Error> {
        let id = self.next_request();
        self.push(RtCmd::Open {
            id,
            reopen,
            req: Box::new(req),
        });
        let until = Instant::now() + OPEN_TIMEOUT;
        loop {
            let left = until.saturating_duration_since(Instant::now());
            match self.recv(left) {
                Some(CtrlMsg::Rt(RtEvent::Opened { id: got, result })) => {
                    if got == id {
                        return result;
                    }
                    log::debug!("dropping the answer to expired open {got}");
                }
                // A stop waits until the open is answered or expires.
                Some(other) => self.stash.push_back(other),
                None => return Err(S::open_timeout()),
            }
        }
    }

    /// Close the audio thread's device and wait for it.
    pub(crate) fn close_remote(&mut self, released: bool) {
        *self.shared.open_endpoint_id.lock().unwrap() = None;
        let id = self.next_request();
        self.push(RtCmd::Close { id, released });
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            let left = until.saturating_duration_since(Instant::now());
            match self.recv(left) {
                Some(CtrlMsg::Rt(RtEvent::Closed { id: got })) if got == id => return,
                // Answers to expired requests, and a hand-back during the
                // close (it needs no reopen).
                Some(CtrlMsg::Rt(
                    RtEvent::Closed { .. } | RtEvent::Opened { .. } | RtEvent::NeedReopen { .. },
                )) => {}
                Some(other) => self.stash.push_back(other),
                None => {
                    log::warn!("the audio thread did not close the device in time");
                    return;
                }
            }
        }
    }

    fn on_update(&mut self, config: EngineDriverConfig, force: bool) {
        let device_changed = config.device != self.config.device;
        let view_changed = config.output_channels != self.config.output_channels
            || config.formats != self.config.formats
            || config.max_dsp_ratio != self.config.max_dsp_ratio;
        if device_changed {
            self.held = BypassHeld::NONE;
            if config.device.trim().is_empty()
                && let Some(device) = self.holding.take()
            {
                self.close_remote(false);
                self.shared.run_release_hook(ReleaseKind::HandOver, &device);
            }
        }
        if device_changed || view_changed {
            self.forget_caps();
            self.retry_at = None;
            self.retry_delay = PRESENCE_POLL;
        }
        S::set_idle_rate(config.rate_policy.default_rate);
        self.config = config;
        self.shared.quantum.store(
            scaled_quantum(
                self.config.quantum,
                self.shared
                    .graph_rate
                    .load(std::sync::atomic::Ordering::Relaxed),
            ),
            std::sync::atomic::Ordering::Relaxed,
        );
        self.desired = self.desired.next(
            self.config.desired_dsp(0).keep_bypass(self.held.keep()),
            force,
        );
        if let Some((d, caps)) = self.caps.clone()
            && d == self.config.device
            && let Err(msg) = self.publish_policies(caps.as_ref())
        {
            log::error!("{msg}");
            self.shared.set_error(msg);
        }
        self.push(RtCmd::Desired(self.desired));
        if self.released || self.config.device.trim().is_empty() {
            return;
        }
        // A failed open is tried again on any change: the new config may
        // make the route playable.
        if device_changed || force || self.aborted {
            self.retry_at = None;
            self.push(RtCmd::Reopen);
        }
    }

    fn on_bypass(&mut self, note: BypassNote) {
        let base_cfg = self.config.clone();
        let base = move |keep| base_cfg.desired_dsp(0).keep_bypass(keep);
        if bypass_note(&mut self.desired, &mut self.held, note, base) {
            self.push(RtCmd::Desired(self.desired));
            if let Some((d, caps)) = self.caps.clone()
                && d == self.config.device
            {
                let _ = self.publish_policies(caps.as_ref());
            }
            // A finished resampler design can make a route that failed to
            // open playable: ask again (an open stream reopens through the
            // audio thread's own check).
            if self.aborted && !self.released {
                self.retry_at = None;
                self.push(RtCmd::Reopen);
            }
        }
    }

    fn on_release(&mut self) -> Result<(), String> {
        self.released = true;
        self.close_remote(true);
        // An acquire still waiting for its open or chain fails now: the
        // release closed what it waited for (a `Resumed` from before the
        // close is stale).
        if let Some(reply) = self.acquire.take() {
            let _ = reply.send(Err("the output was released".into()));
        }
        self.forget_caps();
        if let Some(device) = self.holding.take() {
            self.shared.run_release_hook(ReleaseKind::HandOver, &device);
        }
        // An explicit release frees every DAC: the followers close too,
        // muted ones included, even when the main was not held (waiting
        // for it, or a failed open), and stay closed through edits until
        // an acquire. Reopens for a rate or a device change never do this.
        self.group_yielded = true;
        self.shared
            .run_release_hook(ReleaseKind::YieldGroup, &self.config.device);
        self.missing = false;
        self.retry_at = None;
        self.retry_delay = PRESENCE_POLL;
        self.shared
            .device_missing
            .store(false, std::sync::atomic::Ordering::Release);
        self.shared.set_format(None);
        self.shared.set_state(EngineState::Idle);
        Ok(())
    }

    fn on_acquire(&mut self, reply: Reply) {
        if !self.released && self.holding.is_some() {
            // Held: answered once it can play, never while it cannot.
            match self.shared.state() {
                EngineState::Ready | EngineState::Playing => {
                    self.rearm_group();
                    let _ = reply.send(Ok(()));
                }
                EngineState::Error => {
                    let msg = self
                        .shared
                        .effective_error()
                        .unwrap_or_else(|| "the output is in error".into());
                    let _ = reply.send(Err(msg));
                }
                // Waiting for its chain: answered by `Resumed`.
                _ => {
                    if let Some(old) = self.acquire.replace(reply) {
                        let _ = old.send(Err("superseded by another acquire".into()));
                    }
                }
            }
            return;
        }
        self.released = false;
        self.forget_caps();
        self.retry_at = None;
        self.retry_delay = PRESENCE_POLL;
        if let Some(old) = self.acquire.replace(reply) {
            let _ = old.send(Err("superseded by another acquire".into()));
        }
        self.push(RtCmd::Reopen);
    }

    /// Let the followers run again after an explicit release, once the
    /// main plays (as on Linux, a failed acquire leaves them closed until
    /// the main recovers).
    fn rearm_group(&mut self) {
        if std::mem::take(&mut self.group_yielded) {
            self.shared
                .run_release_hook(ReleaseKind::RearmGroup, &self.config.device);
        }
    }

    fn retry_open(&mut self) {
        let now = Instant::now();
        if self.retry_at.is_none_or(|deadline| now < deadline) {
            return;
        }
        if self.missing {
            if !S::present(&self.config.device) {
                self.retry_at = Some(now + PRESENCE_POLL);
                return;
            }
            log::info!("output device '{}' is back", self.config.device);
            self.retry_delay = PRESENCE_POLL;
        }
        self.retry_at = None;
        self.push(RtCmd::Reopen);
    }

    fn finish(&mut self) {
        self.finish_start();
        if let Some(device) = self.holding.take() {
            self.close_remote(true);
            self.shared.run_release_hook(ReleaseKind::HandOver, &device);
        }
        if let Some(reply) = self.acquire.take() {
            let _ = reply.send(Err("the driver stopped".into()));
        }
    }
}

/// The config a route opens with: player Direct plays native rates only
/// (its players pick another rate), every other route converts as
/// configured. Windows routes never take the player's native-only mode.
fn route_desired(desired: DesiredDspConfig, sink: SinkChoice, player: bool) -> DesiredDspConfig {
    if player && sink == SinkChoice::Direct {
        desired.native_only()
    } else {
        desired
    }
}

/// The engine rates through `max` that `sink` plays on a device that
/// plays `rates`: those whose open ladder lands
/// ([`DesiredDspConfig::open_landing`], the check `try_open` makes). The
/// ladder already keeps to the pairs the chain (or the bypass resampler)
/// builds for; the configured allowed rates are no limit here.
fn route_rates(
    desired: DesiredDspConfig,
    sink: SinkChoice,
    rates: Option<DeviceRates>,
    max: u32,
) -> Vec<u32> {
    audivane_protocol::ALLOWED_RATES
        .iter()
        .copied()
        .filter(|&r| {
            r <= max
                && desired
                    .open_landing(sink, r, rates, &Rungs::EMPTY)
                    .is_some()
        })
        .collect()
}

/// Why `sink` cannot play `rate` on the device (no ladder entry lands),
/// and what to do. A player output hears the refusal and picks another
/// rate; a Windows input cannot be told, so the text says what to change.
fn cannot_play(
    device: &str,
    rate: u32,
    sink: SinkChoice,
    desired: &DesiredDspConfig,
    caps: Option<&DeviceCapabilities>,
    player: bool,
) -> String {
    let supports = caps.map_or_else(|| "unknown".into(), |c| c.summary());
    let direct = sink == SinkChoice::Direct;
    let endpoint = if direct {
        "Direct (Audivane)"
    } else {
        "DSP (Audivane)"
    };
    let set_rate =
        format!("set the app or the {endpoint} format in Windows to a rate the device plays");
    if !desired.is_bypass(sink) {
        let fix = if player {
            String::new()
        } else {
            format!(
                ". Change the app's rate or the {endpoint} format in Windows, or choose another output device"
            )
        };
        return format!(
            "'{device}' cannot play {rate} Hz at any allowed ratio (device supports {supports}){fix}"
        );
    }
    let who = match (direct, player) {
        (true, true) => "Audivane Direct",
        (true, false) => "Direct (Audivane)",
        (false, _) => "With DSP off, Audivane",
    };
    let fix = match (player, direct, desired.bypass.engine) {
        (true, true, _) => {
            "Play to Audivane DSP, or play the source at a rate the device takes".to_string()
        }
        (true, false, _) => {
            "Turn DSP on, or play the source at a rate the device takes".to_string()
        }
        (false, true, true) => format!(
            "The engine cannot convert it for this device. Play to DSP (Audivane), or {set_rate}"
        ),
        (false, false, true) => {
            format!("The engine cannot convert it for this device. Turn DSP on, or {set_rate}")
        }
        (false, true, false) => {
            format!("Turn on engine conversion, play to DSP (Audivane), or {set_rate}")
        }
        (false, false, false) => format!("Turn on engine conversion or DSP, or {set_rate}"),
    };
    format!(
        "{who} cannot play {rate} Hz on '{device}': the device does not play it natively (device supports {supports}). {fix}"
    )
}

/// [`BypassOpen`] over the audio thread's open.
struct RemoteOpen<'a, S: DacSystem> {
    ctl: &'a mut Control<S>,
    reopen: u64,
    sink: SinkChoice,
    rate: u32,
    quantum: u32,
    caps: Option<DeviceCapabilities>,
    /// Player Direct: every attempt, a fallback's included, plays native
    /// rates only.
    native_only: bool,
    bypass_error: Option<String>,
    error: Option<S::Error>,
}

impl<S: DacSystem> RemoteOpen<'_, S> {
    fn route(&self, desired: DesiredDspConfig) -> DesiredDspConfig {
        if self.native_only {
            desired.native_only()
        } else {
            desired
        }
    }
}

impl<S: DacSystem> BypassOpen for RemoteOpen<'_, S> {
    type Output = OpenedOutput;
    type Negotiated = (NegotiatedChain, NegotiatedKey);

    fn open(
        &mut self,
        _previous: Option<Self::Output>,
        desired: DesiredDspConfig,
    ) -> Result<Self::Output, String> {
        let desired = self.route(desired);
        let c = &self.ctl.config;
        let req = OpenRequest {
            device: c.device.clone(),
            graph_rate: self.rate,
            ladder: desired.ratio_ladder_for(self.sink, self.rate, self.caps.as_ref(), &c.formats),
            quantum: self.quantum,
            formats: c.formats.clone(),
            caps: self.caps.clone(),
            channels: c.channels.max(1),
            channel_map: c.channel_map(),
        };
        // The open replaces the previous one on the audio thread.
        self.ctl.open_remote(self.reopen, req).map_err(|error| {
            let msg = error.to_string();
            self.error = Some(error);
            msg
        })
    }

    fn negotiate(
        &mut self,
        out: &Self::Output,
        desired: DesiredDspConfig,
    ) -> (Self::Negotiated, Option<BypassMiss>) {
        let desired = self.route(desired);
        let params = out.params;
        let ro = &out.negotiation;
        let c = &self.ctl.config;
        let session = self
            .ctl
            .shared
            .playback_session
            .load(std::sync::atomic::Ordering::Acquire);
        let key = negotiated_key(
            desired,
            self.sink,
            self.rate,
            DeviceRates::playable(self.caps.as_ref(), &c.formats),
            ro,
        )
        .with_session(session)
        .with_period(params.period_frames);
        let negotiated = self
            .ctl
            .on_negotiated
            .as_ref()
            .map(|cb| cb(c, self.rate, ro.ratio, self.sink, params.format, &key))
            .unwrap_or_default();
        let miss = negotiated.bypass_miss(self.rate, params.rate);
        if let Some(m) = miss {
            self.bypass_error.clone_from(&negotiated.error);
            log::info!(
                "{} Hz to {} Hz: the engine's resampler {}; opening at x1 instead",
                m.input,
                m.output,
                if m.pending {
                    "is still being designed"
                } else {
                    "cannot be built"
                }
            );
        }
        ((negotiated, key), miss)
    }

    fn dsp_miss(&self, out: &Self::Output, result: &Self::Negotiated) -> Option<(u32, u32)> {
        result
            .0
            .dsp_miss(self.rate, out.negotiation.ratio, self.sink)
    }

    fn republish(&mut self, desired: DesiredDspConfig) {
        self.ctl.desired = desired;
        let caps = self.caps.clone();
        let _ = self.ctl.publish_policies(caps.as_ref());
    }
}
