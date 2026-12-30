//! Offline mono and stereo circuits with nonlinear speaker loads.
//! The circuit stamps g V + J. The external load owns all load dynamics.
//! Trial solves vary J at the same time instant until the currents agree.

use super::{load::LoadFit, pp_pentode, se_triode, ss_feedback};
use crate::harmonics::output_stage::Load;
use audivane_protocol::{CircuitModel, LoadRef};
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone)]
enum Lane {
    Set(Box<se_triode::Amp>),
    Pp(Box<pp_pentode::Amp>),
    Ss(ss_feedback::FeedbackAmp),
}

impl Lane {
    fn trial(&mut self, prev: &mut Self, input_v: f64, j: f64, shared: bool) -> Option<f64> {
        match (self, prev) {
            (Self::Set(a), Self::Set(b)) => a.coupled_trial(b, input_v, j, shared),
            (Self::Pp(a), Self::Pp(b)) => a.coupled_trial(b, input_v, j, shared),
            (Self::Ss(a), Self::Ss(b)) => {
                a.copy_signal_state(b);
                *a.supply_mut().0 = *b.supply_mut().0;
                a.coupled_trial(input_v, j, shared)
            }
            _ => unreachable!("both lanes have the same circuit"),
        }
    }

    // Both trials used the previous sample's rail. Sum the signed device
    // draws (one per reservoir in the split supply), advance the left
    // scratch copy once, then distribute its complete filter and phase state.
    fn advance_pair(&mut self, right: &mut Self) {
        match (self, right) {
            (Self::Set(a), Self::Set(b)) => {
                a.advance_shared_supply(a.last_supply_draw() + b.last_supply_draw());
                b.set_chassis_rail(&a.chassis_rail().expect("rectified SET"));
            }
            (Self::Pp(a), Self::Pp(b)) => {
                a.advance_shared_supply(a.last_supply_draw() + b.last_supply_draw());
                b.set_chassis_supply(&a.chassis_supply().0);
            }
            (Self::Ss(a), Self::Ss(b)) => {
                let (left, right) = (a.draw().0, b.draw().0);
                a.advance_supply(std::array::from_fn(|i| left[i] + right[i]));
                *b.supply_mut().0 = *a.supply_mut().0;
            }
            _ => unreachable!("both lanes have the same circuit"),
        }
    }
}

// At rest both lanes are identical. Settle the live circuit using twice
// the actual draw in place of the chassis initializer's silent companion.
// Require a full quiet window for DC, or allow ripple and run whole mains
// cycles for the same settling interval as the PP initializer.
fn settle(
    rate: f64,
    mains: Option<f64>,
    cancel: &AtomicBool,
    mut tick: impl FnMut() -> Option<f64>,
) -> Result<(), String> {
    if let Some(hz) = mains {
        let cycles = (0.6 * hz).ceil();
        for _ in 0..(cycles * rate / hz).round() as usize {
            if cancel.load(Ordering::Relaxed) {
                return Err("Render cancelled.".into());
            }
            tick().ok_or("idle full step failed")?;
        }
        return Ok(());
    }
    let quiet_steps = (0.05 * rate).ceil() as usize;
    let mut quiet = 0;
    for _ in 0..(4.0 * rate).ceil() as usize {
        if cancel.load(Ordering::Relaxed) {
            return Err("Render cancelled.".into());
        }
        let v = tick().ok_or("idle full step failed")?;
        quiet = if v.abs() <= 1e-8 { quiet + 1 } else { 0 };
        if quiet >= quiet_steps {
            return Ok(());
        }
    }
    Err("zero-input transient did not settle".into())
}

type Sample<T> = (f64, T, f64, usize);

/// One cold-start mono amp. Supply, core, and device state persist across
/// calls. The caller handles resampling, excitation and speaker state.
#[derive(Clone)]
pub struct Port {
    active: Lane,
    scratch: Lane,
    drive_peak_v: f64,
    idle: f64,
    g: f64,
    j: f64,
}

