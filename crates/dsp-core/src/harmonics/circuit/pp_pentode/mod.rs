//! Class-AB push-pull pentodes with fixed bias, a long-tailed pair, and
//! global feedback from the loaded secondary into the same DK solve.

mod devices;
pub(super) mod law;
pub(super) mod supply;

use self::devices::{COUPLED_COUNT, Devices, OFF_COUNT, SENSE_RATIO};
use self::supply::Supply;
use super::devices::MAXOFF;
use super::load::{LoadFit, LoadState};
use super::se_triode::{MAX_LAG, MIN_SUB_ITER, Stats};
use super::solver::dk::{Dk, DkState, Integrator, MAXK, Netlist};
use super::solver::newton;
use crate::harmonics::output_stage::Load;
use audivane_protocol::HarmonicsSag;
use audivane_protocol::circuit::{
    PP_OUTPUT_TRANSFORMER, PpPentodeCircuit, PpSupply, PpTransformer,
};
use std::f64::consts::{PI, TAU};
use std::sync::atomic::{AtomicBool, Ordering};

/// Newton iterations per attempt, with the total limit supplied by the channel.
pub const ITER: usize = 12;

const BIAS_CURRENT: f64 = 35e-3;
const FRONT_CURRENT: f64 = 5e-3;
const SCREEN_STOPPER: f64 = 820.0;
/// 16 V peak (16 W mean sine power into the nominal 8 ohm load).
const SECONDARY_REF_V: f64 = 16.0;
/// Voltage-stage small-signal gain ahead of the primary-referred long
/// tail/feedback model. The bench computes its own internal grid drive;
/// this gain refers that drive back to the physical line jack.
const INPUT_STAGE_GAIN: f64 = 300.0;
const HALF_ARM_FACTOR: f64 = 1.5;
const PORT_COUNT: usize = COUPLED_COUNT + 2;
const RAIL: usize = 0;
const INPUT: usize = 1;
const BIAS: usize = 2;
const LOAD: usize = 3;
type Sources = [f64; 4];

fn netlist(c: &PpPentodeCircuit, load_g0: f64, closed: bool) -> Netlist {
    let mut n = Netlist::default();
    let rail = n.node();
    let centre = n.node();
    let bias = n.node();
    n.vsrc(rail, 0);
    // Exact T equivalent of the coupled half primaries. The negative
    // common arm leaves the sandwich winding's small positive
    // common-mode inductance, while the core port carries differential flux.
    let t = c.transformer;
    let half_arm = HALF_ARM_FACTOR * t.primary_h;
    let leakage = t.leakage_mh * 1e-3;
    let common_mode = leakage * 13.0 / 36.0;
    n.l(centre, rail, common_mode - half_arm * 0.5);
    let screen_bus = n.node();
    n.r(rail, screen_bus, c.screen_feed_ohm);
    n.c(screen_bus, 0, 33e-6);
    let [(cold, cold_grid), (hot, hot_grid)] =
        [t.left_winding_ohm, t.right_winding_ohm].map(|winding_ohm| {
            let end = n.node();
            let plate = n.node();
            let grid = n.node();
            let screen = n.node();
            n.l(centre, end, half_arm);
            n.c(end, 0, 500e-12);
            n.r(end, plate, winding_ohm);
            n.r(grid, bias, 150e3);
            n.r(screen_bus, screen, SCREEN_STOPPER);
            n.port(plate, 0);
            n.port(screen, 0);
            (end, grid)
        });
    let after_leakage = n.node();
    let output = n.node();
    n.l(hot, after_leakage, leakage);
    n.r(
        after_leakage,
        output,
        t.primary_ohm / t.nominal_ohm * t.secondary_ohm,
    );
    n.c(output, cold, t.winding_nf * 1e-9);
    n.r(output, cold, load_g0.recip());
    let input = n.node();
    n.vsrc(input, cold);
    n.vsrc(bias, 0);
    n.port(hot, cold);
    let feedback_ref = if closed { output } else { cold };
    let sense = n.node();
    n.r(input, sense, 1e9 * (1.0 - SENSE_RATIO));
    n.r(sense, feedback_ref, 1e9 * SENSE_RATIO);
    n.port(sense, feedback_ref);
    // Keep the isolated grids together so DK can evaluate the two
    // blocks of the port map separately.
    n.port(cold_grid, 0);
    n.port(hot_grid, 0);
    n.isrc(output, cold);
    n.output(output, cold);
    n
}

