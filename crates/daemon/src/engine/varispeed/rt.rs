//! The stage's slot in the RT processor.

use super::MAX_STAGE_CHANNELS;
use super::applied::VarispeedApplied;
use super::fade::SourceFade;
use super::stage::{
    Issued, STAGE_FADE_MS, Scheduled, Stage, clamp_limit, limit_stage, speed_stage,
};
use crate::engine::tee::{StageView, VsCommand};
use audivane_dsp_core::time::tempo::TempoStretch;
use audivane_dsp_core::time::varispeed::{self as vsp, Varispeed};
use audivane_io_core::varispeed::rt::VarispeedPort;
use std::f64::consts::PI;
use std::sync::Arc;
use std::sync::atomic::Ordering;

/// Source frames a stage call can take (`2n + 1` at the largest call).
const MAX_SRC_FRAMES: usize = 2 * vsp::MAX_FRAMES + 2;

/// Retired stages the RT thread can hold when the recycle queue is full.
const STASH: usize = 2;

/// The longest fade (and source look-ahead), frames: 5 ms at 768 kHz.
const MAX_HOLD: usize = 3_840;

/// The most source a switch from varispeed to the stretch carries over
/// (the varispeed stage's own delay in source frames: about 230 at 48 kHz
/// and 1×, ×16 at 768 kHz and ×2 at 2×).
const MAX_CARRY: usize = 8_192;

/// The speed cap while a follower plays: a
/// follower applies `v·(1 + ε)` with `|ε|` up to 0.2 %, which must stay
/// within the stage's 2.0.
pub const FOLLOWED_MAX_SPEED: f64 = 1.996;

/// What the control side sends the RT slot.
pub enum VarispeedRtCmd {
    /// A stage built off the RT thread for a graph rate and channel count.
    Install(Box<Varispeed>),
    /// The key-locked stretch, built the same way (Keep pitch on). It
    /// replaces a playing varispeed stage under a fade, and the reverse
    /// ([`StopKind::Switch`]).
    InstallStretch(Box<TempoStretch>),
    /// Retire the stage (under a fade while it plays).
    Disable,
}

/// Why a playing stage stops under a fade.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopKind {
    /// Disabled: the stage retires.
    Retire,
    /// DSP off: the stage stays (stale); the processor applies the toggle.
    Suspend,
    /// Keep pitch toggled: the stage of the other kind waiting in the slot
    /// starts at the fade's end, at the driver's speed, from silence (the
    /// new stage's delay is the gap).
    Switch,
}

impl StopKind {
    /// Which of two stops wins: a retirement, then a suspend (its end
    /// still installs a waiting stage, stale), then a switch.
    fn rank(self) -> u8 {
        match self {
            Self::Retire => 2,
            Self::Suspend => 1,
            Self::Switch => 0,
        }
    }
}

/// Where the slot is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// No stage.
    Off,
    /// A stage just (re)started while playing: the raw block plays on for
    /// `lead` frames (the stage's delay, while its output is silent), then
    /// fades out over `F` frames as the stage's faded-in source comes out.
    Enabling { pos: usize, lead: usize },
    /// The stage plays.
    On,
    /// The stage's output fades out over `F` frames, then it stops.
    ///
    /// `end`: the fade and then silence until the stop applies. After the
    /// stretch, the alignment delay still holds that much of its output
    /// (`VarispeedRt::set_post_delay`), which must play out before the
    /// stop changes what the delay is fed (its history restarts).
    Fading {
        pos: usize,
        kind: StopKind,
        end: usize,
    },
}

impl Phase {
    fn code(self) -> u8 {
        match self {
            Self::Off => 0,
            Self::Enabling { .. } => 1,
            Self::On => 2,
            Self::Fading { .. } => 3,
        }
    }
}

/// The stage's buffers, moved out of the slot while a block uses them (a
/// `Vec` move, no allocation), so the processor can lend them to its
/// chains while it calls its own methods.
#[derive(Default)]
pub struct StageBuffers {
    /// Planar stage output (the chains' input), `n` frames.
    pub out: Vec<Vec<f64>>,
    /// The same, interleaved `f32`, for the input meter and the pre
    /// spectrum (what the chains hear).
    pub tap: Vec<f32>,
    src: Vec<Vec<f64>>,
    /// The last [`MAX_CARRY`] source frames varispeed's stage took (a ring,
    /// `hist_w` written in all): a switch to the stretch starts with the
    /// ones it had not played yet.
    hist: Vec<Vec<f64>>,
    hist_w: usize,
}