impl Port {
    /// `rate` is the actual electrical solver rate in Hz. `re` is the cold
    /// DC resistance in ohms. `drive_peak_v` is the input jack V per unit x.
    pub fn new(
        model: &CircuitModel,
        rate: f64,
        drive_peak_v: f64,
        re: f64,
    ) -> Result<Self, String> {
        Self::new_for_chassis(model, rate, drive_peak_v, re, 1, &AtomicBool::new(false))
    }

    fn new_for_chassis(
        model: &CircuitModel,
        rate: f64,
        drive_peak_v: f64,
        re: f64,
        channels: usize,
        cancel: &AtomicBool,
    ) -> Result<Self, String> {
        model.validate()?;
        if !(8_000.0..=6_144_000.0).contains(&rate)
            || !drive_peak_v.is_finite()
            || drive_peak_v <= 0.0
        {
            return Err("invalid circuit rate or input calibration".into());
        }
        let load = Load::from_ref(&LoadRef::Resistor { ohm: re })?;
        let (active, g, idle) = match model {
            CircuitModel::SeTriode(c) => {
                let mut amp =
                    se_triode::Amp::new_for_chassis_cancellable(c, &load, rate, channels, cancel)?;
                amp.require_full_residual(true);
                if channels == 2 {
                    let scale = amp.jack_calibration().1;
                    settle(rate, amp.mains_hz(rate), cancel, || {
                        let before = amp.stats.full;
                        let y = amp.tick_with_rail(0.0, 1, 64, 64, amp.supply_voltage()).0?;
                        amp.advance_shared_supply(2.0 * amp.last_supply_draw());
                        (amp.stats.full == before + 1).then_some(y * scale)
                    })?;
                }
                let g = amp.coupled_g();
                (Lane::Set(Box::new(amp)), g, 0.0)
            }
            CircuitModel::PpPentode(c) => {
                let mut amp =
                    pp_pentode::Amp::new_for_chassis_cancellable(c, &load, rate, channels, cancel)?;
                amp.require_full_residual(true);
                // PP starts from a separate backward Euler DC solution.
                // A mains-driven mono supply already settles in Amp::new.
                if channels == 2 || amp.mains_hz().is_none() {
                    let scale = amp.jack_calibration().1;
                    settle(rate, amp.mains_hz(), cancel, || {
                        let before = amp.stats.full;
                        let y = amp
                            .tick_with_rail(0.0, 1, 64, 64, Some(amp.supply_voltage()))
                            .0?;
                        amp.advance_shared_supply(amp.last_supply_draw() * channels as f64);
                        (amp.stats.full == before + 1).then_some(y * scale)
                    })?;
                }
                let g = amp.coupled_g();
                (Lane::Pp(Box::new(amp)), g, 0.0)
            }
            CircuitModel::SsFeedback(c) => {
                let amp = ss_feedback::FeedbackAmp::new(*c, LoadFit::resistor(re), rate, channels)?;
                let idle = amp.coupled_idle_v();
                (Lane::Ss(amp), re.recip(), idle)
            }
            _ => return Err("expected SET, PP pentode or feedback solid-state amplifier".into()),
        };
        Ok(Self {
            scratch: active.clone(),
            active,
            drive_peak_v,
            idle,
            g,
            j: 0.0,
        })
    }

    /// Raw terminal DC voltage used to initialize the external load.
    pub fn idle_v(&self) -> f64 {
        self.idle
    }

    /// One solver sample. The pure load function receives secondary volts
    /// and returns amperes drawn from the amp plus a proposed state. Install
    /// only the returned proposal. On error neither side has advanced.
    /// Returns volts, proposal, absolute current mismatch (A), and trial count.
    pub fn step<T>(
        &mut self,
        x: f64,
        load: impl Fn(f64) -> Result<(f64, T), String>,
    ) -> Result<(f64, T, f64, usize), String> {
        let (sample, j) = self.propose(x, load, false)?;
        self.commit(j);
        Ok(sample)
    }