#[derive(Clone, Debug)]
struct Solver {
    dk: Dk,
    load: LoadFit,
    isolated_grids: bool,
}

impl Solver {
    fn new(c: &PpPentodeCircuit, load: LoadFit, h: f64, closed: bool) -> Result<Self, String> {
        let net = netlist(c, load.g0, closed);
        let mut dk = Dk::new(&net, h, Integrator::Trapezoidal)?;
        dk.max_iter = ITER;
        dk.max_dv = 220.0;
        // The LTP and common-mode flyback can take large steps across a knee.
        dk.predict = false;
        let isolated_grids = devices::has_isolated_grids(dk.port_map());
        Ok(Self {
            dk,
            load,
            isolated_grids,
        })
    }

    #[inline]
    fn step(
        &mut self,
        u: &mut Sources,
        dev: &mut Devices,
        load: &mut LoadState,
        out: &mut [f64; 1],
        cap: usize,
    ) -> (usize, bool) {
        u[LOAD] = self.load.history(load);
        let (used, ok) = if self.isolated_grids {
            self.dk
                .solve_with_linear_step::<_, PORT_COUNT, COUPLED_COUNT>(
                    u,
                    dev,
                    out,
                    cap,
                    devices::newton_step,
                )
        } else {
            self.dk.solve(u, dev, out, cap)
        };
        if ok {
            self.load.commit(load, out[0]);
        }
        (used, ok)
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct InputState {
    x: f64,
    hp: f64,
    low: f64,
}

#[derive(Clone, Copy, Debug)]
struct InputFilter {
    hp_a: f64,
    lead_a: f64,
}

impl InputFilter {
    fn new(h: f64) -> Self {
        let g = (PI * 4.96 * h).tan();
        let lead = PI * 70e3 * h;
        Self {
            hp_a: (1.0 - g) / (1.0 + g),
            lead_a: lead / (1.0 + lead),
        }
    }

    #[inline]
    fn step(&self, s: &mut InputState, x: f64) -> f64 {
        let hp = self.hp_a * s.hp + 0.5 * (1.0 + self.hp_a) * (x - s.x);
        let dx = (hp - s.low) * self.lead_a;
        let low = s.low + dx;
        *s = InputState {
            x,
            hp,
            low: low + dx,
        };
        low + (70.0 / 30.0) * (hp - low)
    }
}

fn settle(
    c: &PpPentodeCircuit,
    rail: f64,
    bias: f64,
    load_g0: f64,
) -> Result<(Dk, Devices), String> {
    let mut dk = Dk::new(
        &netlist(c, load_g0, true),
        0.0005,
        Integrator::BackwardEuler,
    )?;
    dk.max_iter = 32;
    dk.predict = false;
    let mut dev = Devices::new(
        rail,
        c.transformer.saturation_vs,
        c.transformer.primary_h,
        HALF_ARM_FACTOR * c.transformer.primary_h,
    );
    let mut u = [0.0; 4];
    let mut out = [0.0];
    for s in 0..3600 {
        let ramp = (s as f64 / 300.0).min(1.0);
        u[RAIL] = (rail * ramp).max(1.0);
        u[BIAS] = bias * ramp;
        dev.rail = u[RAIL];
        if !dk.solve(&u, &mut dev, &mut out, 32).1 {
            return Err("PP pentode failed to settle its DC operating point".into());
        }
    }
    if dev
        .observed
        .plate_a
        .iter()
        .any(|i| (i - BIAS_CURRENT).abs() >= 0.05 * BIAS_CURRENT)
    {
        return Err("PP pentode cannot reach its nominal idle plate current".into());
    }
    Ok((dk, dev))
}

fn idle_supply(
    params: PpSupply,
    screen_feed: f64,
    t: PpTransformer,
    chassis_channels: usize,
) -> (Supply, f64, f64) {
    let channels = chassis_channels.max(1) as f64;
    let plate_dcr = 0.5 * (t.left_winding_ohm + t.right_winding_ohm);
    let nominal_draw = 2.0 * (BIAS_CURRENT + 3.6e-3) + FRONT_CURRENT;
    let (_, rail) = Supply::new(params, nominal_draw * channels);
    let (_, screen) = devices::idle(rail, screen_feed, plate_dcr);
    let draw = 2.0 * (BIAS_CURRENT + screen) + FRONT_CURRENT;
    let (supply, rail) = Supply::new(params, draw * channels);
    (supply, rail, draw)
}

/// One tube of the stock pair at its nominal idle (unit scale, no
/// mismatch): the custom circuit `U` part's DC reference.
#[cfg(any(test, feature = "custom-circuit-research"))]
#[derive(Clone, Copy, Debug)]
pub struct NominalIdle {
    /// The settled B+ for one channel, V.
    pub rail_v: f64,
    /// Plate DC resistance, the mean half-primary winding, ohm.
    pub plate_ohm: f64,
    /// Screen feed per tube: twice the shared feed (both tubes draw the
    /// same current through it) plus the stopper, ohm.
    pub screen_ohm: f64,
    /// Fixed grid bias, V.
    pub grid_v: f64,
    /// Idle plate current, A.
    pub plate_a: f64,
    /// Idle screen current, A.
    pub screen_a: f64,
}

#[cfg(any(test, feature = "custom-circuit-research"))]
pub fn nominal_idle(c: &PpPentodeCircuit) -> NominalIdle {
    let t = c.transformer;
    let (_, rail, _) = idle_supply(c.supply, c.screen_feed_ohm, t, 1);
    let plate_ohm = 0.5 * (t.left_winding_ohm + t.right_winding_ohm);
    let (grid_v, screen_a) = devices::idle(rail, c.screen_feed_ohm, plate_ohm);
    NominalIdle {
        rail_v: rail,
        plate_ohm,
        screen_ohm: 2.0 * c.screen_feed_ohm + SCREEN_STOPPER,
        grid_v,
        plate_a: BIAS_CURRENT,
        screen_a,
    }
}

/// Reduce the physical CLC load step to the fitted curve's sag envelope.
/// The class-AB reference is a fixed-bias 35 mA pair on a 4.3 k primary:
/// stays at its standing current while both tubes conduct, then follows
/// the one-sided reflected peak current after one tube cuts off.
pub(crate) fn fitted_sag(
    supply: PpSupply,
    nominal_peak_v: f64,
    nominal_ohm: f64,
    chassis_channels: usize,
) -> Result<HarmonicsSag, String> {
    supply.validate()?;
    if !(nominal_peak_v.is_finite()
        && nominal_peak_v > 0.0
        && nominal_ohm.is_finite()
        && nominal_ohm > 0.0)
    {
        return Err(
            "PP fitted supply needs finite positive nominal output voltage and load".into(),
        );
    }
    let transformer = PP_OUTPUT_TRANSFORMER;
    let reflected_peak_a = nominal_peak_v / (nominal_ohm * transformer.primary_ohm).sqrt();
    let hz = supply.mains_hz.unwrap_or(60.0);
    let physical = PpSupply {
        mains_hz: Some(hz),
        ..supply
    };
    let (idle_state, idle_rail, idle_load) =
        idle_supply(physical, 2_200.0, transformer, chassis_channels);
    if reflected_peak_a <= BIAS_CURRENT {
        return Ok(HarmonicsSag::new(0.0, 1.0, 1.0));
    }
    let onset = (BIAS_CURRENT / reflected_peak_a).asin();
    let plate_load = 4.0 / PI * (BIAS_CURRENT * onset + reflected_peak_a * onset.cos());
    // The screen current follows the space current to first order. The
    // screen feed's separate transient is outside this rail-only fit.
    let screen_share = (idle_load - FRONT_CURRENT) / (2.0 * BIAS_CURRENT);
    let channels = chassis_channels.max(1) as f64;
    let loud_load = channels * (idle_load + screen_share * (plate_load - 2.0 * BIAS_CURRENT));
    let idle_load = channels * idle_load;
    let (loud_state, loud_rail) = Supply::new(physical, loud_load);
    let depth = 20.0 * (idle_rail / loud_rail).log10();
    let sag = HarmonicsSag::new(
        depth,
        supply::envelope_ms(idle_state, hz, loud_load, idle_rail, loud_rail),
        supply::envelope_ms(loud_state, hz, idle_load, loud_rail, idle_rail),
    );
    sag.validate()?;
    Ok(sag)
}

/// Primary-referred gain at 1 kHz on the regulated 8 ohm bench.
fn bench_gain(
    c: &PpPentodeCircuit,
    rail: f64,
    bias: f64,
    rate: f64,
    dc: &Dk,
    mut dev: Devices,
    beta: f64,
) -> Result<f64, String> {
    let h = rate.recip();
    let primary_ref_v =
        SECONDARY_REF_V * (c.transformer.primary_ohm / c.transformer.nominal_ohm).sqrt();
    let load = LoadFit::resistor(c.transformer.primary_ohm);
    let mut state = load.state();
    let mut solver = Solver::new(c, load, h, beta > 0.0)?;
    solver.dk.copy_state_from(dc);
    dev.set_feedback(beta);
    let mut u = [rail, 0.0, bias, 0.0];
    let mut out = [0.0];
    let n = (0.03 * rate).round() as usize;
    let omega = TAU * 1000.0 * h;
    let input_filter = InputFilter::new(h);
    let mut filter = InputState::default();
    let mut iq = [0.0; 2];
    for i in 0..2 * n {
        let (sin, cos) = (omega * i as f64).sin_cos();
        u[INPUT] = primary_ref_v * input_filter.step(&mut filter, 1e-4 * sin)
            / if beta > 0.0 { beta } else { 1.0 };
        if !solver.step(&mut u, &mut dev, &mut state, &mut out, ITER).1 {
            return Err("PP pentode calibration did not converge".into());
        }
        if i >= n {
            iq[0] += out[0] * sin;
            iq[1] += out[0] * cos;
        }
    }
    let gain = 2.0 * iq[0].hypot(iq[1]) / n as f64 / (1e-4 * primary_ref_v);
    if !gain.is_finite() || gain <= 0.0 {
        return Err("PP pentode calibration passes no signal".into());
    }
    Ok(gain)
}

#[derive(Clone, Debug)]
pub struct Snapshot {
    dk: DkState,
    dev: Devices,
    supply: Supply,
    last_supply_draw: f64,
    load: LoadState,
    input: InputState,
    v_prev: f64,
    y: f64,
}

#[derive(Clone, Debug)]
pub struct Amp {
    full: Solver,
    subs: [Solver; 2],
    supers: [Solver; MAX_LAG - 1],
    dev: Devices,
    supply: Supply,
    idle_supply_draw: f64,
    silent_supply_draw: f64,
    last_supply_draw: f64,
    load: LoadState,
    work_load: LoadState,
    filters: [InputFilter; MAX_LAG],
    input: InputState,
    sources: Sources,
    screen_feed_g: f64,
    in_scale: f64,
    primary_ref_v: f64,
    v_prev: f64,
    pub y: f64,
    pub stats: Stats,
}

impl Amp {
    #[cfg(feature = "offline-coupled-load")]
    pub(super) fn coupled_trial(
        &mut self,
        prev: &Self,
        input_v: f64,
        j: f64,
        shared: bool,
    ) -> Option<f64> {
        self.copy_signal_state(prev);
        let n = self.primary_ref_v / SECONDARY_REF_V;
        self.full.load.external_j = Some(j / n);
        let rail = shared.then(|| self.supply_voltage());
        let (y, _) = self.tick_with_rail(input_v / self.jack_calibration().0, 1, 64, 64, rail);
        // A substep would require a different external load discretization.
        if self.stats.full != prev.stats.full + 1 {
            return None;
        }
        y.map(|v| v * SECONDARY_REF_V)
    }

    #[cfg(feature = "offline-coupled-load")]
    pub(super) fn coupled_g(&self) -> f64 {
        let n = self.primary_ref_v / SECONDARY_REF_V;
        n * n * self.full.load.g0
    }

    pub(in crate::harmonics::circuit) fn require_full_residual(&mut self, required: bool) {
        self.full.dk.require_full_residual(required);
    }

    /// Native full-scale input and terminal voltage references.
    pub(super) fn jack_calibration(&self) -> (f64, f64) {
        (self.in_scale / INPUT_STAGE_GAIN, SECONDARY_REF_V)
    }

    pub fn new(c: &PpPentodeCircuit, load: &Load, rate: f64) -> Result<Self, String> {
        Self::new_for_chassis(c, load, rate, 1)
    }

    pub(crate) fn new_for_chassis(
        c: &PpPentodeCircuit,
        load: &Load,
        rate: f64,
        chassis_channels: usize,
    ) -> Result<Self, String> {
        Self::new_for_chassis_cancellable(c, load, rate, chassis_channels, &AtomicBool::new(false))
    }

    pub(super) fn new_for_chassis_cancellable(
        c: &PpPentodeCircuit,
        load: &Load,
        rate: f64,
        chassis_channels: usize,
        cancel: &AtomicBool,
    ) -> Result<Self, String> {
        c.validate()?;
        if !rate.is_finite() || rate <= 2000.0 {
            return Err("PP pentode needs a finite circuit rate above 2 kHz".into());
        }
        if MAXK < PORT_COUNT || MAXOFF < OFF_COUNT {
            return Err(format!(
                "PP pentode needs {PORT_COUNT} DK ports and {OFF_COUNT} off-diagonal derivatives (solver supports {MAXK} and {MAXOFF})"
            ));
        }
        let h = rate.recip();
        let t = c.transformer;
        let turns_squared = t.primary_ohm / t.nominal_ohm;
        let primary_ref_v = SECONDARY_REF_V * turns_squared.sqrt();
        let fit = LoadFit::new(load, turns_squared, h)?;
        let (supply, rail, idle_supply_draw) =
            idle_supply(c.supply, c.screen_feed_ohm, t, chassis_channels);
        let plate_dcr = 0.5 * (t.left_winding_ohm + t.right_winding_ohm);
        let (bias, _) = devices::idle(rail, c.screen_feed_ohm, plate_dcr);
        // At DC the secondary is shorted by the primary. Its zero voltage
        // makes the operating point independent of the selected load.
        let (dc, mut dev) = settle(c, rail, bias, t.primary_ohm.recip())?;
        let open = bench_gain(c, rail, bias, rate, &dc, dev, 0.0)?;
        let beta = (10.0f64.powf(14.0 / 20.0) - 1.0) / open;
        let closed = bench_gain(c, rail, bias, rate, &dc, dev, beta)?;
        let in_scale = primary_ref_v / (beta * closed);
        if !in_scale.is_finite() || in_scale <= 0.0 {
            return Err("PP pentode calibration needs a finite positive input scale".into());
        }
        dev.set_feedback(beta);
        let solver = |step| Solver::new(c, fit.at_step(step)?, step, true);
        let mut full = solver(h)?;
        full.dk.copy_state_from(&dc);
        let mut amp = Self {
            full,
            subs: [solver(h / 2.0)?, solver(h / 4.0)?],
            supers: [solver(2.0 * h)?, solver(3.0 * h)?, solver(4.0 * h)?],
            dev,
            supply,
            idle_supply_draw,
            silent_supply_draw: idle_supply_draw * chassis_channels.saturating_sub(1) as f64,
            last_supply_draw: idle_supply_draw,
            load: fit.state(),
            work_load: fit.state(),
            filters: std::array::from_fn(|i| InputFilter::new((i + 1) as f64 * h)),
            input: InputState::default(),
            sources: [rail, 0.0, bias, 0.0],
            screen_feed_g: c.screen_feed_ohm.recip(),
            in_scale,
            primary_ref_v,
            v_prev: 0.0,
            y: 0.0,
            stats: Stats::default(),
        };
        if c.supply.mains_hz.is_some() {
            // Settle the screen feed and audio path to their periodic
            // idle orbit before the playback path measures the resting hum.
            for i in 0..(0.6 * rate) as usize {
                if i.is_multiple_of(256) && cancel.load(Ordering::Relaxed) {
                    return Err("Render cancelled.".into());
                }
                if amp.tick(0.0, 1, ITER, 3 * ITER).0.is_none() {
                    return Err("PP pentode failed to settle with mains power".into());
                }
            }
            amp.stats = Stats::default();
        }
        Ok(amp)
    }

    pub(super) fn mains_hz(&self) -> Option<f64> {
        self.supply.mains_hz()
    }

    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            dk: self.full.dk.state(),
            dev: self.dev,
            supply: self.supply,
            last_supply_draw: self.last_supply_draw,
            load: self.load.clone(),
            input: self.input,
            v_prev: self.v_prev,
            y: self.y,
        }
    }