/// The stage's slot in the RT processor (see the module docs).
pub struct VarispeedRt {
    stage: Option<Stage>,
    /// The stage of the other kind a Keep pitch toggle installs once the
    /// playing one has faded out ([`StopKind::Switch`]).
    next: Option<Stage>,
    /// The stage kind changed (a switch or an install of the other kind):
    /// the tee's domain changes (taken by the processor).
    switched: bool,
    phase: Phase,
    rx: Option<rtrb::Consumer<VarispeedRtCmd>>,
    recycle: Option<rtrb::Producer<Box<Varispeed>>>,
    /// Retired stretches (Keep pitch); without it they wait in the stash.
    stretch_recycle: Option<rtrb::Producer<Box<TempoStretch>>>,
    stash: [Option<Stage>; STASH],
    applied: Arc<VarispeedApplied>,
    wanted: bool,
    /// The latched call: `(n, n_src)`.
    planned: Option<(usize, usize)>,
    valid: usize,
    underfeed: bool,
    source: SourceFade,
    /// A block ran without the stage while it was on (Direct, DSP off):
    /// its history is stale, so it restarts when it runs again.
    stale: bool,
    /// The last block ran through the stage.
    ran: bool,
    /// The last block played the DSP sink's raw block (the stage did not
    /// run): a restart fades that block out under the stage's fade-in.
    raw_audible: bool,
    /// A stop waits for the driver to size the next pull for a raw one;
    /// `stop_armed` once it has (the next plan starts the fade).
    stop: Option<StopKind>,
    stop_armed: bool,
    /// The processor fades its output before a switch that drops the
    /// stage with the chain ([`Self::prepare_cut`]): the driver sizes the
    /// next pulls for raw ones, and [`Self::cut`] stops the stage.
    cut_pending: bool,
    /// The stage stopped under its fade-out (taken by the processor, which
    /// fades the raw block in and applies a deferred DSP toggle).
    stopped: Option<StopKind>,
    /// Fade length at the stage's rate, frames, and the source look-ahead.
    fade: usize,
    /// Source the look-ahead holds beyond the fade length: what varispeed's
    /// stage had taken but not played when the stretch replaced it.
    carry: usize,
    /// Frames the alignment delay holds after the stretch (multi-device):
    /// a stop of the stretch waits for them ([`Phase::Fading`]).
    post_delay: usize,
    /// The driver's last cap, speed and ramp, applied to every stage
    /// installed.
    limit: f64,
    speed: f64,
    ramp_ms: f64,
    bufs: StageBuffers,
    /// Source frames the stage has taken since its last restart (the tee
    /// maps its positions from them).
    fed: u64,
    issued: Issued,
    /// Multi-device: output frames a command waits before the stage
    /// applies it, logged at once at the position it applies at, so every
    /// follower has the entry before its own stage gets there (0: commands
    /// apply from the next call, as without followers).
    lead: usize,
    /// A follower is attached: the cap is at most [`FOLLOWED_MAX_SPEED`].
    followed: bool,
    /// Output frames the stage has run since its last restart.
    outs: u64,
    sched: Option<Scheduled>,
}

impl VarispeedRt {
    /// A slot that never gets a stage (no queues, no buffers).
    pub fn inert() -> Self {
        Self::build(None, None, Arc::default(), 0)
    }

    /// A slot fed by `rx`, retiring stages into `recycle`, for up to
    /// `channels` channels (buffers allocated here, off the RT thread).
    pub fn new(
        rx: rtrb::Consumer<VarispeedRtCmd>,
        recycle: rtrb::Producer<Box<Varispeed>>,
        applied: Arc<VarispeedApplied>,
        channels: usize,
    ) -> Self {
        Self::build(Some(rx), Some(recycle), applied, channels)
    }

    fn build(
        rx: Option<rtrb::Consumer<VarispeedRtCmd>>,
        recycle: Option<rtrb::Producer<Box<Varispeed>>>,
        applied: Arc<VarispeedApplied>,
        channels: usize,
    ) -> Self {
        let ch = channels.min(MAX_STAGE_CHANNELS);
        let rt = Self {
            stage: None,
            next: None,
            switched: false,
            phase: Phase::Off,
            rx,
            recycle,
            stretch_recycle: None,
            stash: std::array::from_fn(|_| None),
            applied,
            wanted: false,
            planned: None,
            valid: 0,
            underfeed: false,
            source: SourceFade::open(1),
            stale: false,
            ran: false,
            raw_audible: false,
            stop: None,
            stop_armed: false,
            cut_pending: false,
            stopped: None,
            fade: 1,
            carry: 0,
            post_delay: 0,
            limit: vsp::MAX_SPEED,
            speed: 1.0,
            ramp_ms: 0.0,
            bufs: StageBuffers {
                out: (0..ch).map(|_| vec![0.0; vsp::MAX_FRAMES]).collect(),
                tap: vec![0.0; vsp::MAX_FRAMES * ch],
                src: (0..ch)
                    .map(|_| vec![0.0; MAX_SRC_FRAMES + MAX_HOLD + MAX_CARRY])
                    .collect(),
                hist: (0..ch).map(|_| vec![0.0; MAX_CARRY]).collect(),
                hist_w: 0,
            },
            fed: 0,
            issued: Issued::default(),
            lead: 0,
            followed: false,
            outs: 0,
            sched: None,
        };
        rt.publish();
        rt
    }

    /// Where retired stretches go (built off-RT with the slot).
    pub fn with_stretch_recycle(mut self, tx: rtrb::Producer<Box<TempoStretch>>) -> Self {
        self.stretch_recycle = Some(tx);
        self
    }

    /// The installed stage is the stretch (Keep pitch).
    pub fn is_stretch(&self) -> bool {
        self.stage.as_ref().is_some_and(Stage::is_stretch)
    }

    /// The stage kind changed since the last call: the stretch writes the
    /// tee in its own (stretched) domain, so the tee restarts.
    pub fn take_switched(&mut self) -> bool {
        std::mem::take(&mut self.switched)
    }

    /// The applied-state handle.
    pub fn applied(&self) -> Arc<VarispeedApplied> {
        Arc::clone(&self.applied)
    }

    /// Retired stages still held on the RT thread (tests, diagnostics).
    pub fn stash_len(&self) -> usize {
        self.stash.iter().filter(|s| s.is_some()).count()
    }

    fn retire(&mut self, stage: Stage) {
        self.applied.retired.fetch_add(1, Ordering::Relaxed);
        self.flush_stash();
        let Some(stage) = self.push_recycle(stage) else {
            return;
        };
        for slot in &mut self.stash {
            if slot.is_none() {
                *slot = Some(stage);
                return;
            }
        }
        // Both full: never free on the RT thread.
        debug_assert!(false, "varispeed recycle queue and stash full");
        std::mem::forget(stage);
    }

