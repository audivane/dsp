//! The harmonics stage's drive following the master volume
//! ([`audivane_protocol::DriveFollow`]).
//!
//! In a hi-fi system the volume control sits before the amp, so turning up
//! drives the amp harder. The harmonics stage runs before the master volume,
//! so on its own its distortion follows the recording's level. With the
//! follow on, the stage's operating point moves with the effective master
//! volume `V` around a reference `V_ref`: the offset `o = V − V_ref` (dB,
//! within the volume's range minus the reference) moves every layer that
//! sits after the volume by `o`, held within the stage's range (below).
//!
//! - **Chebyshev** layers (static or with sag/bias), **flux** layers and
//!   **tape** (hysteresis) layers that sit after the volume follow it. A
//!   Chebyshev layer's drive is `d_j + o`, held within `-40..=+24` dB
//!   ([`HARMONICS_FOLLOW_MAX_DRIVE_DB`]). Up to 0 dB (the curve's edge, where
//!   a full-scale sine swings the whole grid: the clipping onset of the amp
//!   it stands for) it is the polynomial, its drive keeping its meaning
//!   (renormalised); a layer the volume can take past the edge runs in a
//!   clip core instead (`crate::harmonics::layer::clip`), so past it the stage clips
//!   the way its device does (grid current, cutoff, rails). Either way the
//!   stage's small-signal gain stays the reference's: as with an amp after
//!   the volume control, its linear gain does not move with the knob, only
//!   the nonlinear terms do (large signals compress more when louder). Every
//!   drive within the edge the volume can reach is checked exactly (the
//!   roots and extremes of the renormalisation, not a grid): a config whose
//!   levels cancel the fundamental anywhere there is refused.
//! - A **flux** or **tape** layer that follows the volume gets a gain
//!   `h = 10^(o/20)` in front of the nonlinearity and `1/h` after it, the
//!   offset held where the layer's H3 at 0 dBFS would leave its range
//!   (flux `-120..=-3` dBc, tape `-120..=-10` dBc) at [`H3_DB_PER_DB`]
//!   dB of H3 per dB (the slope below the knee). The tape offset also
//!   stops where its loop ceases to integrate stably.
//! - Layers ahead of the volume hold their configured drive at every
//!   volume: their distortion was fixed there, as a tape's is when it is
//!   recorded.
//!
//! # Where the volume sits
//!
//! [`super::VolumePosition`] says where the listener's volume
//! control sits in the chain: the index of the first layer after it. Layers
//! before it hold their configured drive; it and the layers after it follow
//! the volume.
//!
//! Real setups differ, so the position is the user's to set: an integrated
//! amp's pot is ahead of its gain stages (every layer follows), a source's
//! own tape or tube output stage is ahead of the preamp's pot (those layers
//! hold, the amp follows), and a preamp may put its pot at the input or
//! after a first gain stage. With no position set it comes from the layer
//! kinds: a Chebyshev layer or a flux layer linked to the output stage is an
//! amp stage behind the control; a tape layer's distortion was fixed when
//! it was recorded, and an unlinked flux layer stands for a transformer in
//! the source chain (an input or interstage transformer), so both sit ahead
//! of it and hold their drive.
//!
//! # The shared offset
//!
//! Every layer that follows the volume moves with **one** offset `o`, as in
//! a real chain: each dB of master volume is a dB at every stage after the
//! volume control. Each layer keeps its own range: a Chebyshev layer goes on
//! past its curve's edge and clips there in its own core, a flux or tape
//! layer saturates up to its own top. The stage's **clipping edge** is where
//! the first Chebyshev layer that follows reaches its edge (`plan::cap_top`):
//! from there that stage clips, its output compresses and its distortion
//! keeps rising with the volume (so a driver's inverted H2 cannot cancel
//! more of a power stage's that stopped: none stops). A flux layer linked to
//! the output stage is that amp's output transformer: it sees no more than
//! the clipped stage delivers, so it stops at the edge. Each layer keeps its
//! own floor: a distortion mechanism's low end is its own, and a very quiet
//! stage distorts very little whatever the rest does.
//!
//! A linked core is capped whether or not an output stage is present or
//! enabled: the link says the core sits after the amp's own output, not that
//! the A/B has its output stage on, so turning the stage off for a
//! comparison must not let the core follow the volume alone. `plan::core_top`
//! pins the edge into the config, so a series layer, a spectrum trace or a
//! cache key built from part of the config keeps playback's.
//!
//! # Runtime
//!
//! The offset target comes from the host ([`Harmonics::set_master_volume_db`],
//! once per block; the first call after a build jumps there). On the audio
//! thread it moves by a one-pole of [`TAU_S`] limited to
//! [`MAX_SLEW_DB_PER_S`], updated every `SUB` samples, and every
//! parameter it moves ramps linearly across each sub-block, so a volume step
//! of several dB or a drag of a sink's volume never clicks or zippers, and
//! nothing is rebuilt. In a shared-supply chain, an in-flight ramp
//! continues across callbacks. The latest target takes effect at the
//! next ramp boundary:
//!
//!
//! - the **bank**'s merged terms are recomputed for each sub-block's end
//!   (each static layer's amplitudes at its drive, as [`super::layer_amplitudes`]
//!   reads them: a stage built at that drive has these terms bit for bit),
//!   and every term and every tilted term's weight ramp from the last ones
//!   (a tilted order's filter runs at unit weight, its output weighted
//!   after, so a weight can move under a running filter); the direct gain
//!   holds the reference's;
//! - a Chebyshev layer the volume can take past its edge runs its clip
//!   core built at the top of its range with `g = 10^((o − o_top)/20) <= 1`
//!   on the curve's drive and `1/g` after it (delayed with the curve's
//!   oversampled output, so a moving drive leaves no linear residue), its
//!   small-signal gain held at the configured layer's
//!   (`ClipCore::hold_linear`): at the reference it plays the configured
//!   layer, delayed by the oversampling;
//! - a **flux** layer runs as configured with the gains `h` and `1/h`
//!   (exactly the saturator `tanh(g h u)/(g h)`);
//! - a **tape** layer that follows is built at the top of its range (drive
//!   times `h_top`, probed there) and runs with `r = h / h_top <= 1` in
//!   front and `1/r` after, so its core never sees more than full scale; its
//!   path is held to its own bound for the stage input. One ahead of the
//!   volume runs as configured;
//! - a **sag/bias** layer runs its core as configured (envelopes, bias
//!   reach, DC blockers, filter states) with its curve re-expanded at the
//!   drive now, as the bank's are (`crate::harmonics::layer::tube_dynamics::Terms`): each
//!   order's amplitude ramps per sample and is applied before anything with
//!   state (the DC blockers and each filtered order's tilt filter, at unit
//!   gain on every order a drive can reach), so a moving drive never
//!   rescales a filter's stored history and every term goes through its own
//!   order's filter, as the layer built at that drive filters it. Held, it
//!   runs in the configured core's own form (each filter scaled by its
//!   amplitude, orders at amplitude 0 skipped once drained), so a held
//!   follow costs about what the layer does without it; at the reference it
//!   is the configured layer bit for bit. The supply's direct gain holds the
//!   reference's.
//! - a **load-following** layer (`crate::harmonics::layer::load`) runs its core and
//!   emphasis as built (with sag or bias as configured, without at the
//!   start drive) with its curve's terms, range and bias depth set at the
//!   drive now in the same two forms (`crate::harmonics::layer::load::follow`); its
//!   direct gain and its bias reach hold the reference's.
//!
//! The per-sample path allocates nothing and takes no lock.
//!
//! # Bound
//!
//! The stage's bound must hold at every offset the volume can reach. It is
//! the largest of the stage's certified bounds at a grid of offsets
//! ([`GRID_STEP_DB`] apart, plus every layer's range ends, 0, each
//! Chebyshev layer's drive where its renormalisation peaks and each
//! load-following layer's knee, the drive `1/‖g‖₁` where its range stops
//! growing, which depends on the rate): at each, the
//! stage built there (Chebyshev drives moved, a flux layer's split at `g h`,
//! a followed tape layer's top core, sag/bias layers built at their drive
//! with the
//! reference's bias reach, so their filtered orders are the runtime's,
//! load-following layers at their drive with the reference's bias reach and
//! direct gain) with the reference's direct gains. The bank's and each
//! load-following layer's are exact (its bound takes the
//! direct gain); the supply's differs from the stage built there by
//! `D (Λ_ref − Λ) x`, `D` the sag's drive in `[D_min, 1]`: its middle goes
//! on the bank's direct gain and the rest, at most
//! `|Λ_ref − Λ| (1 − D_min) / 2`, is added. The clamps make the range
//! finite. A load-following layer's terms are not monotone in the drive
//! (its range and its fundamental move), so it is also bounded over every
//! interval between two points: held at any drive there, its residual is
//! at most `Σ_k sup |b_k| R_k` plus its direct gain's half range
//! (`crate::harmonics::layer::load::span`: exact sups of its terms over the
//! interval times each order's unit remainder at the largest bias reach),
//! the rest of the stage taken as the larger of its bounds at the two ends.
//! So a held configuration never reaches the hold. Between the other
//! layers' grid points and while a ramp moves the parameters, the runtime
//! holds the layers' shaped output
//! within that bound (inputs within full scale; the excess of an over passes
//! at unity slope as everywhere in the stage), so the bound, the peak gain
//! and the A/B headroom built from it hold by construction. Real signals
//! never reach the hold (tested on sweeps and noise across volume jumps).
//!
//! # Readouts
//!
//! A stage built from a config whose [`audivane_protocol::DriveFollow::volume_db`]
//! is set starts settled at that volume, so every readout (tones, spectrum,
//! level change, aliasing) runs at it through the same machinery; the
//! readout caches key on the follow, its volume and which layers it moves
//! (`cache_key`). [`drive_readout`] says where the offset puts each layer,
//! what the volume asks for against what plays, and whether the stage is at
//! its clipping edge.