    fn commit(&mut self, j: f64) {
        std::mem::swap(&mut self.active, &mut self.scratch);
        self.j = j;
    }

    fn propose<T>(
        &mut self,
        x: f64,
        load: impl Fn(f64) -> Result<(f64, T), String>,
        shared: bool,
    ) -> Result<(Sample<T>, f64), String> {
        let input_v = x * self.drive_peak_v;
        if !input_v.is_finite() {
            return Err("nonfinite circuit input".into());
        }
        let mut j = self.j;
        let mut prev: Option<(f64, f64)> = None;
        for iter in 1..=12 {
            let v = self
                .scratch
                .trial(&mut self.active, input_v, j, shared)
                .filter(|v| v.is_finite())
                .ok_or("coupled circuit full step failed")?;
            let (amps, payload) = load(v)?;
            let residual = self.g * v + j - amps;
            if !residual.is_finite() {
                return Err("nonfinite coupled load current".into());
            }
            if residual.abs() <= 1e-9 * (1.0 + amps.abs()) {
                return Ok(((v, payload, residual.abs(), iter), j));
            }
            // The initial unit slope is exact for a resistor equal to Re.
            // Reject extrapolation with a vanishing slope or unbounded jump.
            let change = match prev {
                Some((j0, r0)) if residual != r0 => {
                    let delta = residual * (j - j0) / (residual - r0);
                    if delta.is_finite() && delta.abs() <= 32.0 * residual.abs() {
                        delta
                    } else {
                        residual
                    }
                }
                _ => residual,
            };
            prev = Some((j, residual));
            j -= change;
            if !j.is_finite() {
                return Err("nonfinite coupled Norton source".into());
            }
        }
        Err("coupled speaker current did not converge".into())
    }
}

/// A stereo chassis with one physical supply. Regulated SET and explicit
/// dual-mono models retain independent signal and supply paths.
#[derive(Clone)]
pub struct StereoPort {
    lanes: [Port; 2],
    shared: bool,
}

impl StereoPort {
    /// Both lanes use the same solver rate, jack calibration and cold DC
    /// resistance as [`Port::new`]. Initialize the chassis under both idle loads.
    pub fn new(
        model: &CircuitModel,
        rate: f64,
        drive_peak_v: f64,
        re: f64,
    ) -> Result<Self, String> {
        Self::with_supply(model, rate, drive_peak_v, re, true, &AtomicBool::new(false))
    }

    /// Independent lanes use mono calibration and the same transactional trial
    /// rule as a shared chassis. Cancellation also interrupts supply settling.
    pub(crate) fn with_supply(
        model: &CircuitModel,
        rate: f64,
        drive_peak_v: f64,
        re: f64,
        share_supply: bool,
        cancel: &AtomicBool,
    ) -> Result<Self, String> {
        let shared = share_supply && super::policy::shares_supply(model, 2);
        let lane = Port::new_for_chassis(
            model,
            rate,
            drive_peak_v,
            re,
            if shared { 2 } else { 1 },
            cancel,
        )?;
        Ok(Self {
            lanes: [lane.clone(), lane],
            shared,
        })
    }

    /// Raw terminal DC voltage for initializing either external load.
    pub fn idle_v(&self) -> f64 {
        self.lanes[0].idle_v()
    }