    /// Into its recycle queue; the stage back when that is full (or there
    /// is none).
    fn push_recycle(&mut self, stage: Stage) -> Option<Stage> {
        match stage {
            Stage::Core(st) => match self.recycle.as_mut() {
                Some(tx) => match tx.push(st) {
                    Ok(()) => None,
                    Err(rtrb::PushError::Full(st)) => Some(Stage::Core(st)),
                },
                None => Some(Stage::Core(st)),
            },
            Stage::Stretch(st) => match self.stretch_recycle.as_mut() {
                Some(tx) => match tx.push(st) {
                    Ok(()) => None,
                    Err(rtrb::PushError::Full(st)) => Some(Stage::Stretch(st)),
                },
                None => Some(Stage::Stretch(st)),
            },
        }
    }

    fn flush_stash(&mut self) {
        for i in 0..STASH {
            if let Some(s) = self.stash[i].take() {
                self.stash[i] = self.push_recycle(s);
            }
        }
    }

    /// Room to retire one more stage without dropping it here, two while a
    /// stage waits to switch in (a command can retire it with the playing
    /// one).
    fn can_retire(&self) -> bool {
        let free = self.stash.iter().filter(|s| s.is_none()).count();
        let core = self.recycle.as_ref().map_or(0, |tx| tx.slots());
        let queued = match self.stretch_recycle.as_ref() {
            Some(tx) => core.min(tx.slots()),
            None => core,
        };
        free + queued >= if self.next.is_some() { 2 } else { 1 }
    }

    /// The source look-ahead, frames (the fade length, within the buffers).
    fn hold(&self) -> usize {
        self.fade.min(MAX_HOLD) + self.carry
    }

    /// Multi-device: the alignment delay's length after the stretch, frames
    /// (the most it holds, its fades included).
    pub fn set_post_delay(&mut self, frames: usize) {
        self.post_delay = frames;
    }

    /// Silence a stop of the stage plays after its fade before it applies:
    /// the alignment delay's, after the stretch (none after varispeed's
    /// stage, which the delay precedes).
    fn drain(&self) -> usize {
        if self.is_stretch() {
            self.post_delay
        } else {
            0
        }
    }

    /// A (re)start from the raw block. With the stretch, the raw block's
    /// fade-out frames are not given to the stretch as well (its output
    /// plays them 135 ms later): its source fades in after them.
    fn start_enabling(&mut self) {
        self.phase = self.enabling();
        if self.is_stretch() {
            self.source.mute = self.fade;
        }
    }

    /// Hold at `speed` (capped) with no history and the source faded in.
    fn restart_at(&mut self, speed: Option<f64>) {
        self.carry = 0;
        let fade = self.fade;
        let cap = self.cap();
        if let Some(st) = self.stage.as_mut() {
            st.set_speed_limit(cap);
            let s = speed
                .unwrap_or(self.speed)
                .clamp(vsp::MIN_SPEED, vsp::MAX_SPEED);
            let _ = st.set_speed(s, 0.0);
            st.reset();
            self.issued.reset_to(VsCommand::Reset {
                speed: s,
                limit: st.speed_limit(),
                ramp_ms: 0.0,
            });
        }
        self.fed = 0;
        self.outs = 0;
        self.sched = None;
        let hold = self.hold();
        for c in &mut self.bufs.src {
            c[..hold].fill(0.0);
        }
        self.source = SourceFade::open(fade);
        self.source.restart();
        self.planned = None;
        self.stale = false;
    }

    /// Drain the control queue (RT, from `poll_updates`). `streaming`: the
    /// DAC plays; `full`: the DSP chain plays.
    pub fn poll_cmds(&mut self, streaming: bool, full: bool) {
        self.flush_stash();
        let mut took = false;
        loop {
            // Keep a slot to retire into before taking a command that may
            // retire a stage.
            if !self.can_retire() {
                break;
            }
            let Some(cmd) = self.rx.as_mut().and_then(|rx| rx.pop().ok()) else {
                break;
            };
            took = true;
            match cmd {
                VarispeedRtCmd::Install(stage) => self.install(Stage::Core(stage), streaming, full),
                VarispeedRtCmd::InstallStretch(stage) => {
                    self.install(Stage::Stretch(stage), streaming, full)
                }
                VarispeedRtCmd::Disable => self.disable(streaming, full),
            }
        }
        if took {
            // A command alone (no block follows while idle) is published too.
            self.publish();
        }
    }

    fn install(&mut self, stage: Stage, streaming: bool, full: bool) {
        self.wanted = true;
        self.applied.installs.fetch_add(1, Ordering::Relaxed);
        let playing = self.plays(streaming, full);
        let kind = stage.is_stretch();
        if playing && let Some(cur) = self.stage.as_ref() {
            if cur.is_stretch() != kind {
                // Keep pitch toggled while playing: the playing stage fades
                // out, then this one starts from silence (its delay is the
                // gap; the driver keeps the speed).
                if let Some(old) = self.next.replace(stage) {
                    self.retire(old);
                }
                self.request_stop(StopKind::Switch);
                return;
            }
            if let Some(waiting) = self.next.take() {
                // Toggled back before the switch.
                let same =
                    cur.sample_rate() == stage.sample_rate() && cur.channels() == stage.channels();
                if same && self.stop == Some(StopKind::Switch) {
                    // Not fading yet: the playing stage stays.
                    self.stop = None;
                    self.stop_armed = false;
                    self.retire(waiting);
                    self.retire(stage);
                } else {
                    // Fading already (or another stop): the switch ends in
                    // this one.
                    self.retire(waiting);
                    self.next = Some(stage);
                }
                return;
            }
        }
        if let Some(old) = self.next.take() {
            self.retire(old);
        }
        self.fade =
            ((STAGE_FADE_MS * 1e-3 * f64::from(stage.sample_rate())).round() as usize).max(1);
        let audible = streaming && full && self.ran_recently();
        // Out of the stretch the tee's stream changes (into it from the raw
        // block or a stale stage, nothing the alignment holds is lost).
        if !kind && self.is_stretch() {
            self.switched = true;
        }
        if let Some(old) = self.stage.replace(stage) {
            self.retire(old);
        }
        self.stop = None;
        self.stop_armed = false;
        if audible {
            // The raw block plays now: fade it out while the stage starts
            // from silence at unity (the driver ramps to the request).
            self.restart_at(Some(1.0));
            self.start_enabling();
        } else {
            self.restart_at(None);
            self.source = SourceFade::open(self.fade);
            self.phase = Phase::On;
            // Playing elsewhere (Direct, DSP off): start fresh when the
            // DSP chain plays again.
            self.stale = streaming && !full;
        }
    }

