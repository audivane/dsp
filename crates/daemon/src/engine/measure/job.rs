//! The measurement job: what the control side builds and every device's
//! thread reads.

use super::OutputPairState;
use audivane_protocol::ipc::MeasureChain;
use std::sync::Arc;
use std::sync::atomic::{
    AtomicBool, AtomicI64, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering,
};

const ARM_PENDING: u8 = 0;
const ARM_CLAIMED: u8 = 1;
const ARM_DISARMED: u8 = 2;
const ROUTING_SHIFT: u32 = 2;
const ARM_MASK: u8 = (1 << ROUTING_SHIFT) - 1;
const ROUTING_MATCHES: u8 = (OutputPairState::Matching as u8) << ROUTING_SHIFT;

/// Why the audio thread ended a measurement early.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum MeasureFault {
    None = 0,
    /// Not the DSP sink with DSP on any more (Direct, DSP off).
    Path = 1,
    /// The graph rate or the device ratio changed (or differ from the
    /// prepared ones).
    Rate = 2,
    /// The multi-device alignment changed (a follower's step).
    Alignment = 3,
    /// Playback was interrupted: an underrun, a reopen, a stop.
    Interrupted = 4,
    /// A follower lost its lock (or was muted) while it played the file.
    LostSync = 5,
    /// Varispeed (or Keep pitch) runs.
    Varispeed = 6,
    /// A block larger than the scratch.
    Block = 7,
    /// A follower runs away from x1 in `bypass`.
    Ratio = 8,
    /// A routed follower's output shut while the file was on its way out
    /// (`active`: its compensation pad, as its chain or the master's
    /// compensation moved).
    Muted = 9,
    /// `active`: a measured device's chain missed a worker deadline or the
    /// inline fallback exceeded the block's budget.
    Worker = 10,
    /// A routed device's chain was swapped while the run played there
    /// (`active`: any swap; `bypass`: one that changed its latency).
    ChainSwap = 11,
    OverCeiling = 12,
    Precondition = 13,
    OutputPair = 14,
}

impl MeasureFault {
    fn from_code(c: u8) -> Self {
        match c {
            1 => Self::Path,
            2 => Self::Rate,
            3 => Self::Alignment,
            4 => Self::Interrupted,
            5 => Self::LostSync,
            6 => Self::Varispeed,
            7 => Self::Block,
            8 => Self::Ratio,
            9 => Self::Muted,
            10 => Self::Worker,
            11 => Self::ChainSwap,
            12 => Self::OverCeiling,
            13 => Self::Precondition,
            14 => Self::OutputPair,
            _ => Self::None,
        }
    }

    /// Plain text for the status.
    pub fn text(self) -> &'static str {
        match self {
            Self::None => "",
            Self::Path => {
                "the engine left the DSP path (Audivane Direct, DSP off or a sink switch)"
            }
            Self::Rate => "the graph rate or a device rate changed since the run was prepared",
            Self::Alignment => "the multi-device alignment changed (a follower stepped)",
            Self::Interrupted => "playback was interrupted (an underrun, a reopen or a stop)",
            Self::LostSync => "a follower lost its lock",
            Self::Varispeed => "varispeed (or Keep pitch) is on",
            Self::Block => "a block larger than the measurement scratch",
            Self::Ratio => {
                "a follower runs away from x1 (bypass needs its device at the graph rate)"
            }
            Self::Muted => {
                "a routed follower was muted while it played the file (its chain compensation moved)"
            }
            Self::Worker => {
                "a measured device's chain missed a worker or inline fallback deadline during the run"
            }
            Self::OverCeiling => "the measurement exceeded its PCM output ceiling",
            Self::Precondition => {
                "the main device or calibration changed while the measurement was arming"
            }
            Self::OutputPair => "the physical output pair did not match the confirmed routing",
            Self::ChainSwap => {
                "a routed device's chain changed during the run (a chain swap: settings were edited)"
            }
        }
    }
}

