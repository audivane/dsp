//! The sag/bias core: its state, envelopes, construction and readouts.

use super::certify::{CertTerm, Rail, certify};
use super::process::{PAST_EDGE_DB, Swing};
use super::spec::{TubeDynamicsConfig, TubeDynamicsError};
use crate::harmonics::layer::tilt::{TiltFilter, TiltState};
use crate::harmonics::{DC_BLOCK_HZ, LEN, Poly, T_SLOPE_0};
use crate::math::db::db_to_lin;
use audivane_protocol::HARMONICS_ORDERS;
use std::f64::consts::PI;

/// Most Newton steps when presettling an envelope (it converges in a few:
/// the loop's map is piecewise linear).
const PRESETTLE_STEPS: usize = 60;

/// Top of the audio band, for the order cap (as in [`crate::harmonics`]).
const AUDIO_BAND_HZ: f64 = 20_000.0;

/// State below this (`2^-100`, as in `dc_block`) is snapped to exact zero,
/// so silence never leaves subnormal state.
pub(super) const FLUSH_BELOW: f64 = 7.888_609_052_210_118e-31;

/// One-pole coefficient `1 − exp(−1/(τ f_s))` for a time constant in ms.
fn one_pole(ms: f64, rate: f64) -> f64 {
    -(-1.0 / (ms * 1e-3 * rate)).exp_m1()
}

/// Per-channel state of a [`DynamicsCore`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct DynamicsState {
    /// Sag envelope `e_s` in `[0, 1]`.
    pub(super) sag: f64,
    /// The linked RC's plate drop, supplied at the start of a frame.
    pub(crate) shared_drop: f64,
    chassis: Option<ChassisSample>,
    /// Screen envelope in `[0, 1]`.
    screen: f64,
    /// Bias envelope `e_b` in `[0, 1]`.
    pub(super) bias: f64,
    /// DC blocker state.
    pub(super) dc_z1: f64,
    /// Filtered orders (index `k − 2`): each one's DC blocker on its even
    /// part and its tilt filter.
    pub(super) tilt_dc: [f64; HARMONICS_ORDERS],
    pub(super) tilt: [TiltState; HARMONICS_ORDERS],
    /// With the drive following the volume: the filtered orders (bit
    /// `k − 2`) whose blocker and filter were at rest at the last block's
    /// end and have not run since (a zero-weight one is skipped).
    pub(super) idle: u8,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct ChassisSample {
    envelope: f64,
    draw_sum: f64,
    frames: usize,
}

impl DynamicsState {
    pub(crate) fn start_chassis_sample(&mut self, envelope: f64) {
        self.chassis = Some(ChassisSample {
            envelope,
            draw_sum: 0.0,
            frames: 0,
        });
    }

    pub(crate) fn chassis_demand(&self) -> f64 {
        self.chassis
            .filter(|state| state.frames > 0)
            .map_or(0.0, |state| state.draw_sum / state.frames as f64)
    }

    /// The plate reservoir is independent of the curve, screen and bias.
    pub(crate) fn inherit_plate_envelope(&mut self, from: &Self) {
        self.sag = from.sag;
    }

    /// Flush the filtered orders' decaying tails to zero (once per block,
    /// as [`TiltState::flush`]).
    #[inline]
    pub(super) fn flush_tilt(&mut self) {
        for z in &mut self.tilt_dc {
            if z.abs() < FLUSH_BELOW {
                *z = 0.0;
            }
        }
        for st in &mut self.tilt {
            st.flush();
        }
    }
}

/// A bias shift's source and reach ([`DynamicsCore`]; reusable for any
/// slow operating-point shift, such as a coupling capacitor charged by
/// grid current): `b = depth × e` clamped to the certified reach
/// `[lo, hi]`, `e` in `[0, 1]` an envelope of the grid swing (cathode
/// bias) or the rail's relative drop (fixed bias).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct BiasShift {
    pub(crate) on: bool,
    /// Fixed bias: `e = (1/s − 1)/(Z − 1)` times `s` (module docs).
    pub(crate) fixed: bool,
    pub(crate) depth: f64,
    pub(crate) lo: f64,
    pub(crate) hi: f64,
    pub(crate) att: f64,
    pub(crate) rel: f64,
    /// `1 / (Z − 1)` (fixed bias; 0 without sag).
    fixed_norm: f64,
    /// A balanced push-pull pair (module docs, "Push-pull").
    pub(crate) pair: bool,
}