use self::plan::{Plan, check_reach, core_top, shifted_drive};
use super::{
    Harmonics, HarmonicsAnalysisConfig, LEN, MIN_DRIVEN_FUNDAMENTAL, Source, T_SLOPE_0,
    clamp_input, harmonic_amplitudes,
};
use crate::harmonics::layer::clip::past::PastReach;
use crate::harmonics::layer::dispatch::LayerGroup;
use crate::harmonics::layer::group::FollowRamp;
use crate::math::db::db_to_lin;
use audivane_protocol::ipc::{HarmonicsDriveLayer, HarmonicsDriveReadout};
use audivane_protocol::{
    FLUX_MAX_H3_DB, FLUX_MIN_H3_DB, HARMONICS_FOLLOW_MAX_DRIVE_DB, HARMONICS_MIN_DRIVE_DB,
    HARMONICS_ORDERS, HYSTERESIS_MAX_H3_DB, HYSTERESIS_MIN_H3_DB, HarmonicsLayer,
};
use std::borrow::Cow;

pub(in crate::harmonics) mod build;
pub(in crate::harmonics) mod plan;

/// Samples per step of the follow ramp: the offset and every parameter it
/// moves are recomputed at each step's end and ramp linearly across it.
pub(crate) const SUB: usize = 32;
/// Time constant of the offset's smoothing, seconds.
pub const TAU_S: f64 = 0.02;
/// Fastest the offset moves, dB per second.
pub const MAX_SLEW_DB_PER_S: f64 = 400.0;
/// H3 change of a flux or tape layer per dB of its input level, dB (the
/// slope of a cubic term below the knee): its range in dB of offset is its
/// H3 range over this.
pub const H3_DB_PER_DB: f64 = 2.0;
/// Spacing of the offsets the bound is certified at, dB.
pub const GRID_STEP_DB: f64 = 3.0;