/// An `f64` in an atomic (`NaN`: unset).
fn load_f64(a: &AtomicU64) -> Option<f64> {
    let v = f64::from_bits(a.load(Ordering::Acquire));
    v.is_finite().then_some(v)
}

/// The shortest time between two stored DAC readings, ns: a reading every
/// period at 768 kHz would hold ten times more than the check needs.
pub const READING_INTERVAL_NS: u64 = 2_000_000;

/// A device's DAC position against `CLOCK_MONOTONIC_RAW` through a run
/// (the playback continuity check): preallocated on the control side; its
/// audio thread appends (one writer), the control side reads what was
/// published (`len`, release/acquire) and fits it after the run.
#[derive(Debug, Default)]
pub struct Readings {
    /// Device frames at the DAC (written minus the queue).
    pos: Box<[AtomicI64]>,
    /// When, `CLOCK_MONOTONIC_RAW` ns.
    time: Box<[AtomicU64]>,
    len: AtomicUsize,
    /// Readings that found the buffer full.
    dropped: AtomicU64,
}

impl Readings {
    /// Room for `n` readings (control side: it allocates).
    pub fn with_capacity(n: usize) -> Self {
        Self {
            pos: (0..n).map(|_| AtomicI64::new(0)).collect(),
            time: (0..n).map(|_| AtomicU64::new(0)).collect(),
            len: AtomicUsize::new(0),
            dropped: AtomicU64::new(0),
        }
    }

    /// Audio thread: store a reading, at most one per
    /// [`READING_INTERVAL_NS`] (and only forward in time). Never allocates.
    fn push(&self, pos: i64, time_ns: u64) {
        let n = self.len.load(Ordering::Relaxed);
        if n > 0 {
            let last = self.time[n - 1].load(Ordering::Relaxed);
            if time_ns < last.saturating_add(READING_INTERVAL_NS) {
                return;
            }
        }
        if n >= self.pos.len() {
            if !self.pos.is_empty() {
                self.dropped.fetch_add(1, Ordering::Relaxed);
            }
            return;
        }
        self.pos[n].store(pos, Ordering::Relaxed);
        self.time[n].store(time_ns, Ordering::Relaxed);
        self.len.store(n + 1, Ordering::Release);
    }

    /// Control side: the readings so far, (DAC position, time ns).
    pub fn snapshot(&self) -> Vec<(i64, u64)> {
        let n = self.len.load(Ordering::Acquire);
        (0..n)
            .map(|i| {
                (
                    self.pos[i].load(Ordering::Relaxed),
                    self.time[i].load(Ordering::Relaxed),
                )
            })
            .collect()
    }