    /// Whether the raw block (or a stage) is playing through the DSP chain
    /// now, so an install must fade.
    fn ran_recently(&self) -> bool {
        !self.stale
    }

    /// Whether the stage plays the DSP sink's output now.
    pub fn plays_now(&self, streaming: bool, full: bool) -> bool {
        self.plays(streaming, full)
    }

    fn plays(&self, streaming: bool, full: bool) -> bool {
        streaming
            && full
            && self.ran
            && matches!(
                self.phase,
                Phase::On | Phase::Enabling { .. } | Phase::Fading { .. }
            )
    }

    /// Stop a playing stage under a fade: at once if one already runs (a
    /// retire wins over a suspend), otherwise once the driver has sized the
    /// next pull for a raw one.
    fn request_stop(&mut self, kind: StopKind) {
        match &mut self.phase {
            Phase::Fading { kind: k, .. } => {
                if kind.rank() > k.rank() {
                    *k = kind;
                }
            }
            _ => {
                if self.stop.is_none_or(|k| kind.rank() > k.rank()) {
                    self.stop = Some(kind);
                }
            }
        }
    }

    /// The stage waiting for a switch replaces the playing one, which
    /// retires. `playing`: it starts now at the driver's speed, from silence
    /// (the fade-out has ended); otherwise it restarts when the DSP chain
    /// plays again (stale).
    fn switch_in(&mut self, playing: bool) {
        let Some(next) = self.next.take() else {
            return;
        };
        self.fade =
            ((STAGE_FADE_MS * 1e-3 * f64::from(next.sample_rate())).round() as usize).max(1);
        if let Some(old) = self.stage.replace(next) {
            self.retire(old);
        }
        self.switched = true;
        self.restart_at(None);
        self.phase = Phase::On;
        if !playing {
            self.source = SourceFade::open(self.fade);
            self.stale = true;
        }
    }

    fn disable(&mut self, streaming: bool, full: bool) {
        self.wanted = false;
        if let Some(waiting) = self.next.take() {
            self.retire(waiting);
        }
        if self.plays(streaming, full) {
            self.request_stop(StopKind::Retire);
            return;
        }
        if let Some(old) = self.stage.take() {
            self.retire(old);
        }
        self.phase = Phase::Off;
        self.planned = None;
        self.stop = None;
        self.stop_armed = false;
    }

    /// DSP off while the stage plays (RT, the processor's toggle): fade the
    /// stage out first. Returns whether it will (the processor then defers
    /// the toggle until [`Self::take_stopped`]).
    pub fn request_suspend(&mut self, streaming: bool) -> bool {
        if !self.plays(streaming, true) {
            return false;
        }
        self.request_stop(StopKind::Suspend);
        true
    }

    /// A requested stop that has not started fading is cancelled (the
    /// processor's toggle was taken back). Returns whether it was. Only a
    /// suspend is taken back: a retirement (varispeed turned off) was asked
    /// for on its own and still runs, or the host, which already counts the
    /// stage as gone, would leave it installed.
    pub fn cancel_stop(&mut self) -> bool {
        if matches!(self.phase, Phase::Fading { .. }) {
            return false;
        }
        if self.stop == Some(StopKind::Suspend) {
            // A switch asked for meanwhile still runs.
            self.stop = self.next.is_some().then_some(StopKind::Switch);
            if self.stop.is_none() {
                self.stop_armed = false;
            }
        }
        true
    }

    /// The processor fades its own output before a switch that drops the
    /// stage (the chain leaves too): until [`Self::cut`] or
    /// [`Self::cancel_cut`], the driver sizes pulls for raw ones.
    pub fn prepare_cut(&mut self) {
        self.cut_pending = true;
    }

    pub fn cancel_cut(&mut self) {
        self.cut_pending = false;
    }

    /// The processor's output fade reached silence: the stage stops now
    /// (installed, stale), with nothing audible to fade.
    pub fn cut(&mut self) {
        self.cut_pending = false;
        if self.stop == Some(StopKind::Switch) {
            // Nothing audible to fade: the waiting stage takes over (stale).
            self.stop = None;
            self.stop_armed = false;
            self.switch_in(false);
        }
        if self.stage.is_some() && !matches!(self.phase, Phase::Off) {
            self.phase = Phase::On;
            self.stale = true;
        }
    }

    /// Whether a stage can run a block at `graph_rate` with `channels`.
    fn fits(&self, graph_rate: u32, channels: usize) -> bool {
        !matches!(self.phase, Phase::Off)
            && channels <= self.bufs.out.len()
            && self
                .stage
                .as_ref()
                .is_some_and(|s| s.sample_rate() == graph_rate && s.channels() == channels)
    }

    /// The port for the next block, when a stage runs for it (the processor
    /// has checked the DSP chain plays). A stale stage restarts here: under
    /// the raw block's fade-out when that played just before.
    pub fn port(&mut self, graph_rate: u32, channels: usize) -> Option<&mut dyn VarispeedPort> {
        if !self.fits(graph_rate, channels) {
            return None;
        }
        if self.stale {
            self.restart_at(Some(1.0));
            if self.raw_audible {
                self.start_enabling();
            }
        }
        Some(self)
    }