impl BiasShift {
    /// The operating point (nominal units) at rail `s` after the envelope
    /// `e` steps on the grid swing `r`, with `(depth, lo, hi)` (the follow's
    /// or its own); `None` when off.
    #[inline(always)]
    pub(crate) fn step(
        &self,
        e: &mut f64,
        r: f64,
        s: f64,
        (depth, lo, hi): (f64, f64, f64),
    ) -> Option<f64> {
        if !self.on {
            return None;
        }
        Some((depth * self.source(e, r, s, true)).clamp(lo, hi))
    }

    /// The point now without stepping.
    #[inline]
    pub(crate) fn read(&self, e: f64, s: f64, (depth, lo, hi): (f64, f64, f64)) -> f64 {
        if !self.on {
            return 0.0;
        }
        let mut e = e;
        (depth * self.source(&mut e, 0.0, s, false)).clamp(lo, hi)
    }

    #[inline(always)]
    fn source(&self, e: &mut f64, r: f64, s: f64, step: bool) -> f64 {
        if self.fixed {
            // Relative to the compressed curve the fixed grid voltage sits
            // `(1/s − 1)` of its bias further out: `b/s` reaches the depth
            // at the full sag.
            ((1.0 / s - 1.0) * self.fixed_norm).clamp(0.0, 1.0) * s
        } else {
            if step {
                *e = follow(*e, r, self.att, self.rel);
            }
            *e
        }
    }

    /// `(depth, lo, hi)`.
    pub(crate) fn parts(&self) -> (f64, f64, f64) {
        (self.depth, self.lo, self.hi)
    }
}

/// One Chebyshev curve with sag and bias shift, without the output scale or
/// overs: what a harmonics stage would sum per layer.
#[derive(Clone, Copy, Debug)]
pub(crate) struct DynamicsCore {
    /// Direct-path gain `s·L` (every order's slope, filtered or not).
    pub(super) linear: f64,
    /// `s·a_k` by order `k` on the unfiltered path (0 below 2, for absent
    /// terms and for filtered orders).
    pub(super) coef: [f64; LEN],
    /// `s·(k+1)·a_{k+1}` by `k`: the weights of `U_k(b)` in `s·S'(b)` (the
    /// unfiltered orders').
    pub(super) dcoef: [f64; LEN],
    /// Highest order with an unfiltered term (1: none).
    pub(super) top: usize,
    /// The filtered orders' tilt filters by order `k`, weighted by `s·a_k`
    /// (module docs, "Tilt").
    pub(super) tilt: [Option<TiltFilter>; LEN],
    /// Whether an order is filtered (the tilted evaluation runs).
    pub(super) tilted: bool,
    /// Highest order with a term, filtered or not (1: none).
    pub(super) top_all: usize,
    pub(super) dc_block: bool,
    pub(super) hpf_b0: f64,
    pub(super) hpf_a1: f64,
    sag_on: bool,
    shared_plate: bool,
    /// `1 − 10^(−D/20)`: the rail is `1 − sag_k · e_s`.
    sag_k: f64,
    sag_att: f64,
    sag_rel: f64,
    screen_on: bool,
    /// The screen's factor is `1 − screen_k · e_g2`.
    screen_k: f64,
    screen_att: f64,
    screen_rel: f64,
    /// Lowest certified plate rail, `1 − sag_k`.
    plate_floor: f64,
    /// The grid swing per unit input (the envelopes see `env |x|`).
    env: f64,
    /// Where the curve ends, input units.
    pub(super) edge: f64,
    pub(super) bias: BiasShift,
    /// Unscaled `L`.
    pub(super) small_signal: f64,
    /// Unscaled certified bound of the output over `|x| <= 1` and every
    /// reachable envelope, and of the remainder `y − L x`.
    bound: f64,
    remainder: f64,
    amps: [f64; HARMONICS_ORDERS],
}