    /// Restore in place. The snapshot and amp share the same load fit.
    pub fn restore(&mut self, s: &Snapshot) {
        self.restore_state(s, false);
    }

    pub(in crate::harmonics::circuit) fn recover_signal(&mut self, s: &Snapshot) {
        self.restore_state(s, true);
    }

    fn restore_state(&mut self, s: &Snapshot, keep_supply: bool) {
        self.full.dk.set_state(&s.dk);
        self.dev = s.dev;
        if !keep_supply {
            self.supply = s.supply;
        }
        self.last_supply_draw = s.last_supply_draw;
        self.load.clone_from(&s.load);
        self.input = s.input;
        self.v_prev = s.v_prev;
        self.y = s.y;
    }

    /// Every substep must converge before the core, coupling, and load
    /// histories are committed. The reservoir sees one update per sample.
    fn retry(
        &mut self,
        j: usize,
        m: usize,
        v: f64,
        cap: usize,
        limit: usize,
        out: &mut [f64; 1],
    ) -> (usize, bool) {
        let sub = &mut self.subs[j];
        sub.dk.copy_state_from(&self.full.dk);
        self.work_load.clone_from(&self.load);
        let mut dev = self.dev;
        let mut used = 0;
        for i in 1..=m {
            let left = limit - used;
            if left == 0 {
                return (used, false);
            }
            self.sources[INPUT] = self.v_prev + (i as f64 / m as f64) * (v - self.v_prev);
            let (iters, ok) = sub.step(
                &mut self.sources,
                &mut dev,
                &mut self.work_load,
                out,
                cap.min(left),
            );
            used += iters;
            if !ok {
                return (used, false);
            }
        }
        self.full.dk.copy_state_from(&sub.dk);
        std::mem::swap(&mut self.load, &mut self.work_load);
        self.dev = dev;
        (used, true)
    }

