//! A three-stage class AB power amp based on Self's 50 W emitter-follower
//! design (Electronics World, February 1994, Fig. 4). Feedback is taken
//! before the output coil. The two rail values are positive magnitudes.
//!
//! The output is in physical speaker volts. The intended input calibration
//! is 1.5 V peak for a full-scale sine, about 50 W into the 8 ohm nominal load.
//! Every transistor, including the Vbe multiplier, is in the nodal solve.
//! The tail and VAS supply transistors use a fixed bias reference with
//! finite output resistance and collector-junction compliance.

mod components;
#[cfg(test)]
mod fallback_audit;
mod matrix;
mod overload;
mod release;
#[cfg(feature = "classab-research-solver")]
mod research;
mod solver;
mod step;
mod supply;
#[cfg(test)]
mod tests;

use super::load::{LoadFit, LoadState};
use super::solver::fast_math::Number;
use super::solver::newton::Budget;
use super::solver::recovery::Recovery;
#[cfg(target_arch = "x86_64")]
use crate::math::simd::Simd4;
use components::*;
use matrix::Matrix;
use overload::OverloadOutput;
#[cfg(feature = "classab-research-solver")]
pub use research::{TRACE_COLUMNS, take_trace};
use solver::accept;
use step::{Frame, Point, REACTIVE_BRANCHES, Step};
pub(super) use supply::Supply;

use audivane_protocol::circuit::FeedbackAmpCircuit as Parts;
#[cfg(test)]
pub(super) use audivane_protocol::circuit::SS_FEEDBACK_REFERENCE as REFERENCE;

pub(super) const ITER: usize = 16;
pub(super) const CLIP_ITER: usize = 64;
const OVERLOAD_ITER: usize = 12;
// Shorter than a 128-frame callback at the adaptive rates. Use a period
// that does not keep probing the same phase of a repeating input.
const NORMAL_RETRY_INTERVAL: u8 = 97;
const NORMAL_RETRY_PASSES: u8 = 2;
const SLEW_RETRY_ITER: usize = 7;
const RAIL_RESERVE: f64 = 64.0;
// A rail transition can borrow evaluations that the preceding samples
// left unused under the lane cap. The ledger holds at most this many.
pub(super) const BORROW_MAX: usize = 32;
// Borrowed evaluations first extend the Newton seed. The remainder is
// held back for the substep retry, which clipping entry needs.
const BORROW_EXTEND: usize = 16;
// Borrow only while the lane keeps this share of its credit reserve.
// Sustained clipping drains the credit, and borrowed work would turn
// its misses into credit skips sooner.
const BORROW_CREDIT_SHARE: f64 = 0.5;
// Release rate of the source drive peak follower: about 10 ms.
const DRIVE_PEAK_RELEASE: f64 = 100.0;
// A lane that skipped within this many fades is short of credit: its
// bounded render keeps following the estimate instead of crossfading into
// each short run of solves (each skip leaves the solved state a sample
// behind the source).
const CREDIT_SHORT_FADES: usize = 2;
const RELEASE_DRIVE: f64 = 0.7;
const CLIP_SOURCE_STEP: f64 = 0.16;
const FAST_RAIL_STEP: f64 = 0.75;
pub(super) const DRIVE_V: f64 = 1.5;
pub(super) const SPEAKER_V: f64 = 28.284271247461902;

// Eliminate local nodes first to keep the Schur complement small.
const SPEAKER: usize = 0;
const EN: usize = 1;
const EP: usize = 2;
const MIRROR_EN: usize = 3;
const MIRROR_EP: usize = 4;
const VAS_BUFFER: usize = 5;
const BIAS_BASE: usize = 6;
const DRIVER_N_BASE: usize = 7;
const DRIVER_P_BASE: usize = 8;
const DRIVER_N_EMITTER: usize = 9;
const DRIVER_P_EMITTER: usize = 10;
const INPUT: usize = 11;
const FEEDBACK: usize = 12;
const DIFF_E_IN: usize = 13;
const DIFF_E_FB: usize = 14;
const TAIL: usize = 15;
const MIRROR: usize = 16;
const MILLER_IN: usize = 17;
const BIAS_TOP: usize = 18;
const BIAS_COLLECTOR: usize = 19;
const VAS: usize = 20;
const OUT: usize = 21;
const N: usize = 22;
const GROUND: usize = N;
const POS: usize = N + 1;
const NEG: usize = N + 2;
const SOURCE: usize = N + 3;
const M: usize = N + 4;
type Vector<T = f64> = [T; N];
type Voltages<T = f64> = [T; M];

#[derive(Clone, Copy, Debug)]
struct Connection(usize, usize);

impl Connection {
    #[inline]
    fn voltage<T: Number>(self, volts: &Voltages<T>) -> T {
        volts[self.0] - volts[self.1]
    }

    #[inline]
    fn current<T: Number>(self, kcl: &mut Voltages<T>, i: T) {
        kcl[self.0] += i;
        kcl[self.1] -= i;
    }