impl DynamicsCore {
    /// Build at `output_rate` (validated; off the audio thread: the bound is
    /// certified here).
    pub(crate) fn try_new(
        config: &TubeDynamicsConfig,
        output_rate: f64,
    ) -> Result<Self, TubeDynamicsError> {
        Self::try_new_reach(config, output_rate, None)
    }

    /// [`Self::try_new`] with the bias reach `reach` certified as given
    /// (signed, within the depth; `None`: as far as the bound budget allows):
    /// the harmonics stage's drive follow holds the reference's reach at
    /// every drive.
    pub(crate) fn try_new_reach(
        config: &TubeDynamicsConfig,
        output_rate: f64,
        reach: Option<f64>,
    ) -> Result<Self, TubeDynamicsError> {
        Self::try_new_plate(config, output_rate, reach, None)
    }

    /// Certify the whole donor rail range when this curve plays on a tap.
    pub(crate) fn try_new_plate(
        config: &TubeDynamicsConfig,
        output_rate: f64,
        reach: Option<f64>,
        shared_depth_db: Option<f64>,
    ) -> Result<Self, TubeDynamicsError> {
        if !output_rate.is_finite() || output_rate <= 0.0 {
            return Err(TubeDynamicsError::InvalidSampleRate);
        }
        config.validate()?;
        if let Some(depth) = shared_depth_db
            && !(0.0..=super::SAG_MAX_DEPTH_DB).contains(&depth)
        {
            return Err(TubeDynamicsError::InvalidParameter(format!(
                "shared plate drop must be in 0..={} dB (got {depth})",
                super::SAG_MAX_DEPTH_DB
            )));
        }
        let mut a: Poly = [0.0; LEN];
        a[2..].copy_from_slice(&config.amplitudes);
        // As the harmonics stage computes it (same order of operations).
        let linear = 1.0
            + (3..LEN)
                .step_by(2)
                .map(|k| a[k] * T_SLOPE_0[k])
                .sum::<f64>();
        // Orders with a filter leave the unfiltered curve (their slopes stay
        // in `linear`).
        let mut tilt = [None; LEN];
        let mut terms = Vec::new();
        if let Some(t) = &config.tilt {
            for k in 2..LEN {
                if a[k] == 0.0 {
                    continue;
                }
                if let Some(f) = TiltFilter::new(&t.order_shelves(k), k, output_rate) {
                    tilt[k] = Some(f.scaled(a[k]));
                    terms.push(CertTerm::new(k, f, a[k]));
                    a[k] = 0.0;
                }
            }
        }
        let top = (2..LEN).rev().find(|&k| a[k] != 0.0).unwrap_or(1);
        let top_all = terms.iter().map(|t| t.k).fold(top, usize::max);
        let mut dcoef = [0.0; LEN];
        for j in 1..LEN - 1 {
            dcoef[j] = (j + 1) as f64 * a[j + 1];
        }

        let fc = DC_BLOCK_HZ.min(0.1 * output_rate);
        let k = (PI * fc / output_rate).tan();
        let hpf_b0 = 1.0 / (1.0 + k);
        let hpf_a1 = (k - 1.0) / (1.0 + k);

        let drop = |db: f64| -(-db / 20.0 * std::f64::consts::LN_10).exp_m1();
        let sag_k = drop(shared_depth_db.unwrap_or(config.sag.depth_db));
        let screen_k = drop(config.sag.screen_db);
        let floor = (1.0 - sag_k) * (1.0 - screen_k);
        let z_max = 1.0 / floor;
        // Fixed bias moves only with the sag.
        let bias_z = if shared_depth_db.is_some() {
            1.0 / (1.0 - sag_k)
        } else {
            z_max
        };
        let beta = if config.bias.fixed && bias_z == 1.0 {
            0.0
        } else {
            config.bias.depth
        };
        let rail = Rail {
            z_max,
            reach: config.edge * db_to_lin(PAST_EDGE_DB),
            pair: config.bias.push_pull,
        };
        let cert = match reach {
            Some(r) => certify(&a, &terms, linear, config.dc_block, hpf_b0, r, false, rail),
            None => certify(
                &a,
                &terms,
                linear,
                config.dc_block,
                hpf_b0,
                beta,
                true,
                rail,
            ),
        };
        let fixed_norm = if bias_z > 1.0 {
            1.0 / (bias_z - 1.0)
        } else {
            0.0
        };
        Ok(Self {
            linear,
            coef: a,
            dcoef,
            top,
            tilted: !terms.is_empty(),
            tilt,
            top_all,
            dc_block: config.dc_block,
            hpf_b0,
            hpf_a1,
            sag_on: shared_depth_db.is_none() && config.sag.depth_db > 0.0,
            shared_plate: shared_depth_db.is_some(),
            sag_k,
            sag_att: one_pole(config.sag.attack_ms, output_rate),
            sag_rel: one_pole(config.sag.release_ms, output_rate),
            screen_on: config.sag.screen_db > 0.0,
            screen_k,
            screen_att: one_pole(config.sag.screen_attack_ms, output_rate),
            screen_rel: one_pole(config.sag.screen_release_ms, output_rate),
            plate_floor: 1.0 - sag_k,
            env: config.drive,
            edge: config.edge,
            bias: BiasShift {
                on: cert.reach != 0.0 && beta != 0.0,
                fixed: config.bias.fixed,
                depth: beta,
                lo: cert.reach.min(0.0),
                hi: cert.reach.max(0.0),
                att: one_pole(config.bias.attack_ms, output_rate),
                rel: one_pole(config.bias.release_ms, output_rate),
                fixed_norm,
                pair: config.bias.push_pull,
            },
            small_signal: linear,
            bound: cert.bound,
            remainder: cert.remainder,
            amps: config.amplitudes,
        })
    }