    #[inline]
    fn step(
        &mut self,
        lag: usize,
        v: f64,
        cap: usize,
        limit: usize,
        out: &mut [f64; 1],
    ) -> (usize, bool) {
        let full_cap = cap.min(limit);
        if full_cap == 0 {
            return (0, false);
        }
        self.sources[INPUT] = v;
        if lag > 1 {
            let sup = &mut self.supers[lag - 2];
            sup.dk.copy_state_from(&self.full.dk);
            let (used, ok) = sup.step(
                &mut self.sources,
                &mut self.dev,
                &mut self.load,
                out,
                full_cap,
            );
            if ok {
                self.full.dk.copy_state_from(&sup.dk);
                self.stats.supers += 1;
            }
            return (used, ok);
        }
        let (used, ok) = self.full.step(
            &mut self.sources,
            &mut self.dev,
            &mut self.load,
            out,
            full_cap,
        );
        if ok {
            self.stats.full += 1;
            return (used, true);
        }
        let (used, divisions) =
            newton::retry_dk(limit, used, MIN_SUB_ITER, |level, m, remaining| {
                self.retry(level, m, v, cap, remaining, out)
            });
        if let Some(m) = divisions {
            self.stats.record_substeps(m);
        }
        (used, divisions.is_some())
    }

    pub(crate) fn supply_voltage(&self) -> f64 {
        self.supply.rail()
    }