    /// Readings that found the buffer full.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

/// One device's part of a job: its routed channels' samples at its
/// injection rate, and what it reports.
#[derive(Debug)]
pub struct MeasureDevice {
    /// `None`: the main device.
    pub follower: Option<String>,
    /// Injection rate, Hz.
    pub rate: u32,
    /// The device's output rate the run was prepared for, Hz.
    pub device_rate: u32,
    /// (device channel, samples) per route on this device.
    pub routes: Vec<(usize, Vec<f64>)>,
    /// File frames (at the injection rate).
    pub len: u64,
    /// The lead-in, injection frames.
    pub lead: u64,
    /// The file position this device plays next (`< 0`: the lead-in).
    pub pos: AtomicI64,
    /// The injection touched its first frame (the lead-in's crossfade).
    pub started: AtomicBool,
    /// The injection is over: the routed channels carry the source again
    /// from file position `fed_end` (injection frames).
    pub fed: AtomicBool,
    pub fed_end: AtomicI64,
    /// The stimulus is over at the injection (the file's end, or the stop
    /// fade's): the keepalive after the chain fades out.
    pub stim_over: AtomicBool,
    /// The device frame (its own output count, `f64` bits) from which
    /// nothing of the measurement is left in its output, once known.
    pub last_frame: AtomicU64,
    /// The DAC has played up to `last_frame` (or the device never started).
    pub done: AtomicBool,
    /// The old PCM stream was dropped, so its queued samples cannot play.
    pub(crate) output_gone: AtomicBool,
    pub(super) chain_ready: AtomicBool,
    /// A follower's next output no longer contains source before this
    /// index, including the drift stage, chain tail and alignment pad.
    pub(crate) drained_source: AtomicU64,
    pub(super) output_pair_state: AtomicU8,
    /// Its output frame carrying file frame 0 (`f64` bits; NaN unset).
    pub start_frame: AtomicU64,
    /// When that frame leaves the queue, `CLOCK_MONOTONIC_RAW` ns (0 unset).
    pub start_time_ns: AtomicU64,
    /// Processing between the injection and the queue, device frames
    /// (`f64` bits), and the queue at the first reading after the start.
    pub chain_frames: AtomicU64,
    pub queue_frames: AtomicU64,
    /// From the injection point to the device's output after the
    /// injection's end: the processing's whole tail (a chain's ringing
    /// included), device frames (`f64` bits).
    pub tail_frames: AtomicU64,
    /// Samples clamped at [`CEILING`](super::params::CEILING).
    pub clamped: AtomicU64,
    pub(super) peak: AtomicU32,
    pub(super) first_output: AtomicU64,
    pub(super) over_at: AtomicU64,
    pub(super) over_peak: AtomicU32,
    pub fault: AtomicU8,
    /// The DAC readings from the device's first touched frame until it
    /// drained (empty: not recorded; [`Self::with_readings`]).
    pub readings: Readings,
}

impl MeasureDevice {
    pub fn new(
        follower: Option<String>,
        rate: u32,
        device_rate: u32,
        routes: Vec<(usize, Vec<f64>)>,
        lead: u64,
    ) -> Self {
        let len = routes.iter().map(|(_, s)| s.len()).max().unwrap_or(0) as u64;
        Self {
            follower,
            rate,
            device_rate,
            routes,
            len,
            lead,
            pos: AtomicI64::new(i64::MIN),
            started: AtomicBool::new(false),
            fed: AtomicBool::new(false),
            fed_end: AtomicI64::new(i64::MIN),
            stim_over: AtomicBool::new(false),
            last_frame: AtomicU64::new(f64::NAN.to_bits()),
            done: AtomicBool::new(false),
            output_gone: AtomicBool::new(false),
            chain_ready: AtomicBool::new(false),
            drained_source: AtomicU64::new(0),
            output_pair_state: AtomicU8::new(super::OutputPairState::Waiting as u8),
            start_frame: AtomicU64::new(f64::NAN.to_bits()),
            start_time_ns: AtomicU64::new(0),
            chain_frames: AtomicU64::new(0f64.to_bits()),
            queue_frames: AtomicU64::new(f64::NAN.to_bits()),
            tail_frames: AtomicU64::new(0f64.to_bits()),
            clamped: AtomicU64::new(0),
            peak: AtomicU32::new(0),
            first_output: AtomicU64::new(u64::MAX),
            over_at: AtomicU64::new(u64::MAX),
            over_peak: AtomicU32::new(0),
            fault: AtomicU8::new(0),
            readings: Readings::default(),
        }
    }

    /// Record up to `n` DAC readings through the run (control side).
    pub fn with_readings(mut self, n: usize) -> Self {
        self.readings = Readings::with_capacity(n);
        self
    }

    /// A DAC reading (audio thread): the DAC is at `at_dac` (device
    /// frames) at `time_ns`. Stored while the run plays here (from its
    /// first touched frame until drained); marks the drain.
    pub fn note_reading(&self, at_dac: i64, time_ns: u64) {
        if self.started.load(Ordering::Relaxed) && !self.done.load(Ordering::Relaxed) {
            self.readings.push(at_dac, time_ns);
        }
        self.note_played(at_dac as f64);
    }

    /// The run plays on this device now: it touched its first frame and
    /// has not drained.
    pub(crate) fn live(&self) -> bool {
        self.started.load(Ordering::Relaxed) && !self.done.load(Ordering::Relaxed)
    }

    pub fn fault(&self) -> MeasureFault {
        MeasureFault::from_code(self.fault.load(Ordering::Acquire))
    }