    /// The same core with its output multiplied by `s` (baked into the
    /// coefficients, as the harmonics stage does).
    pub(crate) fn scaled(mut self, s: f64) -> Self {
        self.linear *= s;
        self.coef = self.coef.map(|c| c * s);
        self.dcoef = self.dcoef.map(|c| c * s);
        self.tilt = self.tilt.map(|f| f.map(|f| f.scaled(s)));
        self
    }

    /// Unscaled small-signal gain `L` with the envelopes at rest.
    pub(crate) fn small_signal(&self) -> f64 {
        self.small_signal
    }

    /// Certified bound `B` of the (unscaled) output over `|x| <= 1` and
    /// every envelope value.
    pub(crate) fn peak_bound(&self) -> f64 {
        self.bound
    }

    /// `(L_min, L_max, R)`: the output is `L x_c` plus a remainder of at
    /// most `R` (unscaled, inputs within full scale, any envelope). The
    /// rail compresses the curve, not the small-signal gain, so the direct
    /// gain is `L` at every rail (`L_min = L_max`).
    pub(crate) fn split(&self) -> (f64, f64, f64) {
        (self.small_signal, self.small_signal, self.remainder)
    }

    /// Orders with a term that fold back into the audio band at
    /// `output_rate` (the harmonics stage's rule: `k × 20 kHz > fs − 20 kHz`).
    /// Sag and bias never raise the degree; the rail's modulation adds
    /// only narrow sidebands around each harmonic.
    pub(crate) fn aliased_orders(&self, output_rate: f64) -> Vec<usize> {
        (2..LEN)
            .filter(|&k| self.amps[k - 2] != 0.0)
            .filter(|&k| k as f64 * AUDIO_BAND_HZ > output_rate - AUDIO_BAND_HZ)
            .collect()
    }

    /// `(depth, reach)` when the certified reach is short of the bias depth.
    pub(crate) fn bias_limit(&self) -> Option<(f64, f64)> {
        let reach = self.bias_reach();
        (reach.abs() < self.bias.depth.abs()).then_some((self.bias.depth, reach))
    }

    /// The plate factor of state `st` now, `1 − sag_k e_s` (a read).
    #[inline]
    pub(crate) fn plate_now(&self, st: &DynamicsState) -> f64 {
        if let Some(chassis) = st.chassis {
            1.0 - self.sag_k * chassis.envelope
        } else if self.shared_plate {
            (1.0 - st.shared_drop).max(self.plate_floor)
        } else if self.sag_on {
            1.0 - self.sag_k * st.sag
        } else {
            1.0
        }
    }

    pub(crate) fn uses_shared_plate(&self) -> bool {
        self.shared_plate
    }