    pub(crate) fn idle_supply_draw(&self) -> f64 {
        self.idle_supply_draw
    }

    pub(crate) fn last_supply_draw(&self) -> f64 {
        self.last_supply_draw
    }

    pub(super) fn chassis_supply(&self) -> (Supply, f64) {
        (self.supply, self.full.dk.ctx.h)
    }

    pub(super) fn set_chassis_supply(&mut self, supply: &Supply) {
        self.supply = *supply;
    }

    /// Hand a lane between threads without allocating. Retry solvers and
    /// work_load take their initial state from the full solve on each attempt.
    pub(super) fn copy_signal_state(&mut self, other: &Self) {
        self.full.dk.inherit_lane(&other.full.dk);
        self.dev = other.dev;
        self.supply = other.supply;
        self.last_supply_draw = other.last_supply_draw;
        self.load.clone_from(&other.load);
        self.input = other.input;
        self.v_prev = other.v_prev;
        self.y = other.y;
        self.stats = other.stats;
    }

    /// Advance once after all channels have used the same B+ voltage.
    pub(crate) fn advance_shared_supply(&mut self, total_draw: f64) {
        let h = self.full.dk.ctx.h;
        self.supply.advance(total_draw, h, h);
    }

    /// The channel supplies the source limit, budget, output clamp, and
    /// reset after persistent holds. `None` holds the last accepted output.
    #[inline]
    pub(in crate::harmonics::circuit) fn skipped(&mut self) {
        self.advance_shared_supply(self.last_supply_draw + self.silent_supply_draw);
    }