    /// The source look-ahead in nominal frames at the applied speed.
    fn hold_frames(&self) -> f64 {
        let s = self.stage.as_ref().map_or(1.0, |st| st.speed());
        self.hold() as f64 / s.max(vsp::MIN_SPEED)
    }

    /// The stage's delay while it runs at `graph_rate`, nominal frames
    /// (the look-ahead included).
    pub fn latency_frames(&self, graph_rate: u32, channels: usize) -> Option<f64> {
        if !self.fits(graph_rate, channels) {
            return None;
        }
        self.stage
            .as_ref()
            .map(|s| s.latency_frames() + self.hold_frames())
    }

    /// The latched call, consumed by the block that follows the plan.
    pub fn take_planned(&mut self) -> Option<(usize, usize)> {
        self.planned.take()
    }

    /// Move the buffers out for a block (no allocation).
    pub fn take_buffers(&mut self) -> StageBuffers {
        std::mem::take(&mut self.bufs)
    }

    pub fn put_buffers(&mut self, bufs: StageBuffers) {
        self.bufs = bufs;
    }

    /// A block played without the stage (the DSP chain did not play, or
    /// the stage did not fit): its history goes stale. `dsp_raw`: it was
    /// the DSP sink's raw block.
    pub fn note_block_without_stage(&mut self, dsp_raw: bool) {
        if self.stage.is_some() {
            self.stale = true;
        }
        // The stage stopped running before its fade ended (its port went
        // away): the stop has nothing left to fade, so it ends now and a
        // deferred toggle never waits on it.
        if let Some(kind) = self.end_stop() {
            self.stopped = Some(kind);
        }
        self.ran = false;
        self.raw_audible = dsp_raw;
    }

    /// The cross-fade from the raw block at a (re)start: the raw block
    /// leads by the stage's delay (at the restart's unity speed), the
    /// look-ahead included.
    ///
    /// The stretch's delay is about 135 ms: a cross-fade after it would play
    /// that much music twice. The raw block fades out at once instead, and
    /// the stretch's output arrives after its delay (a gap, as at a Keep
    /// pitch toggle).
    fn enabling(&self) -> Phase {
        let lead = match self.stage.as_ref() {
            Some(s) if !s.is_stretch() => s.latency_frames() + self.hold_frames(),
            _ => 0.0,
        };
        Phase::Enabling {
            pos: 0,
            lead: lead.round() as usize,
        }
    }

    /// Whether a stop is requested or fading.
    pub fn stopping(&self) -> bool {
        self.stop.is_some() || matches!(self.phase, Phase::Fading { .. })
    }

    /// The slowest speed the stage plays at until it settles: the drain's
    /// tail and deadline use it, so a slowdown in progress is not cut short.
    fn slowest_speed(&self) -> f64 {
        self.stage
            .as_ref()
            .map_or(1.0, |s| s.speed().min(s.target()))
    }

    /// End a requested or fading stop at once (a retire retires now, a
    /// suspend leaves the stage installed and stale). Returns its kind.
    fn end_stop(&mut self) -> Option<StopKind> {
        let cut = match self.phase {
            Phase::Fading { kind, .. } => Some(kind),
            _ => self.stop,
        };
        self.switched |= cut.is_some() && self.is_stretch();
        match cut {
            Some(StopKind::Retire) => {
                if let Some(old) = self.stage.take() {
                    self.retire(old);
                }
                if let Some(old) = self.next.take() {
                    self.retire(old);
                }
                self.phase = Phase::Off;
            }
            Some(StopKind::Suspend) => {
                self.phase = Phase::On;
                self.stale = true;
                self.switch_in(false);
            }
            Some(StopKind::Switch) => {
                self.phase = Phase::On;
                self.stale = true;
                self.switch_in(false);
            }
            None => {}
        }
        self.stop = None;
        self.stop_armed = false;
        // A switch is the slot's own: nothing waits on it.
        cut.filter(|&k| k != StopKind::Switch)
    }

    /// A plan the stage refused played silence (counted).
    pub fn note_refused_plan(&mut self) {
        self.applied.refused_plans.fetch_add(1, Ordering::Relaxed);
    }