/// The offset range of `layer`'s own mechanism, dB of master volume around
/// the reference (`lo <= 0 <= hi`), for the kinds that follow the volume: a
/// Chebyshev drive within `-40..=24` dB, a flux layer's H3 within
/// `-120..=-3` dBc or a tape layer's H3 within `-120..=-10` dBc at
/// [`H3_DB_PER_DB`] dB per dB (module docs).
pub fn layer_range(layer: &HarmonicsLayer) -> (f64, f64) {
    let (lo, hi) = match layer {
        // Past the curve's edge each layer clips the way its device does
        // (`crate::harmonics::layer::clip`), up to the drive range's top.
        HarmonicsLayer::Chebyshev(l) => (
            HARMONICS_MIN_DRIVE_DB - l.drive_db,
            HARMONICS_FOLLOW_MAX_DRIVE_DB - l.drive_db,
        ),
        HarmonicsLayer::RectifiedSet(_) => (
            crate::harmonics::circuit::FOLLOW_FLOOR_DB,
            -audivane_protocol::ipc::VOLUME_MIN_DB,
        ),
        HarmonicsLayer::Flux(l) => (
            (FLUX_MIN_H3_DB - l.target_h3_db) / H3_DB_PER_DB,
            (FLUX_MAX_H3_DB - l.target_h3_db) / H3_DB_PER_DB,
        ),
        HarmonicsLayer::Hysteresis(l) => (
            (HYSTERESIS_MIN_H3_DB - l.target_h3_db) / H3_DB_PER_DB,
            (HYSTERESIS_MAX_H3_DB - l.target_h3_db) / H3_DB_PER_DB,
        ),
    };
    (lo.min(0.0), hi.max(0.0))
}

/// Whether layer `i` of `config` sits after the listener's volume control
/// and so moves with it: the layer runs (enabled, amount above 0) and
/// either [`super::VolumePosition`] puts the control before it or, with none set,
/// its kind does. By kind, a Chebyshev layer or a flux layer whose link to
/// the output stage is on is an amp stage behind the control; a tape layer's
/// distortion was fixed when it was recorded and an unlinked flux layer
/// stands for a transformer in the source chain (an input or interstage
/// transformer), so both sit ahead of it (module docs).
pub fn follows_volume(config: &HarmonicsAnalysisConfig, i: usize) -> bool {
    let Some(layer) = config.layers.get(i) else {
        return false;
    };
    if !(layer.enabled() && layer.amount() > 0.0) {
        return false;
    }
    if let Some(p) = config.volume_position {
        return p.follows(i);
    }
    match layer {
        HarmonicsLayer::Chebyshev(_) | HarmonicsLayer::RectifiedSet(_) => true,
        HarmonicsLayer::Flux(l) => l.follow_output.is_some_and(|l| l.enabled),
        HarmonicsLayer::Hysteresis(_) => false,
    }
}

/// `config` as the engine runs it: its linked flux layers resolved against
/// the output stage and, with the drive following the volume, the stage's
/// shared top pinned from the whole config
/// ([`audivane_protocol::DriveFollow::stage_cap_db`]), so every stage, trace
/// and cache key built from part of it keeps
/// playback's. Borrowed when nothing changes; pinning twice keeps the first
/// pin.
pub(crate) fn resolved(config: &HarmonicsAnalysisConfig) -> Cow<'_, HarmonicsAnalysisConfig> {
    let r = config.resolve_flux_links();
    let pinned = r
        .drive_follows_volume
        .is_some_and(|f| f.stage_cap_db.is_some());
    match (pinned, core_top(&r)) {
        (false, Some(top)) => {
            let mut c = r.into_owned();
            if let Some(f) = &mut c.drive_follows_volume {
                f.stage_cap_db = Some(top);
            }
            Cow::Owned(c)
        }
        _ => r,
    }
}

/// The follow as the readout caches must see it: the follow itself (the
/// reference, the volume it is built at and the pinned top) and which
/// layers it moves. A volume position and the layer kinds together decide
/// the membership, and two positions can share a top while moving different
/// layers, so the membership is part of the key.
pub(crate) fn cache_key(config: &HarmonicsAnalysisConfig) -> String {
    let Some(f) = config.drive_follows_volume else {
        return "follow=off".to_string();
    };
    let moves: Vec<bool> = (0..config.layers.len())
        .map(|i| follows_volume(config, i))
        .collect();
    format!("follow={f:?} moves={moves:?}")
}

/// One static Chebyshev layer of the bank, as the follow recomputes it.
#[derive(Clone, Debug)]
struct BankLayer {
    index: usize,
    /// Its signed levels at drive 0 and amount 1.
    raw: [f64; HARMONICS_ORDERS],
    drive_db: f64,
    amount: f64,
    /// Each order's filtered term in the bank (`None`: unfiltered).
    slot: [Option<usize>; HARMONICS_ORDERS],
    /// Its amplitudes at the offset last reached (kept where its levels
    /// would cancel the fundamental: the build refuses that on the grid).
    last: [f64; HARMONICS_ORDERS],
}

/// The amplitudes of a curve with signed levels `raw` at `drive_db`, as
/// [`super::layer_amplitudes`] reads them (before the amount); `None` where
/// the levels cancel the fundamental. Allocation-free.
fn driven(raw: &[f64; HARMONICS_ORDERS], drive_db: f64) -> Option<[f64; HARMONICS_ORDERS]> {
    if drive_db >= 0.0 {
        return Some(*raw);
    }
    let d = db_to_lin(drive_db);
    let h = harmonic_amplitudes(*raw, d);
    if h[1].is_nan() || h[1].abs() < MIN_DRIVEN_FUNDAMENTAL * d {
        return None;
    }
    Some(std::array::from_fn(|i| h[i + 2] / h[1]))
}

/// A sag/bias layer's follow: its core as configured, its curve's terms
/// re-expanded at the drive now ([`crate::harmonics::layer::terms_ramp::TermsRamp`]).
#[derive(Clone, Debug)]
struct DynamicLayer {
    index: usize,
    /// Its signed levels at drive 0 and amount 1.
    raw: [f64; HARMONICS_ORDERS],
    drive_db: f64,
    amount: f64,
}