    /// The rail this curve plays at, from the supply's plate factor
    /// `plate`: held at its plate floor, times its screen factor now
    /// (a screen's dropping
    /// resistor is its own, so its drop stays local). In `[floor, 1]`,
    /// `floor = (1 − sag_k)(1 − screen_k)`, the range it is certified over.
    #[inline(always)]
    pub(crate) fn rail_at(&self, st: &DynamicsState, plate: f64) -> f64 {
        let mut s = plate.max(self.plate_floor);
        if self.screen_on {
            s *= 1.0 - self.screen_k * st.screen;
        }
        s
    }

    /// `(rail s, operating point b)` of state `st` now: what the sag and
    /// the bias hold (a read, nothing steps), on its own supply.
    #[inline]
    pub(crate) fn operating_point(&self, st: &DynamicsState) -> (f64, f64) {
        self.operating_point_at(st, self.bias.parts())
    }

    /// Fixed bias references the plate of a linked stage. Cathode bias
    /// still follows its local grid envelope and the curve's effective rail.
    #[inline(always)]
    pub(super) fn bias_rail(&self, plate: f64, effective: f64) -> f64 {
        if self.shared_plate && self.bias.fixed {
            plate
        } else {
            effective
        }
    }

    /// Step every envelope on `sw` and read `(rail s, operating point b)`
    /// (`b` in the curve's input units; 0 for a push-pull pair, whose
    /// common shift a clipping core does not model): the sag and bias as a
    /// sidechain of a stage driven past its edge (`crate::harmonics::layer::clip`).
    #[inline(always)]
    pub(crate) fn envelopes(&self, st: &mut DynamicsState, sw: Swing) -> (f64, f64) {
        let p = self.rail_step(st, sw);
        let s = self.rail_at(st, p);
        let b = self
            .bias
            .step(
                &mut st.bias,
                sw.grid,
                self.bias_rail(p, s),
                self.bias.parts(),
            )
            .unwrap_or(0.0);
        (s, if self.bias.pair { 0.0 } else { b })
    }

    /// The lowest rail and the largest `|b|` [`Self::envelopes`] reads.
    pub(crate) fn envelope_range(&self) -> (f64, f64) {
        let screen = if self.screen_on {
            1.0 - self.screen_k
        } else {
            1.0
        };
        let floor = self.plate_floor * screen;
        let b = if self.bias.on && !self.bias.pair {
            self.bias.lo.abs().max(self.bias.hi.abs())
        } else {
            0.0
        };
        (floor, b)
    }

    /// The grid swing per unit input its envelopes see.
    pub(crate) fn env_gain(&self) -> f64 {
        self.env
    }

    /// Set both envelopes of `st` to their periodic steady state for the
    /// clamped input `xc` looped forever (their value at the loop's start),
    /// leaving the DC blocker as it is. Off the audio thread: a few passes
    /// of the followers over `xc`.
    pub(crate) fn presettle(&self, st: &mut DynamicsState, xc: &[f64]) {
        self.presettle_env(st, xc, self.env);
    }

    /// [`Self::presettle`] with the envelopes seeing `env |x|` (the
    /// follow's drive now).
    pub(crate) fn presettle_env(&self, st: &mut DynamicsState, xc: &[f64], env: f64) {
        self.presettle_load(st, xc, env, xc);
    }

    /// [`Self::presettle_env`] with the plate detector on `env |i|`, `i`
    /// the output current per unit input over the same loop (a
    /// load-following layer's, [`Swing`]).
    pub(crate) fn presettle_load(
        &self,
        st: &mut DynamicsState,
        xc: &[f64],
        env: f64,
        current: &[f64],
    ) {
        if self.sag_on {
            st.sag = steady_envelope(current, env, false, self.sag_att, self.sag_rel);
        }
        if self.screen_on {
            st.screen = steady_envelope(xc, env, true, self.screen_att, self.screen_rel);
        }
        if self.bias.on && !self.bias.fixed {
            st.bias = steady_envelope(xc, env, false, self.bias.att, self.bias.rel);
        }
    }