    /// Run the planned call on `dsp_in` (interleaved, `n_src` frames):
    /// the source look-ahead and fade, the stage, the phase's mix into
    /// `bufs.out[..n]`, and the interleaved tap. Returns `n`, or `None`
    /// when it cannot run (the block then plays nothing).
    pub fn run(
        &mut self,
        planned: (usize, usize),
        dsp_in: &[f32],
        channels: usize,
        bufs: &mut StageBuffers,
    ) -> Option<usize> {
        let (n, n_src) = planned;
        let hold = self.hold();
        let stage = self.stage.as_mut()?;
        if channels == 0
            || channels > bufs.out.len()
            || dsp_in.len() < n_src * channels
            || n > vsp::MAX_FRAMES
            || n_src > MAX_SRC_FRAMES
        {
            return None;
        }
        // `src` holds `hold` frames back from the last call; the new ones
        // follow them.
        for (c, chan) in bufs.src.iter_mut().take(channels).enumerate() {
            for (i, s) in chan[hold..hold + n_src].iter_mut().enumerate() {
                *s = f64::from(dsp_in[i * channels + c]);
            }
        }
        if self.source.apply(
            &mut bufs.src[..channels],
            hold,
            n_src,
            self.valid,
            self.underfeed,
        ) {
            self.applied.gap_fades.fetch_add(1, Ordering::Relaxed);
        }
        if !stage.is_stretch() {
            // What varispeed's stage takes, for a switch to the stretch.
            let w = bufs.hist_w;
            for (h, src) in bufs.hist.iter_mut().zip(&bufs.src).take(channels) {
                for (k, &x) in src[..n_src].iter().enumerate() {
                    h[(w + k) % MAX_CARRY] = x;
                }
            }
            bufs.hist_w = w.wrapping_add(n_src);
        }
        {
            let mut ins: [&[f64]; MAX_STAGE_CHANNELS] = [&[]; MAX_STAGE_CHANNELS];
            for (x, s) in ins.iter_mut().zip(bufs.src.iter()) {
                *x = &s[..n_src];
            }
            let mut outs: [&mut [f64]; MAX_STAGE_CHANNELS] = std::array::from_fn(|_| &mut [][..]);
            for (o, s) in outs.iter_mut().zip(bufs.out.iter_mut()) {
                *o = &mut s[..n];
            }
            stage.process(&ins[..channels], &mut outs[..channels]);
        }
        self.fed += n_src as u64;
        self.outs += n as u64;
        for chan in bufs.src.iter_mut().take(channels) {
            chan.copy_within(n_src..n_src + hold, 0);
        }
        let fade = self.fade;
        match self.phase {
            Phase::Enabling { pos, lead } => {
                // The raw block (unfaded source frames) plays until the
                // stage's output arrives, then fades out under it.
                for i in 0..n.min(n_src) {
                    let p = pos + i;
                    if p >= lead + fade {
                        break;
                    }
                    let w = if p < lead {
                        1.0
                    } else {
                        let t = (p - lead + 1) as f64 / fade as f64;
                        0.5 + 0.5 * (PI * t).cos()
                    };
                    for (c, chan) in bufs.out.iter_mut().take(channels).enumerate() {
                        chan[i] += w * f64::from(dsp_in[i * channels + c]);
                    }
                }
                let pos = pos + n;
                if pos >= lead + fade {
                    // Unity held through the lead and the cross-fade (the
                    // lead is the stage's delay at unity): now the request.
                    self.phase = Phase::On;
                    // With followers, the next plan schedules it.
                    let cap = self.cap();
                    let lead = self.lead();
                    if let Some(st) = self.stage.as_mut()
                        && lead == 0
                    {
                        limit_stage(st, &mut self.issued, cap);
                        speed_stage(st, &mut self.issued, self.speed, self.ramp_ms);
                    }
                } else {
                    self.phase = Phase::Enabling { pos, lead };
                }
            }
            Phase::Fading { pos, kind, end } => {
                for i in 0..n {
                    let p = pos + i;
                    let w = if p >= fade {
                        0.0
                    } else {
                        0.5 + 0.5 * (PI * (p + 1) as f64 / fade as f64).cos()
                    };
                    for chan in bufs.out.iter_mut().take(channels) {
                        chan[i] *= w;
                    }
                }
                let pos = pos + n;
                if pos >= end {
                    // Out of the stretch, the tee's stream changes; the
                    // alignment delay has played out its fade by now.
                    let was_stretch = self.is_stretch();
                    match kind {
                        StopKind::Retire => {
                            if let Some(old) = self.stage.take() {
                                self.retire(old);
                            }
                            if let Some(old) = self.next.take() {
                                self.retire(old);
                            }
                            self.phase = Phase::Off;
                            self.stopped = Some(kind);
                            self.switched |= was_stretch;
                        }
                        StopKind::Suspend => {
                            self.phase = Phase::On;
                            self.stale = true;
                            self.switch_in(false);
                            self.stopped = Some(kind);
                            self.switched |= was_stretch;
                        }
                        StopKind::Switch => {
                            // Varispeed's stage had taken this much source
                            // past the frame its fade ended on.
                            let unplayed = match &self.stage {
                                Some(Stage::Core(st)) => {
                                    ((st.latency_frames() - 0.5) * st.speed()).round() as usize
                                }
                                _ => 0,
                            };
                            // Fade, prime, fade: the new stage starts at
                            // the next call from silence; its own delay is
                            // the gap, and its source fades in.
                            self.switch_in(true);
                            self.carry_into(bufs, channels, unplayed);
                        }
                    }
                } else {
                    self.phase = Phase::Fading { pos, kind, end };
                }
            }
            Phase::On | Phase::Off => {}
        }
        for (c, chan) in bufs.out.iter().take(channels).enumerate() {
            for (i, &x) in chan[..n].iter().enumerate() {
                bufs.tap[i * channels + c] = x as f32;
            }
        }
        self.ran = true;
        self.raw_audible = false;
        Some(n)
    }

    /// At a switch (inside [`Self::run`], the buffers moved out): the new
    /// stage's look-ahead. Into the stretch it starts where varispeed's fade-out
    /// ended: the `unplayed` source frames that stage had taken (from the
    /// history), then the look-ahead it held, faded in from there, so no source
    /// frame is dropped or played twice (without a follower's alignment the
    /// source inside that delay is lost, a known limitation).
    /// Into varispeed's stage, from silence (the stretch's buffered source is
    /// not recoverable).
    fn carry_into(&mut self, bufs: &mut StageBuffers, channels: usize, unplayed: usize) {
        let held = self.hold();
        if !self.is_stretch() {
            for c in bufs.src.iter_mut() {
                c[..held].fill(0.0);
            }
            return;
        }
        let r = unplayed.min(MAX_CARRY).min(bufs.hist_w);
        let w = bufs.hist_w;
        for (src, h) in bufs.src.iter_mut().zip(&bufs.hist).take(channels) {
            src.copy_within(0..held, r);
            for k in 0..r {
                src[k] = h[(w + MAX_CARRY - r + k) % MAX_CARRY];
            }
        }
        self.carry = r;
        let len = held + r;
        let f = self.fade.min(len);
        for src in bufs.src.iter_mut().take(channels) {
            for (i, x) in src[..f].iter_mut().enumerate() {
                *x *= 0.5 - 0.5 * (PI * (i + 1) as f64 / self.fade as f64).cos();
            }
        }
        // The rest of the fade-in (if any) runs over the next new frames.
        self.source = SourceFade {
            from: if f >= self.fade { 1.0 } else { 0.0 },
            pos: f,
            len: self.fade,
            mute: 0,
        };
    }