    pub(super) fn set_fault(&self, f: MeasureFault) {
        let _ = self
            .fault
            .compare_exchange(0, f as u8, Ordering::AcqRel, Ordering::Acquire);
    }

    pub fn start_frame(&self) -> Option<f64> {
        load_f64(&self.start_frame)
    }

    pub fn last_frame(&self) -> Option<f64> {
        load_f64(&self.last_frame)
    }

    /// Set the last frame once.
    pub fn set_last_frame(&self, at: f64) {
        if self.last_frame().is_none() {
            self.last_frame.store(at.to_bits(), Ordering::Release);
        }
    }

    pub fn queue(&self) -> Option<f64> {
        load_f64(&self.queue_frames)
    }

    pub fn chain(&self) -> f64 {
        f64::from_bits(self.chain_frames.load(Ordering::Acquire))
    }

    pub fn tail(&self) -> f64 {
        f64::from_bits(self.tail_frames.load(Ordering::Acquire))
    }

    /// The injection's end, once it is over.
    pub fn fed_end(&self) -> Option<i64> {
        self.fed
            .load(Ordering::Acquire)
            .then(|| self.fed_end.load(Ordering::Acquire))
    }

    /// Nothing of the run is left on this device: drained, or (`ending`)
    /// never started.
    pub fn finished(&self, disarmed: bool) -> bool {
        disarmed || self.done.load(Ordering::Acquire) || self.output_gone.load(Ordering::Acquire)
    }

    /// The run ends before this device touched a frame: it is over here.
    pub(super) fn finish_unstarted(&self) {
        if !self.started.load(Ordering::Relaxed) {
            self.stim_over.store(true, Ordering::Release);
            self.fed.store(true, Ordering::Release);
            self.done.store(true, Ordering::Release);
        }
    }

    /// The DAC played up to `at_dac` (device frames).
    pub fn note_played(&self, at_dac: f64) {
        if !self.done.load(Ordering::Relaxed)
            && let Some(lf) = self.last_frame()
            && at_dac >= lf
        {
            self.done.store(true, Ordering::Release);
        }
    }

    pub(super) fn count_clamps(&self, n: u64) {
        if n > 0 {
            self.clamped.fetch_add(n, Ordering::Relaxed);
        }
    }

    /// The device has a route on `channel`: its index in `routes`.
    pub(super) fn route_of(&self, channel: usize) -> Option<usize> {
        self.routes.iter().position(|(c, _)| *c == channel)
    }
}

/// A measurement, shared by the control side and every device's thread.
#[derive(Debug)]
pub struct MeasureJob {
    pub chain: MeasureChain,
    pub mute_others: bool,
    /// Keepalive noise RMS, linear (0: none).
    pub keepalive: f64,
    /// The lead-in, graph frames.
    pub lead_graph: u64,
    /// The graph rate the run was prepared for, Hz.
    pub graph_rate: u32,
    /// Longest reported pre-arm history in graph frames. The control
    /// side adds this once to its fixed deadline from posting.
    pub(crate) pre_mute_frames: AtomicU64,
    /// The main device the run was prepared for (`None`: not checked).
    pub master_device: Option<String>,
    /// Every file sample is an `f32` value: the planar input of `active`
    /// stays `f32`-exact (a crossfade rounded to `f32`), so a chain that
    /// passes the source unchanged passes the file unchanged too.
    pub f32_exact: bool,
    /// An explicit ceiling in left-justified PCM units.
    pub ceiling: Option<i32>,
    pub(crate) expect_main: Option<String>,
    pub(crate) expect_calibration: Option<u64>,
    pub(crate) output_pairs: Option<super::OutputPairGuard>,
    pub(crate) arm_guard: std::sync::OnceLock<super::ArmGuard>,
    pub devices: Vec<MeasureDevice>,
    /// The source frame file frame 0 plays at (`i64::MIN` until the
    /// master arms).
    pub s0: AtomicI64,
    /// The arm phase in the low bits and accepted routing in the high bits.
    /// An edit and the master's arm CAS share this ordering point.
    arm_state: AtomicU8,
    /// Stop (the file fades out).
    pub cancel: Arc<AtomicBool>,
    /// Every device is done (or the control side gave up): lift the mute.
    pub release: AtomicBool,
    /// The master's mute is back at unity after the run (or never fell).
    pub released: AtomicBool,
    /// Master-wide fault (before or apart from a device's).
    pub fault: AtomicU8,
}

impl MeasureJob {
    pub fn new(
        chain: MeasureChain,
        mute_others: bool,
        keepalive: f64,
        lead_graph: u64,
        graph_rate: u32,
        devices: Vec<MeasureDevice>,
    ) -> Self {
        let f32_exact = devices.iter().all(|d| {
            d.routes
                .iter()
                .all(|(_, x)| x.iter().all(|v| f64::from(*v as f32) == *v))
        });
        Self {
            chain,
            mute_others,
            keepalive,
            lead_graph,
            graph_rate,
            pre_mute_frames: AtomicU64::new(0),
            master_device: None,
            f32_exact,
            ceiling: None,
            expect_main: None,
            expect_calibration: None,
            output_pairs: None,
            arm_guard: std::sync::OnceLock::new(),
            devices,
            s0: AtomicI64::new(i64::MIN),
            arm_state: AtomicU8::new(ROUTING_MATCHES | ARM_PENDING),
            cancel: Arc::new(AtomicBool::new(false)),
            release: AtomicBool::new(false),
            released: AtomicBool::new(false),
            fault: AtomicU8::new(0),
        }
    }