impl DynamicLayer {
    /// Its amplitudes by order at drive `drive_db` (as
    /// [`super::layer_amplitudes`] reads them, the amount applied; `None`
    /// where the levels cancel the fundamental, refused in reach).
    fn amplitudes(&self, drive_db: f64) -> Option<[f64; LEN]> {
        let a = driven(&self.raw, drive_db)?;
        let mut out = [0.0; LEN];
        for (o, ak) in out[2..].iter_mut().zip(a) {
            *o = ak * self.amount;
        }
        Some(out)
    }
}

/// The bank's ramp over one sub-block (every value `v + (i + 1) d`).
#[derive(Clone, Debug)]
struct BankRamp {
    coef_v: [f64; LEN],
    coef_d: [f64; LEN],
    lin_v: f64,
    lin_d: f64,
    tilt_v: Vec<f64>,
    tilt_d: Vec<f64>,
}

/// The follow of one layer: its plan, the offset now and how each
/// layer moves with it. Built off the audio thread; the audio thread only
/// reads and writes the fixed buffers.
#[derive(Clone, Debug)]
pub(crate) struct StageFollow {
    plan: Plan,
    rate: f64,
    /// The offset target and where it is now, dB.
    target: f64,
    now: f64,
    /// In a linked chain, an active ramp spans SUB samples even if the
    /// callback ends early. `now` is its endpoint until it has played out.
    ramp_from: f64,
    ramp_elapsed: usize,
    /// Whether the host has set a volume since the build (the first one
    /// jumps).
    primed: bool,
    bank_layers: Vec<BankLayer>,
    /// The bank's direct gain at the reference, held at every offset.
    linear: f64,
    dynamic: Vec<DynamicLayer>,
    /// Each load-following layer's index and configured drive (dB).
    load: Vec<(usize, f64)>,
    ramp: BankRamp,
    /// Scratch for the bank's tilt weights (one per filtered term).
    tilt_w: Vec<f64>,
}

/// Move each volume event with the audio to its layer. Retain the offset
/// history separately so a load's monitor follows the returned audio.
#[derive(Clone, Debug)]
pub(super) struct ControlDelay {
    targets: Vec<Option<f64>>,
    target_pos: usize,
    target: Option<f64>,
    offsets: Vec<f64>,
    offset_pos: usize,
    pub(super) offset: f64,
}

impl ControlDelay {
    fn new(input: usize, output: usize, offset: f64) -> Self {
        Self {
            targets: vec![None; input],
            target_pos: 0,
            target: None,
            offsets: vec![offset; output],
            offset_pos: 0,
            offset,
        }
    }

    pub(super) fn reset(&mut self, offset: f64) {
        self.targets.fill(self.target);
        self.target_pos = 0;
        self.offsets.fill(offset);
        self.offset_pos = 0;
        self.offset = offset;
    }

    /// The delayed target and the span over which it holds.
    fn next(&mut self, frames: usize) -> (Option<f64>, usize) {
        if self.targets.is_empty() {
            return (self.target, frames);
        }
        let target = self.targets[self.target_pos];
        let mut n = 0;
        while n < frames && self.targets[self.target_pos] == target {
            self.targets[self.target_pos] = self.target;
            self.target_pos += 1;
            if self.target_pos == self.targets.len() {
                self.target_pos = 0;
            }
            n += 1;
        }
        (target, n)
    }

    fn record(&mut self, f: &StageFollow, elapsed: usize, n: usize, ramping: bool) {
        if self.offsets.is_empty() {
            self.offset = f.offset_db();
            return;
        }
        for i in 1..=n {
            let offset = if ramping {
                f.ramp_from + (f.now - f.ramp_from) * ((elapsed + i) as f64 / SUB as f64)
            } else {
                f.now
            };
            self.offset = std::mem::replace(&mut self.offsets[self.offset_pos], offset);
            self.offset_pos += 1;
            if self.offset_pos == self.offsets.len() {
                self.offset_pos = 0;
            }
        }
    }
}

impl StageFollow {
    /// The offset now, dB.
    pub(crate) fn offset_db(&self) -> f64 {
        if self.ramp_elapsed < SUB {
            self.ramp_from + (self.now - self.ramp_from) * (self.ramp_elapsed as f64 / SUB as f64)
        } else {
            self.now
        }
    }

    /// Set the master volume (dB); a value that is not finite is ignored
    /// (the offset holds). The first call after the build jumps there.
    fn set_volume(&mut self, volume_db: f64) -> bool {
        if !volume_db.is_finite() {
            return false;
        }
        self.target = self.plan.master(volume_db - self.plan.reference_db);
        if !self.primed {
            self.primed = true;
            self.now = self.target;
            self.ramp_elapsed = SUB;
            return true;
        }
        false
    }

    /// Move the offset over the next `n` samples; its new value.
    fn advance(&mut self, n: usize) -> f64 {
        let diff = self.target - self.now;
        if diff == 0.0 {
            return self.now;
        }
        let a = -(-(n as f64) / (TAU_S * self.rate)).exp_m1();
        let max = MAX_SLEW_DB_PER_S * n as f64 / self.rate;
        let step = (diff * a).max(-max).min(max);
        self.now += step;
        if (self.target - self.now).abs() < 1e-4 {
            self.now = self.target;
        }
        self.now
    }