    /// Multi-device: a follower is attached (the cap drops to
    /// [`FOLLOWED_MAX_SPEED`], from the next command or plan).
    pub fn set_followed(&mut self, on: bool) {
        self.followed = on;
    }

    /// The cap the stage gets: the driver's, within
    /// [`FOLLOWED_MAX_SPEED`] while a follower plays.
    fn cap(&self) -> f64 {
        if self.followed && !self.is_stretch() {
            clamp_limit(self.limit).min(FOLLOWED_MAX_SPEED)
        } else {
            self.limit
        }
    }

    /// Multi-device: commands wait `frames` output frames before they
    /// apply (0: none waits; see `lead`).
    pub fn set_command_lead(&mut self, frames: usize) {
        self.lead = frames.min(vsp::MAX_FRAMES);
    }

    /// The command lead that applies: none for the stretch, whose
    /// followers read its output and replay no command (its cap within
    /// [`FOLLOWED_MAX_SPEED`] is not needed either).
    fn lead(&self) -> usize {
        if self.is_stretch() { 0 } else { self.lead }
    }

    /// At the plan of a call of `n` frames, with a lead: give the stage the
    /// scheduled commands that are due, then schedule what the driver asked
    /// for since (logged now at the position it will apply at; the driver
    /// ends a call there, [`VarispeedPort::frames_until_stop`]).
    fn schedule(&mut self, n: usize) {
        let cap = self.cap();
        let lead = self.lead();
        let Some(st) = self.stage.as_mut() else {
            self.sched = None;
            return;
        };
        if let Some(s) = self.sched {
            if self.outs < s.at && lead > 0 {
                return;
            }
            if let Some(max) = s.limit {
                st.set_speed_limit(max);
            }
            if let Some((speed, ramp_ms)) = s.speed {
                let _ = st.set_speed(speed, ramp_ms);
            }
            self.sched = None;
        }
        if lead == 0 || n == 0 || self.phase != Phase::On {
            return;
        }
        let limit = clamp_limit(cap);
        let new_limit = (limit != st.speed_limit()).then_some(limit);
        let valid = (vsp::MIN_SPEED..=vsp::MAX_SPEED).contains(&self.speed)
            && (0.0..=vsp::MAX_RAMP_MS).contains(&self.ramp_ms);
        let new_speed = (valid
            && (self.speed != st.requested() || self.ramp_ms != st.requested_ramp_ms()))
        .then_some((self.speed, self.ramp_ms));
        if new_limit.is_none() && new_speed.is_none() {
            return;
        }
        let k = (lead + n).min(st.max_frames()).max(n);
        let Some(pos) = st.position_after(k) else {
            // A guard (in-range commands always plan): apply now.
            if let Some(max) = new_limit {
                limit_stage(st, &mut self.issued, max);
            }
            if let Some((speed, ramp_ms)) = new_speed {
                speed_stage(st, &mut self.issued, speed, ramp_ms);
            }
            return;
        };
        if let Some(max) = new_limit {
            self.issued.push_at(VsCommand::Limit(max), pos);
        }
        if let Some((speed, ramp_ms)) = new_speed {
            self.issued
                .push_at(VsCommand::Speed { speed, ramp_ms }, pos);
        }
        self.sched = Some(Scheduled {
            at: self.outs + k as u64,
            limit: new_limit,
            speed: new_speed,
        });
    }

    /// Where the stage is, for the tee (`None` without a stage, and for
    /// the stretch: the tee takes its output, at nominal speed): read
    /// after the driver's plan, before and after the call.
    pub fn tee_view(&self) -> Option<StageView> {
        let st = match self.stage.as_ref()? {
            Stage::Core(st) => st,
            Stage::Stretch(_) => return None,
        };
        Some(StageView {
            acc: st.core().accumulator().position(),
            fed: self.fed,
            hold: self.hold(),
            speed: st.speed(),
            // The next output sits half an output frame after the core's
            // next position (the ÷2 centres it on the second of its two
            // core outputs): measured against an impulse, at every speed.
            delay_src: (st.latency_frames() - 0.5) * st.speed(),
            ramping: st.ramping(),
            requested: st.requested(),
            requested_ramp_ms: st.requested_ramp_ms(),
            step: st.step().bits(),
            limit: st.speed_limit(),
            slowest: self.slowest_speed(),
            fastest: self.peak_until_settled(),
        })
    }

    /// Hand the commands given to the stage that a plan has placed (core
    /// position, command), in order; the tee logs them. Called after every
    /// block, so nothing piles up while no follower listens.
    pub fn drain_issued(&mut self, f: impl FnMut(u128, VsCommand)) {
        self.issued.drain(f);
    }

    /// The stage stopped under its fade-out (the processor fades the raw
    /// block in, and applies a deferred DSP toggle after a suspend).
    pub fn take_stopped(&mut self) -> Option<StopKind> {
        self.stopped.take()
    }

    /// DSP reset: the stage resets at the target (a stage fading out stops
    /// now). Returns the stop that was cut short, if any.
    pub fn reset_all(&mut self) -> Option<StopKind> {
        let cut = self.end_stop();
        self.cut_pending = false;
        if let Phase::Enabling { .. } = self.phase {
            self.phase = Phase::On;
        }
        self.stopped = None;
        self.restart_at(None);
        self.source = SourceFade::open(self.fade);
        self.ran = false;
        self.raw_audible = false;
        self.publish();
        cut
    }