    pub fn tick(&mut self, x: f64, lag: usize, cap: usize, limit: usize) -> (Option<f64>, usize) {
        self.tick_with_rail(x, lag, cap, limit, None)
    }

    #[inline]
    pub(crate) fn tick_with_rail(
        &mut self,
        x: f64,
        lag: usize,
        cap: usize,
        limit: usize,
        external_rail: Option<f64>,
    ) -> (Option<f64>, usize) {
        let h = self.full.dk.ctx.h;
        let elapsed = h * lag as f64;
        let lag = lag.clamp(1, MAX_LAG);
        let mut input = self.input;
        let x = if x.is_finite() { x } else { 0.0 };
        let v = self.in_scale * self.filters[lag - 1].step(&mut input, x);
        let mut out = [0.0];
        let rail = external_rail.unwrap_or_else(|| self.supply_voltage());
        self.sources[RAIL] = rail;
        let prev_rail = self.dev.rail;
        self.dev.rail = rail;
        let (used, ok) = self.step(lag, v, cap, limit, &mut out);
        self.stats.iters += used as u64;
        self.stats.max_iter = self.stats.max_iter.max(used);
        if ok {
            self.input = input;
            self.v_prev = v;
            let o = self.dev.observed;
            // The bypassed screen bus loads B+ only through the feed.
            let screen_feed = (rail - o.screen_bus_v) * self.screen_feed_g;
            self.last_supply_draw = o.plate_a[0] + o.plate_a[1] + screen_feed + FRONT_CURRENT;
        } else {
            self.dev.rail = prev_rail;
        }
        if external_rail.is_none() {
            self.supply.advance(
                self.last_supply_draw + self.silent_supply_draw,
                h * lag as f64,
                elapsed,
            );
        }
        let y = out[0] / self.primary_ref_v;
        if ok && y.is_finite() {
            self.y = y;
            return (Some(y), used);
        }
        self.stats.held += 1;
        (None, used)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harmonics::circuit::devices::Nonlinear;
    use crate::harmonics::circuit::solver::dk::solve_k;

    #[test]
    fn both_supplies_settle_and_give_distinct_fitted_sag() {
        use audivane_protocol::circuit::{PP_SILICON_SUPPLY, PP_TUBE_SUPPLY};

        let fit = [PP_SILICON_SUPPLY, PP_TUBE_SUPPLY].map(|supply| {
            let circuit = PpPentodeCircuit {
                dual_mono: false,
                supply: PpSupply {
                    mains_hz: Some(60.0),
                    ..supply
                },
                transformer: PP_OUTPUT_TRANSFORMER,
                screen_feed_ohm: 2_200.0,
            };
            let amp = Amp::new(
                &circuit,
                &Load::from_ref(&audivane_protocol::LoadRef::Resistor { ohm: 8.0 }).unwrap(),
                48_000.0,
            )
            .unwrap();
            let rail = amp.supply.rail();
            let screen = amp.dev.observed.screen_bus_v;
            assert!((350.0..450.0).contains(&rail));
            assert!(screen < rail);
            assert!(amp.dev.observed.plate_a.iter().all(|&a| a * rail < 30.0));
            let sag = fitted_sag(supply, 16.0, 8.0, 1).unwrap();
            assert!(sag.depth_db > 0.0);
            let (input, _) = amp.jack_calibration();
            eprintln!(
                "{:?}: rail {rail:.1} V, screens {screen:.1} V, jack {input:.2} V, sag {sag:?}",
                supply.rectifier
            );
            sag
        });
        assert!(fit[1].depth_db > fit[0].depth_db);
        let revised = PpSupply {
            filter_uf: 220.0,
            ..PP_TUBE_SUPPLY
        };
        let revised_sag = fitted_sag(revised, 16.0, 8.0, 1).unwrap();
        assert!(revised_sag.attack_ms > fit[1].attack_ms);
    }

    #[test]
    fn eliminating_the_grids_keeps_the_dense_newton_step() {
        let c = PpPentodeCircuit {
            dual_mono: false,
            supply: audivane_protocol::circuit::PP_SILICON_SUPPLY,
            transformer: PP_OUTPUT_TRANSFORMER,
            screen_feed_ohm: 2_200.0,
        };
        let dev = Devices::new(
            390.0,
            c.transformer.saturation_vs,
            c.transformer.primary_h,
            HALF_ARM_FACTOR * c.transformer.primary_h,
        );
        let h: f64 = 192_000.0;
        let h = h.recip();
        for closed in [false, true] {
            let net = netlist(&c, c.transformer.primary_ohm.recip(), closed);
            for factor in [0.25, 0.5, 1.0, 2.0, 3.0, 4.0] {
                let dk = Dk::new(&net, h * factor, Integrator::Trapezoidal).unwrap();
                let km = dk.port_map();
                assert!(devices::has_isolated_grids(km));
                for v in [
                    [380.0, 330.0, 390.0, 340.0, 10.0, 0.01, -38.0, -42.0],
                    [-10.0, 220.0, 700.0, 260.0, -250.0, 0.1, 8.0, -82.0],
                    [680.0, 240.0, 12.0, 220.0, 240.0, -0.2, -85.0, 4.0],
                ] {
                    let mut jd = [0.0; MAXK];
                    let mut jo = [0.0; MAXOFF];
                    dev.eval(dk.ctx, &v, &mut [0.0; PORT_COUNT], &mut jd, &mut jo);
                    let mut jac = std::array::from_fn(|r| {
                        std::array::from_fn(|c| km[r][c] * jd[c] - f64::from(r == c))
                    });
                    for (&(t, c), &x) in dev.offdiag().iter().zip(&jo) {
                        for (r, row) in jac.iter_mut().enumerate() {
                            row[c] += km[r][t] * x;
                        }
                    }
                    let mut dense = [12.0, 3.0, -11.0, -2.0, 7.0, -0.015, -5.0, 6.0];
                    let mut reduced = dense;
                    assert!(solve_k(&mut jac, &mut dense));
                    assert!(devices::newton_step(km, &jd, &jo, &mut reduced));
                    for (a, b) in reduced.into_iter().zip(dense) {
                        assert!((a - b).abs() < 1e-10 * (1.0 + b.abs()), "{a} vs {b}");
                    }
                }
            }
        }
    }
}