    /// The bank's terms at master offset `o`: the unfiltered amplitudes by
    /// order and the amplitudes of every order (summed in config order, as a
    /// stage built there sums them); the filtered terms' weights into
    /// `self.tilt_w`.
    fn bank_terms(&mut self, o: f64) -> ([f64; LEN], [f64; HARMONICS_ORDERS]) {
        let mut flat = [0.0; HARMONICS_ORDERS];
        let mut total = [0.0; HARMONICS_ORDERS];
        self.tilt_w.fill(0.0);
        for bl in &mut self.bank_layers {
            let d = shifted_drive(bl.drive_db, self.plan.offset(bl.index, o));
            if let Some(a) = driven(&bl.raw, d) {
                bl.last = a.map(|ak| ak * bl.amount);
            }
            for i in 0..HARMONICS_ORDERS {
                let a = bl.last[i];
                total[i] += a;
                match bl.slot[i] {
                    None => flat[i] += a,
                    Some(s) => {
                        if let Some(w) = self.tilt_w.get_mut(s) {
                            *w += a;
                        }
                    }
                }
            }
        }
        let mut coef = [0.0; LEN];
        coef[2..].copy_from_slice(&flat);
        (coef, total)
    }

    /// Every group's gains at master offset `o`.
    fn group_targets(&self, groups: &mut [LayerGroup], o: f64, n: usize, settle: bool) {
        for group in groups {
            match group {
                LayerGroup::Flux(g) => {
                    for (r, &i) in g.gains.iter_mut().zip(&g.indices) {
                        let h = db_to_lin(self.plan.offset(i, o));
                        set(r, [h, 1.0 / h, 0.0], n, settle);
                    }
                }
                LayerGroup::Hysteresis(g) => {
                    for ((r, &i), core) in g.gains.iter_mut().zip(&g.indices).zip(&g.cores) {
                        // Built at the top: `r = h / h_top <= 1`.
                        let gin = db_to_lin(self.plan.offset(i, o)) / core.drive_scale;
                        set(r, [gin, 1.0 / gin, 0.0], n, settle);
                    }
                }
                LayerGroup::Dynamic(g) => {
                    for j in 0..g.terms.len() {
                        let Some(&i) = g.indices.get(j) else {
                            continue;
                        };
                        let Some(dl) = self.dynamic.iter().find(|d| d.index == i) else {
                            continue;
                        };
                        let d = shifted_drive(dl.drive_db, self.plan.offset(i, o));
                        // Kept where they last were if the levels cancel the
                        // fundamental (refused in reach, `check_reach`).
                        let Some(a) = dl.amplitudes(d) else {
                            continue;
                        };
                        // Its curve ends and its envelopes see the swing at
                        // the drive now.
                        let drive = db_to_lin(d).min(1.0);
                        if settle {
                            g.terms_hold(j, &a, drive);
                        } else {
                            g.terms_toward(j, &a, drive, n);
                        }
                    }
                }
                LayerGroup::Load(g) => {
                    for j in 0..g.cores.len() {
                        let Some(&i) = g.indices.get(j) else {
                            continue;
                        };
                        let Some(&(_, at)) = self.load.iter().find(|l| l.0 == i) else {
                            continue;
                        };
                        let d = shifted_drive(at, self.plan.offset(i, o));
                        g.load_follow(j, |c| c.follow_target(d, n * c.sample_factor(), settle));
                    }
                }
                // Its drive times `g` against the drive it was built at.
                LayerGroup::Clip(g) => {
                    for (r, &i) in g.gains.iter_mut().zip(&g.indices) {
                        let gin = db_to_lin(self.plan.offset(i, o) - self.plan.built(i));
                        set(r, [gin, 1.0 / gin, 0.0], n, settle);
                    }
                }
            }
        }
    }
}

/// Ramp `r` to `to` over `n` samples, or hold it there.
fn set(r: &mut FollowRamp, to: [f64; 3], n: usize, settle: bool) {
    if settle {
        *r = FollowRamp::at(to);
    } else {
        r.toward(to, n);
    }
}

impl Harmonics {
    /// Put every parameter at master offset `o` now, held.
    fn settle_follow(&mut self, f: &mut StageFollow, o: f64) {
        let (coef, total) = f.bank_terms(o);
        let linear = f.linear;
        self.bank.coef = coef;
        self.bank.linear = linear;
        self.bank.amps = total;
        for (t, &w) in self.bank.tilt.iter_mut().zip(&f.tilt_w) {
            t.weight = w;
        }
        f.ramp.coef_v = coef;
        f.ramp.coef_d = [0.0; LEN];
        f.ramp.lin_v = linear;
        f.ramp.lin_d = 0.0;
        f.ramp.tilt_v.copy_from_slice(&f.tilt_w);
        f.ramp.tilt_d.fill(0.0);
        f.group_targets(&mut self.groups, o, 1, true);
    }

    /// Start a ramp to master offset `o` over the next `n` samples.
    fn ramp_follow(&mut self, f: &mut StageFollow, o: f64, n: usize) {
        let (coef, total) = f.bank_terms(o);
        let linear = f.linear;
        let inv = 1.0 / n as f64;
        let r = &mut f.ramp;
        r.coef_v = self.bank.coef;
        r.coef_d = std::array::from_fn(|k| (coef[k] - self.bank.coef[k]) * inv);
        r.lin_v = self.bank.linear;
        r.lin_d = (linear - self.bank.linear) * inv;
        for (((v, d), t), &w) in r
            .tilt_v
            .iter_mut()
            .zip(r.tilt_d.iter_mut())
            .zip(&self.bank.tilt)
            .zip(&f.tilt_w)
        {
            *v = t.weight;
            *d = (w - t.weight) * inv;
        }
        // Where the ramp ends (the bank holds these after it).
        self.bank.coef = coef;
        self.bank.linear = linear;
        self.bank.amps = total;
        for (t, &w) in self.bank.tilt.iter_mut().zip(&f.tilt_w) {
            t.weight = w;
        }
        f.group_targets(&mut self.groups, o, n, false);
    }

    /// The ramp is over: every group holds where it ended.
    fn end_ramp(&mut self, n: usize) {
        for group in &mut self.groups {
            let gains = match group {
                LayerGroup::Flux(g) => &mut g.gains,
                LayerGroup::Hysteresis(g) => &mut g.gains,
                LayerGroup::Dynamic(g) => {
                    g.terms_settle(n);
                    continue;
                }
                LayerGroup::Load(g) => {
                    for j in 0..g.cores.len() {
                        g.load_follow(j, |c| c.follow_settle(n * c.sample_factor()));
                    }
                    continue;
                }
                LayerGroup::Clip(g) => &mut g.gains,
            };
            for r in gains {
                r.settle(n);
            }
        }
    }