    /// Set an explicit ceiling on the control thread, after validating dBFS.
    pub fn with_ceiling_dbfs(mut self, db: f64) -> Self {
        self.ceiling = Some((10.0_f64.powf(db / 20.0) * 2_147_483_648.0).floor() as i32);
        self
    }

    pub(crate) fn note_pre_mute_frames(&self, frames: u64) {
        if frames > self.pre_mute_frames.load(Ordering::Relaxed) {
            self.pre_mute_frames.fetch_max(frames, Ordering::Relaxed);
        }
    }

    pub(super) fn try_arm(&self) -> bool {
        self.arm_state
            .compare_exchange(
                ROUTING_MATCHES | ARM_PENDING,
                ROUTING_MATCHES | ARM_CLAIMED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    pub(crate) fn accepted_output_pairs(&self) -> OutputPairState {
        OutputPairState::from_bits(self.arm_state.load(Ordering::Acquire) >> ROUTING_SHIFT)
    }

    pub(super) fn set_accepted_output_pairs(&self, state: OutputPairState) {
        let bits = (state as u8) << ROUTING_SHIFT;
        let _ = self
            .arm_state
            .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                Some((current & ARM_MASK) | bits)
            });
    }

    pub(crate) fn disarm_unstarted(&self) -> bool {
        self.arm_state
            .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                (current & ARM_MASK != ARM_CLAIMED).then_some((current & !ARM_MASK) | ARM_DISARMED)
            })
            .is_ok()
    }

    pub fn s0(&self) -> Option<u64> {
        let v = self.s0.load(Ordering::Acquire);
        (v >= 0).then_some(v as u64)
    }

    pub fn fault(&self) -> MeasureFault {
        MeasureFault::from_code(self.fault.load(Ordering::Acquire))
    }

    pub fn set_fault(&self, f: MeasureFault) {
        let _ = self
            .fault
            .compare_exchange(0, f as u8, Ordering::AcqRel, Ordering::Acquire);
    }

    /// Any fault, the master's first.
    pub fn any_fault(&self) -> MeasureFault {
        let f = self.fault();
        if f != MeasureFault::None {
            return f;
        }
        self.devices
            .iter()
            .map(MeasureDevice::fault)
            .find(|f| *f != MeasureFault::None)
            .unwrap_or(MeasureFault::None)
    }

    pub fn ending(&self) -> bool {
        self.cancel.load(Ordering::Acquire) || self.any_fault() != MeasureFault::None
    }
}