    /// Stamp the derivative of this branch's current with respect to the
    /// voltage drop on another branch (possibly this same branch).
    #[inline]
    fn slope<T: Number>(self, wrt: Self, a: &mut Matrix<T>, g: T) {
        if self.0 < N {
            if wrt.0 < N {
                *a.at_mut(self.0, wrt.0) += g;
            }
            if wrt.1 < N {
                *a.at_mut(self.0, wrt.1) -= g;
            }
        }
        if self.1 < N {
            if wrt.0 < N {
                *a.at_mut(self.1, wrt.0) -= g;
            }
            if wrt.1 < N {
                *a.at_mut(self.1, wrt.1) += g;
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Transistor {
    be: Connection,
    bc: Connection,
    ce: Connection,
    sign: f64,
    model: Bjt,
}

impl Transistor {
    const fn new(b: usize, c: usize, e: usize, sign: f64, model: Bjt) -> Self {
        Self {
            be: Connection(b, e),
            bc: Connection(b, c),
            ce: Connection(c, e),
            sign,
            model,
        }
    }

    /// The base-collector branch is a short (the diode-connected mirror
    /// transistor), so its currents and slopes cancel at one node.
    const fn diode(self) -> bool {
        self.bc.0 == self.bc.1
    }
}

const BJTS: [Transistor; 11] = [
    Transistor::new(INPUT, MILLER_IN, DIFF_E_IN, -1.0, SMALL_P),
    Transistor::new(FEEDBACK, MIRROR, DIFF_E_FB, -1.0, SMALL_P),
    Transistor::new(MIRROR, MILLER_IN, MIRROR_EN, 1.0, SMALL_N),
    Transistor::new(MIRROR, MIRROR, MIRROR_EP, 1.0, SMALL_N),
    Transistor::new(MILLER_IN, GROUND, VAS_BUFFER, 1.0, SMALL_N),
    Transistor::new(VAS_BUFFER, VAS, NEG, 1.0, SMALL_N),
    Transistor::new(BIAS_BASE, BIAS_COLLECTOR, VAS, 1.0, SMALL_N),
    Transistor::new(DRIVER_N_BASE, POS, DRIVER_N_EMITTER, 1.0, DRIVER_N),
    Transistor::new(DRIVER_P_BASE, NEG, DRIVER_P_EMITTER, -1.0, DRIVER_P),
    Transistor::new(DRIVER_N_EMITTER, POS, EN, 1.0, POWER_N),
    Transistor::new(DRIVER_P_EMITTER, NEG, EP, -1.0, POWER_P),
];

/// Each transistor's evaluation constants.
const DEVICES: [BjtLanes; BJTS.len()] = {
    let mut devices = [SMALL_N.lanes(); BJTS.len()];
    let mut i = 0;
    while i < BJTS.len() {
        devices[i] = BJTS[i].model.lanes();
        i += 1;
    }
    devices
};

/// The transistors evaluated four at a time, grouped by model. The last
/// lane repeats its neighbour so all-lane shortcuts still apply. Both
/// paths keep their results in this layout.
const BATCH: [[usize; 4]; 3] = [[2, 3, 4, 5], [0, 1, 6, 7], [8, 9, 10, 10]];

/// The batch and lane of each transistor.
const LANE: [(usize, usize); BJTS.len()] = {
    let mut lane = [(usize::MAX, 0); BJTS.len()];
    let mut b = BATCH.len();
    while b > 0 {
        b -= 1;
        let mut l = 4;
        while l > 0 {
            l -= 1;
            lane[BATCH[b][l]] = (b, l);
        }
    }
    let mut i = 0;
    while i < lane.len() {
        assert!(lane[i].0 < BATCH.len());
        i += 1;
    }
    lane
};

#[cfg(target_arch = "x86_64")]
static BATCHES: [BjtLanes<Simd4>; BATCH.len()] = {
    const fn gather(batch: [usize; 4]) -> BjtLanes<Simd4> {
        BjtLanes::gather([
            DEVICES[batch[0]],
            DEVICES[batch[1]],
            DEVICES[batch[2]],
            DEVICES[batch[3]],
        ])
    }
    [gather(BATCH[0]), gather(BATCH[1]), gather(BATCH[2])]
};

#[derive(Clone, Debug)]
pub(crate) struct Snapshot {
    point: Point,
    load: LoadState,
    supply: Supply,
    rendered: f64,
    damped: bool,
    requested: f64,
    request_step: f64,
    clip_holds: usize,
    overload: bool,
    overload_output: Option<OverloadOutput>,
    recovery: Option<Recovery>,
}

#[derive(Clone, Debug)]
pub(crate) struct FeedbackAmp {
    #[cfg(test)]
    fallback_audit: fallback_audit::FallbackAudit,
    steps: [Step; 3],
    damped_steps: [Step; 3],
    h: f64,
    adaptive: bool,
    feedback_gain: f64,
    point: Point,
    idle: Point,
    rendered: f64,
    damped: bool,
    requested: f64,
    request_step: f64,
    clip_holds: usize,
    overload: bool,
    overload_output: Option<OverloadOutput>,
    recovery: Option<Recovery>,
    fade_len: usize,
    pub(super) stats: super::se_triode::Stats,
    loads: [LoadFit; 3],
    load_state: LoadState,
    trial_load: LoadState,
    retry_load: LoadState,
    supply: Supply,
    chassis_lanes: usize,
    /// Evaluations earlier samples of this callback left unused under the
    /// lane cap, at most [`BORROW_MAX`]. Only steps at a rail draw on it,
    /// and it starts empty each callback ([`Self::begin_callback`]), so a
    /// callback never spends more than its own samples' caps.
    spare: usize,
    /// The lane credit after the last sample, when a lane charges one.
    credit: f64,
    /// Peak source request, released over about 10 ms.
    drive_peak: f64,
    /// Samples since the last credit skip.
    since_skip: usize,
}

impl FeedbackAmp {
    pub(super) fn new(
        parts: Parts,
        load: LoadFit,
        rate: f64,
        chassis_lanes: usize,
    ) -> Result<Self, String> {
        parts.validate()?;
        if !(8_000.0..=6_144_000.0).contains(&rate) || !(1..=2).contains(&chassis_lanes) {
            return Err("invalid feedback amplifier circuit rate or chassis".into());
        }
        let supply = Supply::new(parts.supply);
        let h = rate.recip();
        let [pos, neg] = supply.rail();
        let mut volts = [0.0; M];
        volts[POS] = pos;
        volts[NEG] = -neg;
        volts[TAIL] = 0.9;
        volts[DIFF_E_IN] = 0.62;
        volts[DIFF_E_FB] = 0.62;
        volts[MIRROR_EN] = -neg + 0.135;
        volts[MIRROR_EP] = -neg + 0.135;
        volts[MIRROR] = -neg + 0.75;
        volts[MILLER_IN] = -neg + 1.23;
        volts[VAS_BUFFER] = -neg + 0.62;
        volts[VAS] = -1.25;
        volts[DRIVER_P_BASE] = -1.24;
        volts[DRIVER_P_EMITTER] = -0.61;
        volts[DRIVER_N_BASE] = 1.24;
        volts[DRIVER_N_EMITTER] = 0.61;
        volts[BIAS_COLLECTOR] = 1.25;
        volts[BIAS_TOP] = 1.33;
        volts[BIAS_BASE] = -0.61;
        let hint = Point {
            volts,
            current: [0.0; REACTIVE_BRANCHES.len()],
            charge: [[0.0; 2]; BJTS.len()],
            draw: [0.0; 2],
        };
        // DC charge opens capacitors and shorts the winding through its
        // DCR. The DC load comes from the same fitted analog admittance.
        let load_dc = load.dc_conductance();
        let point = Step::new(parts, h, load_dc, true, false).solve::<false>(
            volts,
            &hint,
            Frame {
                load_current: 0.0,
                injection: 0.0,
            },
            100,
            &mut Budget::new(160),
        );
        let point = point.ok_or("feedback amplifier DC solution failed")?;
        let load_state = load.dc_state(point.volts[SPEAKER]);
        let loads = [
            load.at_step(h)
                .map_err(|_| "invalid feedback amplifier load")?,
            load.at_step(h * 0.5)
                .map_err(|_| "invalid feedback amplifier load")?,
            load.at_step(h * 0.25)
                .map_err(|_| "invalid feedback amplifier load")?,
        ];
        let build_steps = |damped| {
            std::array::from_fn(|i| {
                Step::new(parts, h / (1 << i) as f64, loads[i].g0, false, damped)
            })
        };
        let steps = build_steps(false);
        let damped_steps = build_steps(true);
        Ok(Self {
            #[cfg(test)]
            fallback_audit: Default::default(),
            steps,
            damped_steps,
            h,
            adaptive: super::resample::is_low_tier_rate(rate),
            feedback_gain: 1.0 + parts.feedback_ohm / parts.feedback_ground_ohm,
            point,
            idle: point,
            rendered: 0.0,
            damped: false,
            requested: 0.0,
            request_step: 0.0,
            clip_holds: 0,
            overload: false,
            overload_output: None,
            recovery: None,
            fade_len: Recovery::fade_len(rate),
            stats: Default::default(),
            trial_load: load_state.clone(),
            retry_load: load_state.clone(),
            loads,
            load_state,
            supply,
            chassis_lanes,
            spare: 0,
            credit: f64::INFINITY,
            drive_peak: 0.0,
            since_skip: usize::MAX,
        })
    }

    pub(super) fn new_for_chassis(
        parts: Parts,
        load: &crate::harmonics::output_stage::Load,
        rate: f64,
        chassis_lanes: usize,
    ) -> Result<Self, String> {
        let load = LoadFit::new(load, 1.0, rate.recip())?;
        Self::new(parts, load, rate, chassis_lanes)
    }

    pub(super) fn snapshot(&self) -> Snapshot {
        Snapshot {
            point: self.point,
            load: self.load_state.clone(),
            supply: self.supply,
            rendered: self.rendered,
            damped: self.damped,
            requested: self.requested,
            request_step: self.request_step,
            clip_holds: self.clip_holds,
            overload: self.overload,
            overload_output: self.overload_output,
            recovery: self.recovery,
        }
    }

    pub(super) fn restore(&mut self, snapshot: &Snapshot) {
        self.point = snapshot.point;
        self.load_state.clone_from(&snapshot.load);
        self.supply = snapshot.supply;
        self.rendered = snapshot.rendered;
        self.damped = snapshot.damped;
        self.requested = snapshot.requested;
        self.request_step = snapshot.request_step;
        self.clip_holds = snapshot.clip_holds;
        self.overload = snapshot.overload;
        self.overload_output = snapshot.overload_output;
        self.recovery = snapshot.recovery;
        self.spare = 0;
        self.credit = f64::INFINITY;
        self.drive_peak = 0.0;
        self.since_skip = usize::MAX;
    }

    pub(super) fn mains_hz(&self) -> f64 {
        self.steps[0].parts.supply.mains_hz
    }

    pub(super) fn held(&self) -> f64 {
        self.rendered / SPEAKER_V
    }

    pub(super) fn set_playback_rate(&mut self, output: f64, circuit: f64) {
        // The adaptive overload steps are tuned for the Low tier solving at
        // or above the output rate. A miss renders the bounded estimate at
        // every ratio: upsampling it stays within the stage's peak bound.
        self.adaptive &= output <= circuit;
    }

    pub(super) fn overload_active(&self) -> bool {
        self.overload
    }

    pub(super) fn overload_rendering(&self) -> bool {
        self.overload_active() || self.overload_output.is_some()
    }

    /// Heavy drive into the rail region, even before the first miss.
    /// Modest clipping tails keep the normal recovery credit.
    #[inline]
    pub(super) fn heavy_rail_drive(
        &self,
        input: f64,
        rails: Option<[f64; 2]>,
        overload_drive: f64,
    ) -> bool {
        input.abs() > overload_drive
            && self.drive_or_output_near_rail(
                safe_source(input * DRIVE_V),
                rails.unwrap_or_else(|| self.rail()),
            )
    }

    pub(super) fn adaptive_overload(&self) -> bool {
        self.adaptive
    }

    pub(super) fn normal_retry_due(&self) -> bool {
        self.overload_output
            .is_some_and(|state| !state.qualified() && state.until_normal_retry == 0)
    }

    /// Start a callback with an empty borrowing ledger.
    #[inline]
    pub(super) fn begin_callback(&mut self) {
        self.spare = 0;
    }

    #[cfg(test)]
    pub(super) fn borrow_ledger(&self) -> usize {
        self.spare
    }

    pub(super) fn lane_cap(&self) -> usize {
        if self.overload_active() && self.adaptive {
            OVERLOAD_ITER
        } else {
            ITER
        }
    }

    #[inline]
    pub(super) fn spend_credit(&mut self, credit: f64, evaluations: usize) -> f64 {
        self.credit = self.charge(credit, evaluations);
        self.credit
    }

    #[inline]
    fn charge(&self, credit: f64, evaluations: usize) -> f64 {
        let evaluations = evaluations as f64;
        // A full solve restores the normal iteration cap. Fast steps
        // can still be expensive while the bounded renderer is in use.
        let recovering = self.overload_rendering()
            && (self.request_step > FAST_RAIL_STEP
                || !self.overload_output.is_some_and(OverloadOutput::qualified));
        // The overload spend is tuned for the Low tier rates.
        if recovering && self.adaptive {
            let rails = [self.point.volts[POS], -self.point.volts[NEG]];
            let peak = self
                .overload_output
                .map_or(self.requested.abs(), |state| state.peak);
            if peak > DRIVE_V && self.drive_near_rail(peak, rails) {
                // Rail work can exhaust the reserve before the first
                // failed solve. Bound the spend without arming retries.
                return credit.min(RAIL_RESERVE) - 2.75 * evaluations;
            }
        } else if self.damped && self.adaptive && self.request_step >= CLIP_SOURCE_STEP {
            // Limit fast damped rail solves before the first miss.
            return credit.min(RAIL_RESERVE) - 2.0 * evaluations;
        }
        // A released source can pay for ordinary solves while they
        // qualify the exit, even if the overload latch is still set.
        credit - evaluations
    }

    pub(super) fn tick_normalized(
        &mut self,
        input: f64,
        external: Option<[f64; 2]>,
        cap: usize,
        work_limit: usize,
    ) -> (Option<f64>, usize, bool) {
        let input = safe_source(input * DRIVE_V);
        let rails = external.unwrap_or_else(|| self.rail());
        #[cfg(feature = "classab-research-solver")]
        let research = super::research::solver();
        #[cfg(feature = "classab-research-solver")]
        let cap = research
            .ceiling
            .unwrap_or_else(|| self.sample_cap(input, rails, cap));
        #[cfg(not(feature = "classab-research-solver"))]
        let cap = self.sample_cap(input, rails, cap);
        let cap = cap.min(work_limit);
        #[cfg(feature = "classab-research-solver")]
        let before = self.stats.held;
        #[cfg(feature = "classab-research-solver")]
        if research.sync_rails && external.is_none() {
            return self.research_sync_rails(input, cap);
        }
        let (output, used, damped) =
            self.tick_at_with_limit::<false>(input, rails, 0.0, cap, work_limit);
        if external.is_none() {
            self.advance_local_supply();
        }
        #[cfg(feature = "classab-research-solver")]
        if research.trace {
            let status = u8::from(self.stats.held != before);
            self.research_log(input, rails, output.unwrap_or(self.rendered), used, status);
        }
        (output.map(|v| v / SPEAKER_V), used, damped)
    }

    pub(super) fn skipped(&mut self, input: f64, external: Option<[f64; 2]>) -> f64 {
        let input = safe_source(input * DRIVE_V);
        let rails = external.unwrap_or_else(|| self.rail());
        #[cfg(test)]
        self.fallback_audit.record(true);
        self.since_skip = 0;
        let hold = self.can_hold_clip(input, rails);
        self.prepare_overload_output(input, rails);
        // A skip after recent rail drive would otherwise start a recovery
        // fade inside a clipping waveform.
        let output = if self.overload_rendering()
            || self.recent_rail_drive(rails)
            || self.drive_or_output_near_rail(input, rails)
        {
            // Budget exhaustion can need a clipped render before a
            // failed solve. It does not arm the solver's retry latch.
            self.render_overload(None, input, rails)
        } else if hold {
            self.clip_holds += 1;
            self.rendered
        } else {
            self.begin_recovery();
            self.render_recovery(None)
        };
        self.count_clip(rails);
        self.remember_request(input);
        if external.is_none() {
            self.advance_local_supply();
        }
        #[cfg(feature = "classab-research-solver")]
        if super::research::solver().trace {
            self.research_log(input, rails, output, 0, 2);
        }
        output / SPEAKER_V
    }

    pub(super) fn rail(&self) -> [f64; 2] {
        self.supply.rail()
    }

    #[cfg(test)]
    pub(super) fn mains_phase(&self) -> f64 {
        self.supply.phase()
    }

    pub(super) fn draw(&self) -> ([f64; 2], [f64; 2]) {
        (self.point.draw, self.idle.draw)
    }

    // The shared chassis owns one rectifier in the left lane. Only the
    // signal and load histories affect the right lane's next solve.
    pub(super) fn same_signal_state(&self, other: &Self) -> bool {
        #[cfg(test)]
        if self.fallback_audit != other.fallback_audit {
            return false;
        }
        self.point == other.point
            && self.load_state == other.load_state
            && self.rendered == other.rendered
            && self.damped == other.damped
            && self.requested == other.requested
            && self.request_step == other.request_step
            && self.clip_holds == other.clip_holds
            && self.overload == other.overload
            && self.overload_output == other.overload_output
            && self.recovery == other.recovery
            && self.spare == other.spare
            && self.credit.to_bits() == other.credit.to_bits()
            && self.drive_peak == other.drive_peak
            && self.since_skip == other.since_skip
    }

    pub(super) fn copy_signal_state(&mut self, other: &Self) {
        self.point = other.point;
        self.load_state.clone_from(&other.load_state);
        self.rendered = other.rendered;
        self.damped = other.damped;
        self.requested = other.requested;
        self.request_step = other.request_step;
        self.clip_holds = other.clip_holds;
        self.overload = other.overload;
        self.overload_output = other.overload_output;
        self.recovery = other.recovery;
        self.stats = other.stats;
        self.spare = other.spare;
        self.credit = other.credit;
        self.drive_peak = other.drive_peak;
        self.since_skip = other.since_skip;
        #[cfg(test)]
        {
            self.fallback_audit = other.fallback_audit;
        }
    }

    /// The chassis rectifier this lane owns and its solver step, for a
    /// caller that advances the shared rail itself.
    pub(super) fn supply_mut(&mut self) -> (&mut Supply, f64) {
        (&mut self.supply, self.h)
    }

    pub(super) fn advance_supply(&mut self, draw: [f64; 2]) {
        self.supply.advance(draw, self.h);
    }

    #[cfg(test)]
    pub(super) fn reset(&mut self) {
        self.reset_circuit();
        self.rendered = 0.0;
        self.recovery = None;
    }

    fn reset_circuit(&mut self) {
        self.point = self.idle;
        self.damped = false;
        self.clip_holds = 0;
        self.overload = false;
        self.overload_output = None;
        self.loads[0].reset_dc_state(&mut self.load_state, self.idle.volts[SPEAKER]);
    }

    #[cfg(test)]
    pub(super) fn tick(
        &mut self,
        input: f64,
        external: Option<[f64; 2]>,
        cap: usize,
    ) -> (Option<f64>, usize) {
        let result =
            self.tick_at::<false>(input, external.unwrap_or_else(|| self.rail()), 0.0, cap);
        if external.is_none() {
            self.advance_local_supply();
        }
        result
    }

    fn advance_local_supply(&mut self) {
        let (draw, idle) = self.draw();
        self.advance_supply(std::array::from_fn(|i| {
            draw[i] + idle[i] * (self.chassis_lanes - 1) as f64
        }));
    }

    #[cfg(test)]
    pub(super) fn tick_at<const DENSE: bool>(
        &mut self,
        input: f64,
        rails: [f64; 2],
        injection: f64,
        cap: usize,
    ) -> (Option<f64>, usize) {
        let (output, used, _) =
            self.tick_at_with_limit::<DENSE>(input, rails, injection, cap, usize::MAX);
        (output, used)
    }

    fn tick_at_with_limit<const DENSE: bool>(
        &mut self,
        input: f64,
        rails: [f64; 2],
        injection: f64,
        cap: usize,
        work_limit: usize,
    ) -> (Option<f64>, usize, bool) {
        let input = safe_source(input);
        if work_limit != usize::MAX {
            // The lane's overload limit is engaged: its per-callback work
            // bound wins. Borrow only from what later samples leave unused.
            self.spare = 0;
        }
        if cap == 0 {
            return (None, 0, false);
        }
        #[cfg(feature = "classab-research-solver")]
        if super::research::solver().accepted {
            return self.research_accepted::<DENSE>(input, rails, injection, cap);
        }
        let normal_retry = if self.overload_output.is_some() {
            let due = !DENSE && cap >= OVERLOAD_ITER && self.normal_retry_due();
            self.prepare_overload_output(input, rails);
            due
        } else {
            false
        };
        let drive = self
            .recovery
            .as_ref()
            .map_or(input, |recovery| recovery.drive(input, self.fade_len));
        let (solved, used, damped) = if normal_retry {
            self.retry_normal(drive, rails, injection, work_limit)
        } else {
            self.solve_frame_from::<DENSE, false>(drive, rails, injection, cap, None)
        };
        let output = self.finish_frame(solved, used, input, rails);
        self.remember_request(input);
        (Some(output), used, damped)
    }

    #[cold]
    fn retry_normal(
        &mut self,
        input: f64,
        rails: [f64; 2],
        injection: f64,
        work_limit: usize,
    ) -> (Option<f64>, usize, bool) {
        let state = self.overload_output.expect("scheduled normal retry");
        let restart = state.restart_retry && self.release_drive(state.peak, rails);
        let previous = (self.point, self.damped, self.clip_holds);
        if restart {
            // Test the ordinary predictor from quiescent companions if
            // a full-budget attempt on the last checked point failed.
            // Keep the old electrical state until the new solve commits.
            std::mem::swap(&mut self.load_state, &mut self.retry_load);
            self.point = self.idle;
            self.damped = false;
            self.clip_holds = 0;
            self.loads[0].reset_dc_state(&mut self.load_state, self.idle.volts[SPEAKER]);
        }
        let overload = std::mem::take(&mut self.overload);
        let cap = self.sample_cap(input, rails, ITER).min(work_limit);
        let (solved, used, damped) =
            self.solve_frame_from::<false, true>(input, rails, injection, cap, None);
        if solved.is_none() && restart {
            (self.point, self.damped, self.clip_holds) = previous;
            std::mem::swap(&mut self.load_state, &mut self.retry_load);
        }

        let mut state = self
            .overload_output
            .expect("normal retry keeps the renderer");
        state.until_normal_retry = NORMAL_RETRY_INTERVAL - 1;
        state.restart_retry = solved.is_none() && !restart;
        if solved.is_some() {
            // A full-tolerance commit qualifies even if the output is
            // clipping. The reduced solver and its credit debt cannot
            // invalidate the full solver's result between these probes.
            state.normal_checks += 1;
            if restart {
                state.reseeded = true;
                state.missed_frames = 0;
                state.blend = state.blend.max(self.fade_len);
            }
        } else {
            state.normal_checks = 0;
        }
        self.overload = overload && state.normal_checks < NORMAL_RETRY_PASSES;
        self.overload_output = Some(state);
        (solved, used, damped)
    }

    #[inline]
    fn finish_frame(
        &mut self,
        solved: Option<f64>,
        used: usize,
        input: f64,
        rails: [f64; 2],
    ) -> f64 {
        #[cfg(test)]
        self.fallback_audit.record(
            solved.is_none()
                || self.overload_output.is_some_and(|state| state.blend > 0)
                || self.recovery.is_some(),
        );
        let output = self.finish_solved(solved, used, input, rails);
        self.count_clip(rails);
        output
    }

    /// Counts an output sample at the clip ([`super::se_triode::Stats::clipped`]).
    #[inline]
    fn count_clip(&mut self, rails: [f64; 2]) {
        if self.overload_rendering() || self.output_near_rail(rails) {
            self.stats.clipped += 1;
        }
    }

    fn finish_solved(
        &mut self,
        solved: Option<f64>,
        used: usize,
        input: f64,
        rails: [f64; 2],
    ) -> f64 {
        self.stats.iters += used as u64;
        self.stats.max_iter = self.stats.max_iter.max(used);
        self.spare = (self.spare + self.lane_cap())
            .saturating_sub(used)
            .min(BORROW_MAX);
        if let Some(output) = solved {
            if self.overload_output.is_some() {
                return self.render_overload(Some(output), input, rails);
            }
            let clean = output - self.idle.volts[SPEAKER];
            if self.recovery.is_none() {
                self.rendered = clean;
                clean
            } else {
                self.render_recovery(Some(clean))
            }
        } else {
            self.finish_miss(input, rails)
        }
    }

    #[cold]
    fn finish_miss(&mut self, input: f64, rails: [f64; 2]) -> f64 {
        self.stats.held += 1;
        if !self.overload && self.drive_or_output_near_rail(input, rails) {
            self.overload = true;
            if let Some(state) = &mut self.overload_output {
                state.normal_checks = 0;
            }
        }
        // As for a skip: a miss after recent rail drive (often the release
        // step itself) would otherwise start a recovery fade.
        if self.overload_rendering() || self.recent_rail_drive(rails) {
            return self.render_overload(None, input, rails);
        }
        if self.can_hold_clip(input, rails) {
            self.clip_holds += 1;
            if self.recovery.is_some() {
                return self
                    .render_recovery(Some(self.point.volts[SPEAKER] - self.idle.volts[SPEAKER]));
            }
            return self.rendered;
        }
        self.begin_recovery();
        self.render_recovery(None)
    }

    /// The source drove the rail within about the last 10 ms, or the
    /// last committed sample was on the clip companion.
    fn recent_rail_drive(&self, rails: [f64; 2]) -> bool {
        self.damped || self.drive_near_rail(self.drive_peak, rails)
    }

    fn drive_or_output_near_rail(&self, input: f64, rails: [f64; 2]) -> bool {
        self.drive_near_rail(input.abs().max(self.requested.abs()), rails)
            || self.output_near_rail(rails)
    }

    fn output_near_rail(&self, rails: [f64; 2]) -> bool {
        self.point.volts[OUT] > 0.88 * rails[0] || self.point.volts[OUT] < -0.88 * rails[1]
    }

    fn drive_near_rail(&self, peak: f64, rails: [f64; 2]) -> bool {
        peak * self.feedback_gain >= 0.88 * rails[0].min(rails[1])
    }

    fn release_drive(&self, peak: f64, rails: [f64; 2]) -> bool {
        peak <= DRIVE_V || !self.drive_near_rail(peak, rails)
    }

    fn record_checked_solve(&mut self, strict: bool) {
        if let Some(state) = &mut self.overload_output {
            if strict {
                state.strict_frames = state.strict_frames.saturating_add(1);
                state.subrail_frames = state.subrail_frames.saturating_add(1);
            } else {
                state.strict_frames = 0;
                state.subrail_frames = 0;
            }
        }
    }

    #[inline]
    fn slow_request(&self, input: f64) -> bool {
        self.request_step < CLIP_SOURCE_STEP && (input - self.requested).abs() < CLIP_SOURCE_STEP
    }

    #[inline]
    fn remember_request(&mut self, input: f64) {
        self.request_step = (input - self.requested).abs();
        self.requested = input;
        self.drive_peak = input
            .abs()
            .max(self.drive_peak * (1.0 - DRIVE_PEAK_RELEASE * self.h));
        self.since_skip = self.since_skip.saturating_add(1);
    }

    /// A short miss while the output is already on a rail can retain the
    /// last checked point. Keep the rail clock running and retry on the
    /// next sample. A prolonged miss or a fast-moving input uses recovery.
    fn can_hold_clip(&self, input: f64, rails: [f64; 2]) -> bool {
        if !self.slow_request(input) {
            return self.clip_holds == 0 && self.recovery.is_none() && self.near_rail(input, rails);
        }
        let duration = if self.on_rail(input, rails) {
            3 * self.fade_len
        } else {
            self.fade_len / 2
        };
        self.clip_holds < duration
    }

    fn on_rail(&self, input: f64, rails: [f64; 2]) -> bool {
        let out = self.point.volts[OUT];
        let demand = input * self.feedback_gain;
        (out > rails[0] - 4.0 && demand > rails[0] - 6.0)
            || (out < -rails[1] + 4.0 && demand < -rails[1] + 6.0)
    }

    fn near_rail(&self, input: f64, rails: [f64; 2]) -> bool {
        let p = &self.point.volts;
        let gain = self.feedback_gain;
        let change = input - p[SOURCE];
        let demand = (p[INPUT] + change) * gain;
        // Keep the damped companion for the first frame after clipped
        // drive releases quickly. Later frames follow their own rails.
        p[OUT] > 0.88 * rails[0]
            || p[OUT] < -0.88 * rails[1]
            || demand > 0.88 * rails[0]
            || demand < -0.88 * rails[1]
            || gain * input > rails[0] - 4.5
            || gain * input < -rails[1] + 4.5
            || (self.damped
                && self.requested.abs() > p[SOURCE].abs() + 0.001
                && change.abs() > 0.06)
    }

    /// A slowly driven rail transition can take extra junction-limited
    /// corrections. Keep a fixed ceiling and charge every correction to
    /// the lane credit. Fast source steps use the ordinary ceiling.
    fn sample_cap(&self, input: f64, rails: [f64; 2], cap: usize) -> usize {
        let v = &self.point.volts;
        if cap == ITER
            && !self.overload
            && self.slow_request(input)
            && (v[OUT] > 0.75 * rails[0] || v[OUT] < -0.75 * rails[1])
        {
            if self.clip_holds == 0 { CLIP_ITER } else { 24 }
        } else {
            cap
        }
    }

    #[cfg(test)]
    fn solve_frame<const DENSE: bool>(
        &mut self,
        input: f64,
        rails: [f64; 2],
        injection: f64,
        cap: usize,
    ) -> (Option<f64>, usize) {
        let (output, used, _) =
            self.solve_frame_from::<DENSE, false>(input, rails, injection, cap, None);
        (output, used)
    }

    fn solve_frame_from<const DENSE: bool, const NORMAL: bool>(
        &mut self,
        input: f64,
        rails: [f64; 2],
        injection: f64,
        cap: usize,
        guess: Option<Voltages>,
    ) -> (Option<f64>, usize, bool) {
        #[cfg(feature = "classab-research-solver")]
        let research = super::research::solver();
        #[cfg(feature = "classab-research-solver")]
        let damped = !DENSE && research.damped_companions && self.near_rail(input, rails);
        #[cfg(not(feature = "classab-research-solver"))]
        let damped = !DENSE && self.near_rail(input, rails);
        #[cfg(feature = "classab-research-solver")]
        if let Some(limited) = research.solver.newton() {
            return self.research_newton(input, rails, injection, cap, damped, limited);
        }
        // Entering, holding or leaving a rail can take more corrections
        // than ordinary samples. Fund them from the ledger. Adaptive
        // playback answers a stalled step with its overload controller.
        #[cfg(feature = "classab-research-solver")]
        let borrows = research.solver.borrows();
        #[cfg(not(feature = "classab-research-solver"))]
        let borrows = true;
        let borrow = if borrows
            && (damped || self.damped)
            && !self.adaptive
            && cap >= ITER
            && guess.is_none()
            && !NORMAL
            && !self.overload
            && self.overload_output.is_none()
            && self.credit * self.h >= BORROW_CREDIT_SHARE * super::BUDGET * super::RESERVE_S
        {
            self.spare
        } else {
            0
        };
        let extend = borrow.min(BORROW_EXTEND);
        let held = borrow - extend;
        let mut budget = Budget::new(cap + borrow);
        #[cfg(feature = "classab-research-solver")]
        let releases = research.solver.releases();
        #[cfg(not(feature = "classab-research-solver"))]
        let releases = true;
        let release =
            if releases && self.damped && !DENSE && guess.is_none() && self.near_release_region() {
                self.rail_release(input, rails)
            } else {
                None
            };
        // Backward Euler retains too much reverse diffusion charge when
        // one step spans buffer cutoff or the saturated VAS discharge.
        // Give the existing half-step companions the release seed before
        // spending this sample's budget on a full step. Try this only
        // with the clip budget, which leaves room for another solve.
        #[cfg(feature = "classab-research-solver")]
        let substeps = research.solver.substeps();
        #[cfg(not(feature = "classab-research-solver"))]
        let substeps = true;
        if substeps
            && damped
            && cap > ITER
            && matches!(
                release,
                Some(release::RailRelease::BufferCutoff | release::RailRelease::Discharge)
            )
            && let Some(output) =
                self.solve_damped_halves(input, rails, injection, &mut budget, true)
        {
            return (Some(output), budget.used(), damped);
        }
        // After a missed overload frame, lead with smaller steps on
        // fast rail transitions. Both steps share the original work cap.
        if substeps
            && !NORMAL
            && damped
            && release.is_none()
            && self.overload
            && cap >= OVERLOAD_ITER
            && (input - self.point.volts[SOURCE]).abs() > FAST_RAIL_STEP
            && !self.on_rail(input, rails)
            && let Some(output) =
                self.solve_damped_halves(input, rails, injection, &mut budget, false)
        {
            return (Some(output), budget.used(), damped);
        }
        if budget.used() != 0 && budget.remaining() < OVERLOAD_ITER / 2 {
            return (None, budget.used(), damped);
        }
        let load_j = self.loads[0].history(&self.load_state);
        let primary = if damped {
            &self.damped_steps[0]
        } else {
            &self.steps[0]
        };
        let frame = Frame {
            load_current: load_j,
            injection,
        };
        let voltages = guess.unwrap_or_else(|| {
            if let Some(release) = release {
                self.predict_rail_release(release, input, rails, frame, primary, &self.point)
            } else if damped {
                self.predict_damped(input, rails, injection, load_j, 0, &self.point)
            } else {
                self.predict(input, rails, injection, load_j)
            }
        });
        // The discharge and slew regions meet when the stored base
        // current can just hold the VAS on. Reserve an alternate seed on
        // the ordinary clip budget when the discharge solve stalls.
        let alternate_slew =
            damped && cap == ITER && release == Some(release::RailRelease::Discharge);
        // Adaptive playback already responds to a stalled full step
        // through its overload controller. Preserve its retry timing.
        let continue_discharge = alternate_slew && !self.adaptive;
        let first_cap = if alternate_slew && !continue_discharge {
            ITER - SLEW_RETRY_ITER
        } else if damped && cap > ITER {
            cap.min(24) + extend
        } else {
            cap + extend
        };
        let allow_relaxed = !NORMAL
            && damped
            && release.is_none()
            && self.adaptive
            && (OVERLOAD_ITER..=ITER).contains(&cap)
            && (self.overload || !self.slow_request(input));
        let point = if continue_discharge {
            primary.solve_limited::<DENSE, true, true>(
                voltages,
                &self.point,
                frame,
                first_cap,
                &mut budget,
                allow_relaxed,
            )
        } else if damped {
            primary.solve_limited::<DENSE, true, false>(
                voltages,
                &self.point,
                frame,
                first_cap,
                &mut budget,
                allow_relaxed,
            )
        } else {
            primary
                .solve::<DENSE>(voltages, &self.point, frame, first_cap, &mut budget)
                .map(|point| (point, true))
        };
        if let Some((point, strict)) = point.filter(|(p, _)| accept(p, rails)) {
            self.record_checked_solve(strict);
            self.stats.full += 1;
            self.clip_holds = 0;
            let output = self.commit_full(point, damped);
            return (Some(output), budget.used(), damped);
        }
        if damped && budget.remaining().saturating_sub(held) >= SLEW_RETRY_ITER {
            let warm = if alternate_slew {
                self.predict_rail_release(
                    release::RailRelease::Slew,
                    input,
                    rails,
                    frame,
                    primary,
                    &self.point,
                )
            } else {
                self.predict(input, rails, injection, load_j)
            };
            let limit = budget.remaining().saturating_sub(held).min(24);
            if let Some((point, strict)) = primary
                .solve_limited::<DENSE, true, false>(
                    warm,
                    &self.point,
                    frame,
                    limit,
                    &mut budget,
                    allow_relaxed,
                )
                .filter(|(point, _)| accept(point, rails))
            {
                self.record_checked_solve(strict);
                self.stats.full += 1;
                self.clip_holds = 0;
                let output = self.commit_full(point, damped);
                return (Some(output), budget.used(), damped);
            }
        }

        let output = if substeps {
            self.retry_frame::<DENSE>(input, rails, injection, damped, &mut budget)
        } else {
            None
        };
        (output, budget.used(), damped)
    }

    #[cold]
    fn solve_damped_halves(
        &mut self,
        input: f64,
        rails: [f64; 2],
        injection: f64,
        budget: &mut Budget,
        release: bool,
    ) -> Option<f64> {
        let (point, strict) = self.try_damped_halves(input, rails, injection, budget, release)?;
        Some(self.commit_substeps(point, true, 2, strict))
    }

    #[cold]
    fn retry_frame<const DENSE: bool>(
        &mut self,
        input: f64,
        rails: [f64; 2],
        injection: f64,
        damped: bool,
        budget: &mut Budget,
    ) -> Option<f64> {
        let (divisions, point) =
            self.try_substeps::<DENSE>(input, rails, injection, damped, budget)?;
        Some(self.commit_substeps(point, damped, divisions, true))
    }

    fn commit_substeps(
        &mut self,
        point: Point,
        damped: bool,
        divisions: usize,
        strict: bool,
    ) -> f64 {
        self.record_checked_solve(strict);
        self.stats.record_substeps(divisions);
        self.point = point;
        self.damped = damped;
        self.clip_holds = 0;
        std::mem::swap(&mut self.load_state, &mut self.trial_load);
        point.volts[SPEAKER]
    }

    fn commit_full(&mut self, point: Point, damped: bool) -> f64 {
        self.damped = damped;
        self.point = point;
        let output = point.volts[SPEAKER];
        self.loads[0].commit(&mut self.load_state, output);
        output
    }
}

fn safe_source(input: f64) -> f64 {
    if input.is_finite() {
        input.clamp(-12.0, 12.0)
    } else {
        0.0
    }
}