    /// The layers with the drive following the volume, in place
    /// ([`Self::process_layers`]). Real-time safe.
    pub(super) fn process_follow<const LINKED: bool>(&mut self, chans: &mut [&mut [f64]]) {
        let Some(mut f) = self.follow.take() else {
            return;
        };
        let nch = chans.len().min(self.channels);
        let chans = &mut chans[..nch];
        let len = chans.iter().map(|c| c.len()).max().unwrap_or(0);
        let bound = self.bound;
        let mut delay = self.follow_delay.take();
        let mut start = 0;
        let mut target_end = 0;
        while start < len {
            if start == target_end
                && let Some(delay) = &mut delay
            {
                let (target, n) = delay.next(len - start);
                target_end += n;
                if let Some(volume) = target {
                    f.set_volume(volume);
                }
            }
            let mut n = SUB.min(len - start);
            if delay.is_some() {
                n = n.min(target_end - start);
            }
            let (ramping, elapsed) = if LINKED {
                let ramping = self.begin_linked_ramp(&mut f);
                if ramping {
                    n = n.min(SUB - f.ramp_elapsed);
                }
                (ramping, if ramping { f.ramp_elapsed } else { 0 })
            } else {
                let before = f.now;
                let o = f.advance(n);
                let ramping = o != before;
                if ramping {
                    self.ramp_follow(&mut f, o, n);
                }
                (ramping, 0)
            };
            let ramp = ramping.then_some(&f.ramp);
            let mut c = 0;
            while self.paired && c + 1 < nch {
                let (head, tail) = chans.split_at_mut(c + 1);
                let (a, b) = (&mut *head[c], &mut *tail[0]);
                if a.len() >= start + n && b.len() >= start + n {
                    self.follow_pair(
                        c,
                        [&mut a[start..start + n], &mut b[start..start + n]],
                        ramp,
                        bound,
                        elapsed,
                    );
                } else {
                    for (j, ch) in [a, b].into_iter().enumerate() {
                        let end = ch.len().min(start + n);
                        if start < end {
                            self.follow_chunk::<SUB, false>(
                                c + j,
                                &mut ch[start..end],
                                ramp,
                                bound,
                                elapsed,
                            );
                        }
                    }
                }
                c += 2;
            }
            for (c, ch) in chans.iter_mut().enumerate().skip(c) {
                let end = ch.len().min(start + n);
                if start < end {
                    self.follow_chunk::<SUB, false>(c, &mut ch[start..end], ramp, bound, elapsed);
                }
            }
            if ramping {
                if LINKED {
                    self.finish_linked_ramp(&mut f, n);
                } else {
                    self.end_ramp(n);
                }
            }
            if let Some(delay) = &mut delay {
                delay.record(&f, elapsed, n, ramping);
            }
            start += n;
        }
        self.follow_delay = delay;
        for c in 0..nch {
            self.end_block(c);
        }
        self.follow = Some(f);
    }

    /// Finish an in-flight ramp before using a new target. The ramp
    /// phase follows elapsed samples, independent of callback boundaries.
    fn begin_linked_ramp(&mut self, f: &mut StageFollow) -> bool {
        if f.ramp_elapsed < SUB {
            return true;
        }
        let before = f.now;
        let to = f.advance(SUB);
        if to == before {
            return false;
        }
        f.ramp_from = before;
        f.ramp_elapsed = 0;
        self.ramp_follow(f, to, SUB);
        true
    }

    fn finish_linked_ramp(&mut self, f: &mut StageFollow, n: usize) {
        f.ramp_elapsed += n;
        if f.ramp_elapsed == SUB {
            self.end_ramp(SUB);
        }
    }

    /// Begin the ramp, if needed, before running this span on any channel.
    /// A sub-block ends before the next coefficients are needed.
    pub(super) fn prepare_series_follow(&mut self, n: usize) -> usize {
        let Some(mut f) = self.follow.take() else {
            return n;
        };
        let n = if self.begin_linked_ramp(&mut f) {
            n.min(SUB - f.ramp_elapsed)
        } else {
            n
        };
        self.follow = Some(f);
        n
    }

    pub(super) fn advance_series_follow(&mut self, n: usize) {
        if let Some(mut f) = self.follow.take() {
            if f.ramp_elapsed < SUB {
                self.finish_linked_ramp(&mut f, n);
            }
            self.follow = Some(f);
        }
    }

    #[inline]
    pub(super) fn follow_sample(&mut self, c: usize, out: &mut [f64], i: usize) {
        let f = self.follow.as_ref().expect("follow enabled");
        let elapsed = if f.ramp_elapsed < SUB {
            f.ramp_elapsed + i
        } else {
            0
        };
        self.follow_chunk::<1, true>(c, out, None, self.bound, elapsed);
    }

    /// One sub-block of channel `c`: the bank (ramping with `ramp`), each
    /// group's sum, and the hold at the bound.
    #[inline]
    fn follow_chunk<const N: usize, const LINKED: bool>(
        &mut self,
        c: usize,
        out: &mut [f64],
        ramp: Option<&BankRamp>,
        bound: f64,
        elapsed: usize,
    ) {
        let n = out.len().min(N);
        let out = &mut out[..n];
        let mut x = [0.0; N];
        let mut xc = [0.0; N];
        let mut acc = [0.0; N];
        let mut now = [0.0; N];
        let mut raw = [0.0; N];
        let late = self.align(c, out, &mut now[..n], &mut raw[..n]);
        let reach = self.reach_input(late, out, &mut raw[..n]);
        x[..n].copy_from_slice(out);
        clamp_input(out, &mut xc[..n]);
        let ramp = if LINKED {
            self.follow
                .as_ref()
                .filter(|f| f.ramp_elapsed < SUB)
                .map(|f| &f.ramp)
        } else {
            ramp
        };
        match ramp {
            Some(r) => bank_ramped(&mut self.bank, c, out, r, elapsed),
            None => self.bank.run(c, out),
        }
        for group in &mut self.groups {
            let input: &[f64] = match Self::source(late, reach, group) {
                Source::Clamped => &xc[..n],
                Source::Now => &now[..n],
                Source::Raw => &raw[..n],
            };
            group.run(c, input, &mut acc[..n], elapsed);
            for (y, &v) in out.iter_mut().zip(acc.iter()) {
                *y += v;
            }
        }
        hold(out, &x[..n], &xc[..n], bound, self.bank.reach.as_deref());
    }