    /// Step the rail's envelopes, the plate's on the output current and
    /// the screen's on the squared grid swing: this curve's plate factor
    /// now, in `[1 − sag_k, 1]` (its rail is [`Self::rail_at`] of it).
    #[inline(always)]
    pub(crate) fn rail_step(&self, st: &mut DynamicsState, sw: Swing) -> f64 {
        let mut p = 1.0;
        if let Some(chassis) = &mut st.chassis {
            chassis.draw_sum += sw.plate;
            chassis.frames += 1;
            p = 1.0 - self.sag_k * chassis.envelope;
        } else if self.sag_on {
            st.sag = follow(st.sag, sw.plate, self.sag_att, self.sag_rel);
            p = 1.0 - self.sag_k * st.sag;
        } else if self.shared_plate {
            p = self.plate_now(st);
        }
        if self.screen_on {
            // Screen current rises steeply toward full swing.
            let r = sw.grid;
            st.screen = follow(st.screen, r * r, self.screen_att, self.screen_rel);
        }
        p
    }

    /// The detectors' inputs for input `xc` at envelope gain `env` (the
    /// nominal load: the current is the grid swing).
    #[inline(always)]
    pub(crate) fn swing(&self, xc: f64) -> Swing {
        Swing::of(xc, self.env)
    }
}

impl DynamicsCore {
    /// End of a block: the filtered orders' states flush their decaying
    /// tails (nothing to do without tilt).
    #[inline]
    pub(crate) fn end_block(&self, st: &mut DynamicsState) {
        if self.tilted {
            st.flush_tilt();
        }
    }

    /// Its cost per sample relative to an untilted core (measured at 48 and
    /// 768 kHz: about 1.9× with a tilt on the preset curves' orders, 2.3×
    /// on all eight).
    pub(crate) fn cost_factor(&self) -> f64 {
        if self.tilted { 2.0 } else { 1.0 }
    }

    /// Unscaled certified bound of the remainder `y − L x` (the distortion
    /// at any rail and bias point, DC blocker included).
    pub(crate) fn remainder_bound(&self) -> f64 {
        self.remainder
    }

    /// Maximum rail compression factor `1 / s_min` (1 without sag).
    pub(crate) fn z_max(&self) -> f64 {
        1.0 / ((1.0 - self.sag_k) * (1.0 - self.screen_k))
    }
}

/// One step of an attack/release follower of `r` in `[0, 1]`.
#[inline(always)]
fn follow(e: f64, r: f64, att: f64, rel: f64) -> f64 {
    let a = if r > e { att } else { rel };
    let e = e + a * (r - e);
    // `e` stays in [0, 1] (a convex step); snap the decay tail.
    if e < FLUSH_BELOW { 0.0 } else { e.min(1.0) }
}

/// The fixed point `e₀ = F(e₀)` of the follower run over the grid swing
/// `env |xc|` (squared with `square`; `F` maps
/// the envelope at the loop's start to its value after the loop). `F` is
/// nondecreasing and piecewise linear with slope `Π(1 − α)` below 1, so
/// `F(e) − e` falls strictly and changes sign once in `[0, 1]`: Newton steps
/// on it, kept inside a bracket (bisection when a step leaves it), find the
/// root in a few passes.
fn steady_envelope(xc: &[f64], env: f64, square: bool, att: f64, rel: f64) -> f64 {
    let run = |e0: f64| -> (f64, f64) {
        let (mut e, mut slope) = (e0, 1.0);
        for &x in xc {
            let r = (env * x.abs()).min(1.0);
            let r = if square { r * r } else { r };
            slope *= 1.0 - if r > e { att } else { rel };
            e = follow(e, r, att, rel);
        }
        (e, slope)
    };
    let (mut lo, mut hi) = (0.0_f64, 1.0_f64);
    let mut e = 0.0;
    for _ in 0..PRESETTLE_STEPS {
        let (f, slope) = run(e);
        let g = f - e;
        if g.abs() <= 1e-14 {
            return e;
        }
        if g > 0.0 {
            lo = e;
        } else {
            hi = e;
        }
        if hi - lo <= 1e-15 {
            break;
        }
        let next = e + g / (1.0 - slope);
        e = if next > lo && next < hi {
            next
        } else {
            0.5 * (lo + hi)
        };
    }
    e.clamp(0.0, 1.0)
}