    /// One simultaneous sample. The pure load function receives the channel
    /// index and terminal volts and returns amperes and a proposed state.
    /// Each result has the same fields as [`Port::step`]. Install both
    /// proposals together on success. Errors leave both circuits, Norton
    /// sources and the supply at the previous sample.
    pub fn step<T>(
        &mut self,
        input: [f64; 2],
        load: impl Fn(usize, f64) -> Result<(f64, T), String>,
    ) -> Result<[Sample<T>; 2], String> {
        let [left, right] = &mut self.lanes;
        let (l, jl) = left.propose(input[0], |v| load(0, v), self.shared)?;
        let (r, jr) = right.propose(input[1], |v| load(1, v), self.shared)?;
        if self.shared {
            left.scratch.advance_pair(&mut right.scratch);
        }
        left.commit(jl);
        right.commit(jr);
        Ok([l, r])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use audivane_protocol::circuit::{
        PP_OUTPUT_TRANSFORMER, PP_SILICON_SUPPLY, PpPentodeCircuit, SE_TRIODE_REFERENCE,
        SS_FEEDBACK_REFERENCE, SupplyKind,
    };
    use std::cell::Cell;

    const RATE: f64 = 192_000.0;

    fn models() -> [CircuitModel; 3] {
        [
            CircuitModel::SeTriode(SE_TRIODE_REFERENCE),
            CircuitModel::PpPentode(PpPentodeCircuit {
                dual_mono: false,
                supply: PP_SILICON_SUPPLY,
                transformer: PP_OUTPUT_TRANSFORMER,
                screen_feed_ohm: 2200.0,
            }),
            CircuitModel::SsFeedback(SS_FEEDBACK_REFERENCE),
        ]
    }

    #[test]
    fn cancellation_reaches_tube_startup_before_coupling() {
        let [set, mut pp, _] = models();
        if let CircuitModel::PpPentode(c) = &mut pp {
            c.supply.mains_hz = Some(50.0);
        }
        // Neither of these independent chassis runs settle() in this file.
        // Cancellation has to reach the amplifier's own initialization.
        for amp in [set, pp] {
            let result =
                StereoPort::with_supply(&amp, RATE, 1.5, 6.4, false, &AtomicBool::new(true));
            assert_eq!(result.err().as_deref(), Some("Render cancelled."));
        }
    }

    fn reference(lane: &mut Lane, input: f64, idle: f64) -> f64 {
        match lane {
            Lane::Set(a) => {
                let (vin, vout) = a.jack_calibration();
                a.tick(input / vin, 1, 64, 64).0.unwrap() * vout
            }
            Lane::Pp(a) => {
                let (vin, vout) = a.jack_calibration();
                a.tick(input / vin, 1, 64, 64).0.unwrap() * vout
            }
            Lane::Ss(a) => a.tick(input, None, 64).0.unwrap() + idle,
        }
    }

    #[test]
    fn resistor_matches_stock_terminal_scale_and_polarity() {
        for model in models() {
            let mut port = Port::new(&model, RATE, 1.5, 6.4).unwrap();
            let mut stock = port.active.clone();
            let mut peak = 0.0_f64;
            for k in 0..1024 {
                let x = 0.08 * (std::f64::consts::TAU * k as f64 / 192.0).sin();
                let want = reference(&mut stock, x * 1.5, port.idle_v());
                let (v, payload, err, n) = port.step(x, |v| Ok((v / 6.4, v))).unwrap();
                assert_eq!(n, 1);
                assert_eq!(v, payload);
                assert!(err < 1e-10);
                assert!(
                    (v - want).abs() < 1e-8,
                    "{} {k}: {v} vs {want}",
                    model.label()
                );
                peak = peak.max(v.abs());
            }
            assert!(peak > 0.1);
        }
    }

    #[test]
    fn referred_current_matches_different_fixed_resistor() {
        // A different Norton reference forces a nonzero current source.
        // Transformer DC isolation gives the same initial operating point.
        for model in &models()[..2] {
            let mut port = Port::new(model, RATE, 1.0, 8.0).unwrap();
            let mut direct = Port::new(model, RATE, 1.0, 4.0).unwrap().active;
            let mut worst = 0_f64;
            for k in 0..1920 {
                let x = 0.1 * (std::f64::consts::TAU * k as f64 / 192.0).sin();
                let (v, (), err, _) = port.step(x, |v| Ok((v / 4.0, ()))).unwrap();
                let want = reference(&mut direct, x, 0.0);
                worst = worst.max((v - want).abs());
                assert!(err < 2e-9);
            }
            assert!(worst < 1e-5, "{} worst V error {worst}", model.label());
        }
    }

    #[test]
    fn nonlinear_trial_rollback_and_active_load_polarity() {
        for model in models() {
            let mut port = Port::new(&model, RATE, 1.0, 6.4).unwrap();
            let mut control = Port::new(&model, RATE, 1.0, 6.4).unwrap();
            let law = |v: f64| Ok((v / 7.0 + 0.02 * v.tanh(), v));
            let mut multiple = false;
            for k in 0..512 {
                let x = 0.03 * (k as f64 * 0.01).sin();
                if k == 150 {
                    let calls = Cell::new(0);
                    let failure = port.step(0.01, |v| {
                        calls.set(calls.get() + 1);
                        if calls.get() == 2 {
                            Err("rejected trial".into())
                        } else {
                            Ok((v / 4.0 + 0.01, ()))
                        }
                    });
                    assert_eq!(failure.unwrap_err(), "rejected trial");
                    assert!(port.step(x, |_| Ok((f64::NAN, ()))).is_err());
                    assert!(port.step(f64::INFINITY, law).is_err());
                }
                let expected = control.step(x, law).unwrap();
                let actual = port.step(x, law).unwrap();
                assert_eq!(actual, expected);
                assert_eq!(actual.0, actual.1);
                assert!(actual.2 < 2e-9);
                multiple |= actual.3 > 1;
            }
            assert!(multiple);
            let (unloaded, ..) = control.step(0.0, law).unwrap();
            let (loaded, ..) = port.step(0.0, |v| Ok((law(v)?.0 + 0.01, ()))).unwrap();
            assert!(loaded < unloaded, "{} load sign", model.label());
        }
    }

    #[test]
    fn pp_closed_loop_starts_at_rest() {
        for rate in [192_000.0, 384_000.0] {
            let mut port = Port::new(&models()[1], rate, 1.0, 6.4).unwrap();
            let mut peak = 0_f64;
            for _ in 0..8192 {
                let (v, ..) = port.step(0.0, |v| Ok((v / 6.4, ()))).unwrap();
                peak = peak.max(v.abs());
            }
            eprintln!("{rate} Hz PP quiescent peak {peak} V");
            assert!(peak < 1e-7);
        }
    }

    fn shared_models() -> [CircuitModel; 3] {
        let mut models = models();
        let CircuitModel::SeTriode(set) = &mut models[0] else {
            unreachable!()
        };
        set.supply.kind = SupplyKind::TubeRectifier;
        models
    }

    // The previous accepted state is now in scratch. Independently advance
    // its reservoir(s) by exactly one step with the two final signed draws.
    fn check_supply([left, right]: &mut [Port; 2]) {
        match (&mut left.scratch, &left.active, &right.active) {
            (Lane::Set(prev), Lane::Set(l), Lane::Set(r)) => {
                let mut rail = prev.chassis_rail().unwrap();
                rail.advance(l.last_supply_draw() + r.last_supply_draw());
                assert_eq!(l.supply_voltage(), Some(rail.rail()));
                assert_eq!(l.supply_voltage(), r.supply_voltage());
            }
            (Lane::Pp(prev), Lane::Pp(l), Lane::Pp(r)) => {
                let (mut rail, h) = prev.chassis_supply();
                rail.advance(l.last_supply_draw() + r.last_supply_draw(), h, h);
                for lane in [l, r] {
                    assert_eq!(lane.chassis_supply().0.history_bits(), rail.history_bits());
                }
            }
            (Lane::Ss(prev), Lane::Ss(l), Lane::Ss(r)) => {
                let (rail, h) = prev.supply_mut();
                let mut expected = *rail;
                expected.advance(std::array::from_fn(|i| l.draw().0[i] + r.draw().0[i]), h);
                for lane in [l, r] {
                    assert_eq!(lane.rail(), expected.rail());
                }
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn stereo_retries_and_failures_leave_one_shared_rail_step() {
        for mut model in shared_models() {
            match &mut model {
                CircuitModel::SeTriode(set) => set.supply.mains_hz = Some(50.0),
                CircuitModel::PpPentode(pp) => pp.supply.mains_hz = Some(50.0),
                _ => {}
            }
            let mut pair = StereoPort::new(&model, RATE, 1.0, 6.4).unwrap();
            let mut swapped = pair.clone();
            let load = |ch: usize, v: f64| {
                let amps = v / [7.0, 5.0][ch] + 0.02 * v.tanh();
                Ok((amps, (ch, v)))
            };
            for k in 0..512 {
                let phase = k as f64 * 0.03;
                let [a, b] = [0.15 * phase.sin(), -0.08 * (phase * 1.5).sin()];
                if k == 200 {
                    let calls = Cell::new(0);
                    let failure = pair.step([b, a], |ch, v| {
                        if ch == 1 {
                            calls.set(calls.get() + 1);
                            if calls.get() == 2 {
                                return Err("right rejected".into());
                            }
                        }
                        load(ch, v)
                    });
                    assert_eq!(failure.unwrap_err(), "right rejected");
                    assert!(pair.step([b, f64::NAN], load).is_err());
                }
                let actual = pair.step([a, b], load).unwrap();
                let [r, l] = swapped.step([b, a], |ch, v| load(1 - ch, v)).unwrap();
                assert_eq!(actual, [l, r]);
                for (ch, (v, proposal, err, _)) in actual.into_iter().enumerate() {
                    assert_eq!(proposal, (ch, v));
                    assert!(err < 2e-9);
                }
                check_supply(&mut pair.lanes);
            }
        }
    }

    #[test]
    fn stereo_crosstalk_requires_a_shared_physical_supply() {
        let [regulated, mut dual, _] = models();
        let CircuitModel::PpPentode(pp) = &mut dual else {
            unreachable!()
        };
        pp.dual_mono = true;
        for (model, shared) in shared_models()
            .map(|model| (model, true))
            .into_iter()
            .chain([(regulated, false), (dual, false)])
        {
            let mut driven = StereoPort::new(&model, RATE, 1.0, 6.4).unwrap();
            let mut quiet = driven.clone();
            let resistor = |_, v| Ok((v / 6.4, ()));
            let mut difference = 0_f64;
            for k in 0..4096 {
                let phase = std::f64::consts::TAU * k as f64 / 192.0;
                let pilot = 0.08 * phase.sin();
                let a = driven
                    .step([pilot, 0.5 * (phase * 0.25).sin()], resistor)
                    .unwrap();
                let b = quiet.step([pilot, 0.0], resistor).unwrap();
                difference = difference.max((a[0].0 - b[0].0).abs());
            }
            eprintln!(
                "{} shared={shared} peak coupling {difference} V",
                model.label()
            );
            if shared {
                assert!(difference > 1e-5);
            } else {
                assert_eq!(difference, 0.0);
            }
        }
    }

    #[test]
    fn stereo_rest_starts_at_terminal_dc() {
        for rate in [RATE, 2.0 * RATE] {
            for model in shared_models() {
                let mut pair = StereoPort::new(&model, rate, 1.0, 6.4).unwrap();
                let mut peak = 0_f64;
                for _ in 0..4096 {
                    let [l, r] = pair.step([0.0; 2], |_, v| Ok((v / 6.4, ()))).unwrap();
                    assert_eq!(l, r);
                    peak = peak.max((l.0 - pair.idle_v()).abs());
                }
                eprintln!("{} quiescent variation {peak} V", model.label());
                let tolerance = if matches!(model, CircuitModel::SsFeedback(_)) {
                    1e-3
                } else {
                    1e-7
                };
                assert!(
                    peak < tolerance,
                    "{} at rest {peak} at {rate} Hz",
                    model.label()
                );
            }
        }
    }

    #[test]
    fn rejects_invalid_port() {
        let c = &models()[0];
        assert!(Port::new(c, 0.0, 1.0, 8.0).is_err());
        assert!(Port::new(c, RATE, f64::NAN, 8.0).is_err());
        assert!(Port::new(c, RATE, 1.0, -1.0).is_err());
    }
}