    /// [`Self::follow_chunk`] on channels `c` and `c + 1` in lockstep.
    #[inline]
    fn follow_pair(
        &mut self,
        c: usize,
        out: [&mut [f64]; 2],
        ramp: Option<&BankRamp>,
        bound: f64,
        elapsed: usize,
    ) {
        let [o0, o1] = out;
        let n = o0.len().min(o1.len()).min(SUB);
        let (o0, o1) = (&mut o0[..n], &mut o1[..n]);
        let mut x = [[0.0; SUB]; 2];
        let mut xc = [[0.0; SUB]; 2];
        let mut acc = [[0.0; SUB]; 2];
        let mut now = [[0.0; SUB]; 2];
        let mut raw = [[0.0; SUB]; 2];
        {
            let [n0, n1] = &mut now;
            let [r0, r1] = &mut raw;
            self.align(c, o0, &mut n0[..n], &mut r0[..n]);
            self.align(c + 1, o1, &mut n1[..n], &mut r1[..n]);
        }
        let late = self.delay.is_some();
        let reach = self.reach_input(late, o0, &mut raw[0][..n]);
        self.reach_input(late, o1, &mut raw[1][..n]);
        x[0][..n].copy_from_slice(o0);
        x[1][..n].copy_from_slice(o1);
        clamp_input(o0, &mut xc[0][..n]);
        clamp_input(o1, &mut xc[1][..n]);
        match ramp {
            Some(r) => {
                bank_ramped(&mut self.bank, c, o0, r, elapsed);
                bank_ramped(&mut self.bank, c + 1, o1, r, elapsed);
            }
            None => {
                self.bank.run(c, o0);
                self.bank.run(c + 1, o1);
            }
        }
        let [x0, x1] = &xc;
        let [n0, n1] = &now;
        let [r0, r1] = &raw;
        let [a0, a1] = &mut acc;
        for group in &mut self.groups {
            let input: [&[f64]; 2] = match Self::source(late, reach, group) {
                Source::Clamped => [&x0[..n], &x1[..n]],
                Source::Now => [&n0[..n], &n1[..n]],
                Source::Raw => [&r0[..n], &r1[..n]],
            };
            group.run_pair(c, input, [&mut a0[..n], &mut a1[..n]], elapsed);
            for (y, &v) in o0.iter_mut().zip(a0.iter()) {
                *y += v;
            }
            for (y, &v) in o1.iter_mut().zip(a1.iter()) {
                *y += v;
            }
        }
        hold(
            o0,
            &x[0][..n],
            &xc[0][..n],
            bound,
            self.bank.reach.as_deref(),
        );
        hold(
            o1,
            &x[1][..n],
            &xc[1][..n],
            bound,
            self.bank.reach.as_deref(),
        );
    }

    pub(super) fn align_follow(&mut self, input: usize, output: usize) {
        if let Some(f) = &self.follow
            && input + output > 0
        {
            self.follow_delay = Some(Box::new(ControlDelay::new(input, output, f.offset_db())));
        }
    }

    /// Set the effective master volume, dB (after the ceiling): with the
    /// drive following the volume, the
    /// layers move toward its offset from the reference (the first call
    /// after a build jumps there; a value that is not finite holds the
    /// offset). Does nothing with the follow off. Real-time safe: a store.
    pub fn set_master_volume_db(&mut self, volume_db: f64) {
        self.set_volume_with_trim(volume_db, Default::default());
    }

    /// The physical knob plays the master and the pair's sample-rate trim
    /// together. Drive followers see the effective knob at the block start.
    pub(crate) fn set_volume_with_trim(
        &mut self,
        volume_db: f64,
        trim: crate::harmonics::volume::MatchTrim,
    ) {
        if let Some(k) = &mut self.knob {
            k.set_db(volume_db);
            k.set_trim(trim);
        }
        if let Some(source) = &mut self.source {
            source.set_knob(volume_db, trim);
        }
        let effective_db = volume_db + trim.db(0);
        if let Some(c) = &mut self.circuit {
            c.set_master_volume_db(effective_db);
        }
        for layer in &mut self.series {
            layer.set_volume_with_trim(volume_db, trim);
        }
        let volume_db = effective_db;
        if !volume_db.is_finite() {
            return;
        }
        if let Some(mut f) = self.follow.take() {
            if let Some(delay) = &mut self.follow_delay {
                delay.target = Some(volume_db);
                if !f.primed && f.set_volume(volume_db) {
                    let o = f.now;
                    self.settle_follow(&mut f, o);
                    if let Some(delay) = &mut self.follow_delay {
                        delay.reset(o);
                    }
                }
            } else if f.set_volume(volume_db) {
                let o = f.now;
                self.settle_follow(&mut f, o);
            }
            self.follow = Some(f);
        }
    }

    /// The drive offset now, dB (`None`: the follow is off; in series the
    /// first layer's, every layer moving with the same master offset
    /// within its own range).
    pub fn drive_offset_db(&self) -> Option<f64> {
        if let Some(offset) = self
            .circuit
            .as_deref()
            .and_then(crate::harmonics::circuit::CircuitStage::drive_offset_db)
        {
            return Some(offset);
        }
        if let Some(f) = &self.follow {
            return Some(
                self.follow_delay
                    .as_ref()
                    .map_or_else(|| f.offset_db(), |d| d.offset),
            );
        }
        self.series.iter().find_map(Harmonics::drive_offset_db)
    }
}