    /// Publish the applied state.
    pub fn publish(&self) {
        let a = &self.applied;
        let r = Ordering::Relaxed;
        a.wanted.store(self.wanted, r);
        a.running.store(self.ran, r);
        a.stretch.store(self.is_stretch(), r);
        a.phase.store(self.phase.code(), r);
        match self.stage.as_ref() {
            Some(st) if self.ran => {
                a.speed.store(st.speed().to_bits(), r);
                a.store_step(st.step().bits());
                a.target.store(st.target().to_bits(), r);
                a.requested.store(st.requested().to_bits(), r);
                a.limit.store(st.speed_limit().to_bits(), r);
                a.ramping.store(st.ramping(), r);
                a.fading.store(st.fading(), r);
                a.latency
                    .store((st.latency_frames() + self.hold_frames()).to_bits(), r);
                a.latency_exact.store(st.latency_exact(), r);
                a.fallbacks.store(st.fallbacks(), r);
            }
            _ => {
                // Nothing changes the speed: unity is audible.
                a.speed.store(1.0_f64.to_bits(), r);
                a.store_step(1 << 64);
                a.target.store(self.speed.to_bits(), r);
                a.requested.store(self.speed.to_bits(), r);
                a.limit.store(self.cap().to_bits(), r);
                a.ramping.store(false, r);
                a.fading.store(false, r);
                a.latency.store(0.0_f64.to_bits(), r);
                a.latency_exact.store(true, r);
            }
        }
        a.rate.store(
            self.stage
                .as_ref()
                .map_or(0, |s| u64::from(s.sample_rate())),
            r,
        );
    }
}

impl VarispeedPort for VarispeedRt {
    fn plan(&mut self, n: usize) -> usize {
        self.planned = None;
        if self.stop.is_some() && self.stop_armed {
            // The driver sized this period for a raw pull after the stage:
            // the fade starts here.
            let kind = self.stop.take().unwrap_or(StopKind::Retire);
            self.stop_armed = false;
            self.phase = Phase::Fading {
                pos: 0,
                kind,
                end: self.fade + self.drain(),
            };
        }
        if self.lead() > 0 || self.sched.is_some() {
            self.schedule(n);
        }
        let Some(st) = self.stage.as_mut() else {
            return n;
        };
        match st.plan(n) {
            Some(n_src) => {
                if n > 0 {
                    self.issued.stamp(st.position());
                }
                self.planned = Some((n, n_src));
                self.valid = n_src;
                self.underfeed = false;
                n_src
            }
            None => {
                // Not reached (the driver splits a period into calls of at
                // most `max_frames`): the block plays silence, counted.
                self.planned = Some((n, n));
                self.valid = n;
                self.underfeed = false;
                n
            }
        }
    }

    fn set_fill(&mut self, valid: usize, underfeed: bool) {
        self.valid = valid;
        self.underfeed = underfeed;
    }

    fn set_speed_limit(&mut self, max: f64) {
        self.limit = max;
        if self.lead() > 0 {
            // Scheduled at the next plan.
            return;
        }
        let cap = self.cap();
        if let Some(st) = self.stage.as_mut() {
            limit_stage(st, &mut self.issued, cap);
        }
    }

    fn set_speed(&mut self, speed: f64, ramp_ms: f64) {
        self.speed = speed;
        self.ramp_ms = ramp_ms;
        if matches!(self.phase, Phase::Enabling { .. }) {
            // Unity until the cross-fade from the raw block ends (its lead
            // is the stage's delay at unity); the request applies then.
            return;
        }
        if self.lead() > 0 {
            return;
        }
        if let Some(st) = self.stage.as_mut() {
            speed_stage(st, &mut self.issued, speed, ramp_ms);
        }
    }

    fn pulled(&mut self) {
        // The driver has sized the next pull (covering a raw one,
        // `raw_next`) and refills for it before then: a requested stop
        // fades from the next plan, never in a pull the ring was not
        // refilled for (a retune on the same wake forwards too).
        if self.stop.is_some() {
            self.stop_armed = true;
        }
    }

    fn peak_until_settled(&self) -> f64 {
        let peak = self.stage.as_ref().map_or(1.0, |s| s.peak_until_settled());
        if matches!(self.phase, Phase::Enabling { .. }) {
            // The request starts when the cross-fade ends, maybe within the
            // next pull.
            return peak.max(self.speed);
        }
        if self.lead() > 0 {
            // A command waiting for its turn heads for the driver's target.
            return peak.max(self.speed.min(clamp_limit(self.cap())));
        }
        peak
    }

    fn speed(&self) -> f64 {
        self.stage.as_ref().map_or(1.0, |s| s.speed())
    }

    fn latency_frames(&self) -> f64 {
        self.stage
            .as_ref()
            .map_or(0.0, |s| s.latency_frames() + self.hold_frames())
    }

    fn reset(&mut self) {
        self.reset_all();
    }

    fn max_frames(&self) -> usize {
        self.stage
            .as_ref()
            .map_or(vsp::MAX_FRAMES, |s| s.max_frames())
    }

    fn raw_next(&self) -> bool {
        self.stopping() || self.cut_pending
    }

    fn tail_frames(&self) -> usize {
        let s = self.slowest_speed();
        self.stage.as_ref().map_or(0, |st| {
            st.tail_frames_at(s) + (self.hold() as f64 / s.max(vsp::MIN_SPEED)).ceil() as usize
        })
    }

    fn drain_speed(&self) -> f64 {
        self.slowest_speed()
    }

    fn frames_until_stop(&self) -> Option<usize> {
        let stop = match self.phase {
            Phase::Fading { pos, end, .. } => Some(end.saturating_sub(pos).max(1)),
            _ if self.stop.is_some() && self.stop_armed => Some(self.fade + self.drain()),
            _ => None,
        };
        // A scheduled command starts a call.
        let due = self
            .sched
            .filter(|s| s.at > self.outs)
            .map(|s| (s.at - self.outs) as usize);
        match (stop, due) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }
}