/// The bank on channel `c` with its terms ramping (`ramp`), in place.
#[inline]
fn bank_ramped(
    bank: &mut super::ChebyshevBank,
    c: usize,
    chan: &mut [f64],
    r: &BankRamp,
    elapsed: usize,
) {
    let Some(&z) = bank.dc_state.get(c) else {
        return;
    };
    let mut z1 = z;
    let ntilt = bank.tilt.len();
    let Some(tst) = bank.tilt_state.get_mut(c * ntilt..(c + 1) * ntilt) else {
        return;
    };
    let top = bank.top;
    let top_all = top.max(bank.tilt_top);
    let (b0, a1) = (bank.hpf_b0, bank.hpf_a1);
    for (i, s) in chan.iter_mut().enumerate() {
        let k1 = (elapsed + i + 1) as f64;
        let x = if s.is_finite() { *s } else { 0.0 };
        let xc = x.clamp(-1.0, 1.0);
        let over = x - xc;
        let two_x = 2.0 * xc;
        let (mut t_prev, mut t) = (1.0, xc);
        let mut d = [0.0; LEN];
        for (k, dk) in d.iter_mut().enumerate().take(top_all + 1).skip(2) {
            let t_next = two_x * t - t_prev;
            t_prev = t;
            t = t_next;
            *dk = t - T_SLOPE_0[k] * xc - super::T_AT_0[k];
        }
        let lin = r.lin_v + k1 * r.lin_d;
        let mut acc = [0.0; 2];
        // Past the edge the layer's own curve at its reference drive (module
        // docs of `harmonics`, "Series edge"), else the excess at unity.
        let mut rest = over;
        if over != 0.0
            && let Some(p) = bank.past.as_deref()
        {
            let (even, odd) = p.excess(x, xc);
            acc[0] += even;
            rest = odd;
        }
        for k in 2..=top {
            acc[k & 1] += (r.coef_v[k] + k1 * r.coef_d[k]) * d[k];
        }
        for (j, (term, st)) in bank.tilt.iter().zip(tst.iter_mut()).enumerate() {
            let w = r.tilt_v[j] + k1 * r.tilt_d[j];
            acc[term.k & 1] += w * term.filter.tick(st, d[term.k]);
        }
        let [e, o] = acc;
        let e = if bank.dc_block {
            let y = b0 * e + z1;
            z1 = -b0 * e - a1 * y;
            if !(z1.abs() >= super::DC_FLUSH_BELOW && z1.is_finite()) {
                z1 = 0.0;
            }
            y
        } else {
            e
        };
        *s = lin * xc + o + e + rest;
    }
    if let Some(z) = bank.dc_state.get_mut(c) {
        *z = z1;
    }
}

/// Hold the layers' shaped output within `bound` (module docs, "Bound"):
/// `y − (x − x_c)` within `±bound`, the over added back.
#[inline(always)]
fn hold(out: &mut [f64], x: &[f64], xc: &[f64], bound: f64, past: Option<&PastReach>) {
    for ((y, &x), &xc) in out.iter_mut().zip(x).zip(xc) {
        let over = if x.is_finite() { x - xc } else { 0.0 };
        // A series layer past full scale reads its own curve: what that
        // reaches is certified on its own (module docs of `harmonics`,
        // "Series edge").
        let b = match past {
            Some(p) if over != 0.0 => bound + p.at(over.abs()) + over.abs(),
            _ => bound,
        };
        *y = (*y - over).max(-b).min(b) + over;
    }
}

/// Where the follow of `config` puts its layers at the volume it is built
/// at ([`audivane_protocol::DriveFollow::volume_db`]; `None`: off).
pub fn drive_readout(config: &HarmonicsAnalysisConfig) -> Option<HarmonicsDriveReadout> {
    // Flux layers that follow the output stage at their derived fields.
    let config = &*resolved(config);
    let plan = Plan::new(config)?;
    let o = plan.start;
    Some(HarmonicsDriveReadout {
        volume_db: plan.reference_db + o,
        offset_db: o,
        applied_db: plan.applied(o),
        at_limit: plan.at_limit(o),
        layers: config
            .layers
            .iter()
            .enumerate()
            .filter(|(_, l)| l.enabled())
            .map(|(i, l)| {
                let at = plan.offset(i, o);
                HarmonicsDriveLayer {
                    layer: i as u32,
                    offset_db: at,
                    drive_db: match l {
                        HarmonicsLayer::Chebyshev(c) => Some(shifted_drive(c.drive_db, at)),
                        _ => None,
                    },
                    // Only a layer that moves with the volume is held: one
                    // that keeps its configured drive is not at a range end.
                    held: follows_volume(config, i) && (at - o).abs() > 1e-9,
                }
            })
            .collect(),
    })
}

/// Check `config`'s drive follow (when on): its range, and every Chebyshev
/// layer at every drive the follow can take it to, exactly (where its
/// levels would cancel the fundamental, the stage could not build). Off the
/// audio thread; cheap (no layer is calibrated).
pub fn validate(config: &HarmonicsAnalysisConfig) -> Result<(), String> {
    let Some(f) = &config.drive_follows_volume else {
        return Ok(());
    };
    f.validate()?;
    let config = &*resolved(config);
    let Some(plan) = Plan::new(config) else {
        return Ok(());
    };
    check_reach(config, &plan)
}

/// `config` built at master volume `volume_db` (with the follow on; the
/// config unchanged otherwise): what a readout at that volume takes.
pub fn at_volume(config: &HarmonicsAnalysisConfig, volume_db: f64) -> HarmonicsAnalysisConfig {
    let mut c = config.clone();
    if let Some(f) = &mut c.drive_follows_volume {
        f.volume_db = volume_db.is_finite().then_some(volume_db);
    }
    c
}

#[cfg(test)]
mod tests;
