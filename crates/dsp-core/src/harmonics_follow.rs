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
//!   clip core instead (`crate::harmonics_clip`), so past it the stage clips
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
//! the first Chebyshev layer that follows reaches its edge ([`cap_top`]):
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
//! comparison must not let the core follow the volume alone. [`core_top`]
//! pins the edge into the config, so a series layer, a spectrum trace or a
//! cache key built from part of the config keeps playback's.
//!
//! # Runtime
//!
//! The offset target comes from the host ([`Harmonics::set_master_volume_db`],
//! once per block; the first call after a build jumps there). On the audio
//! thread it moves by a one-pole of [`TAU_S`] limited to
//! [`MAX_SLEW_DB_PER_S`], updated every [`SUB`] samples, and every
//! parameter it moves ramps linearly across each sub-block, so a volume step
//! of several dB or a drag of a sink's volume never clicks or zippers, and
//! nothing is rebuilt. In a shared-supply chain, an in-flight ramp
//! continues across callbacks. The latest target takes effect at the
//! next ramp boundary:
//!
//!
//! - the **bank**'s merged terms are recomputed for each sub-block's end
//!   (each static layer's amplitudes at its drive, as [`layer_amplitudes`]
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
//!   drive now, as the bank's are (`crate::tube_dynamics::Terms`): each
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
//! - a **load-following** layer (`crate::harmonics_load`) runs its core and
//!   emphasis as built (with sag or bias as configured, without at the
//!   start drive) with its curve's terms, range and bias depth set at the
//!   drive now in the same two forms (`crate::harmonics_load::follow`); its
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
//! (`crate::harmonics_load::span`: exact sups of its terms over the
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
//! ([`cache_key`]). [`drive_readout`] says where the offset puts each layer,
//! what the volume asks for against what plays, and whether the stage is at
//! its clipping edge.

use super::HarmonicsAnalysisConfig;
use super::{
    Harmonics, HarmonicsError, LEN, MIN_DRIVEN_FUNDAMENTAL, Source, T_SLOPE_0, TiltTerm,
    clamp_input, harmonic_amplitudes,
};
use crate::harmonics_clip::PastReach;
use crate::harmonics_layer::{FollowRamp, Held, LayerGroup, Split, TermsRamp};
use crate::harmonics_load::applies as follows_load;
use crate::harmonics_load::span::LoadSpan;
use crate::harmonics_sim::Lru;
use crate::harmonics_tilt::{TiltFilter, TiltState};
use crate::{db_to_lin, lin_to_db};
use audivane_protocol::ipc::{
    HarmonicsDriveLayer, HarmonicsDriveReadout, VOLUME_MAX_DB, VOLUME_MIN_DB,
};
use audivane_protocol::{
    ChebyshevLayer, DriveFollow, FLUX_MAX_H3_DB, FLUX_MIN_H3_DB, HARMONICS_FOLLOW_MAX_DRIVE_DB,
    HARMONICS_MIN_DRIVE_DB, HARMONICS_ORDERS, HYSTERESIS_MAX_H3_DB, HYSTERESIS_MIN_H3_DB,
    HarmonicsLayer,
};
use std::borrow::Cow;
use std::sync::Mutex;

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
/// Most stages' grid bounds kept (by config and rate).
const GRID_ENTRIES: usize = 32;

/// The offset range of `layer`'s own mechanism, dB of master volume around
/// the reference (`lo <= 0 <= hi`), for the kinds that follow the volume: a
/// Chebyshev drive within `-40..=24` dB, a flux layer's H3 within
/// `-120..=-3` dBc or a tape layer's H3 within `-120..=-10` dBc at
/// [`H3_DB_PER_DB`] dB per dB (module docs).
pub fn layer_range(layer: &HarmonicsLayer) -> (f64, f64) {
    let (lo, hi) = match layer {
        // Past the curve's edge each layer clips the way its device does
        // (`crate::harmonics_clip`), up to the drive range's top.
        HarmonicsLayer::Chebyshev(l) => (
            HARMONICS_MIN_DRIVE_DB - l.drive_db,
            HARMONICS_FOLLOW_MAX_DRIVE_DB - l.drive_db,
        ),
        HarmonicsLayer::RectifiedSet(_) => (
            crate::harmonics_circuit::FOLLOW_FLOOR_DB,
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
/// either [`VolumePosition`] puts the control before it or, with none set,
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

/// The offset range of every layer of `config` within the volume's reach
/// `reach`: (0, 0) for a layer that holds its drive whatever the volume,
/// its own kind's range otherwise (before the shared top).
fn own_ranges(config: &HarmonicsAnalysisConfig, reach: (f64, f64)) -> Vec<(f64, f64)> {
    config
        .layers
        .iter()
        .enumerate()
        .map(|(i, l)| {
            if !follows_volume(config, i) {
                return (0.0, 0.0);
            }
            let (lo, hi) = layer_range(l);
            (lo.max(reach.0), hi.min(reach.1))
        })
        .collect()
}

/// The volume's reach around `f`'s reference.
fn reach_of(f: &DriveFollow) -> (f64, f64) {
    (
        (VOLUME_MIN_DB - f.reference_db).min(0.0),
        (VOLUME_MAX_DB - f.reference_db).max(0.0),
    )
}

/// The clipping edge of the stage after the volume, as an offset: where the
/// first Chebyshev layer that follows reaches its curve's edge (drive 0 dB;
/// one configured past it is there already). Past it that layer clips in
/// its own core (`crate::harmonics_clip`) and goes on to the top of its
/// drive range; a flux layer linked to the output stage is its
/// transformer and sees no more than the clipped stage delivers, so it
/// stops here. The other layers keep their own ranges.
fn cap_top(config: &HarmonicsAnalysisConfig, pinned: Option<f64>) -> Option<f64> {
    if let Some(top) = pinned {
        return Some(top);
    }
    let mut top: Option<f64> = None;
    for (i, layer) in config.layers.iter().enumerate() {
        if !follows_volume(config, i) {
            continue;
        }
        if let HarmonicsLayer::Chebyshev(l) = layer {
            let headroom = (-l.drive_db).max(0.0);
            top = Some(top.map_or(headroom, |t| t.min(headroom)));
        }
    }
    top
}

/// Whether layer `i` of `config` is a transformer core the stage's
/// clipping edge caps ([`cap_top`]).
fn capped(config: &HarmonicsAnalysisConfig, i: usize) -> bool {
    matches!(config.layers.get(i), Some(HarmonicsLayer::Flux(f)) if f.follow_output.is_some_and(|l| l.enabled))
}

/// The stage's clipping edge ([`cap_top`]) from the whole config (`None`:
/// no Chebyshev layer follows).
fn core_top(config: &HarmonicsAnalysisConfig) -> Option<f64> {
    config.drive_follows_volume?;
    cap_top(config, None)
}

/// `config` as the engine runs it: its linked flux layers resolved against
/// the output stage and, with the drive following the volume, the stage's
/// shared top pinned from the whole config ([`DriveFollow::stage_cap_db`]),
/// so every stage, trace and cache key built from part of it keeps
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

/// A Chebyshev drive moved by `offset`, held within the drive range.
fn shifted_drive(drive_db: f64, offset: f64) -> f64 {
    if offset == 0.0 {
        // Held (a clipping layer keeps a drive above the follow's top).
        return drive_db;
    }
    (drive_db + offset).clamp(HARMONICS_MIN_DRIVE_DB, HARMONICS_FOLLOW_MAX_DRIVE_DB)
}

/// Where the follow can take each layer of a config.
#[derive(Clone, Debug)]
pub(crate) struct Plan {
    reference_db: f64,
    /// The offsets the master volume can reach (its range minus the
    /// reference).
    reach: (f64, f64),
    /// Each config layer's offset range within `reach` (`lo <= 0 <= hi`):
    /// (0, 0) for a layer that holds its drive, its own floor and the
    /// stage's shared top otherwise.
    ranges: Vec<(f64, f64)>,
    /// The top offset the layers after the volume share before the volume's
    /// reach (module docs, "The shared offset"); `None`: none follows.
    top: Option<f64>,
    /// The offset the stage is built at.
    start: f64,
    /// The layers the volume can take past their edge: each runs in a
    /// clip core built at the top of its range, the follow's gain on its
    /// drive (`crate::harmonics_clip`).
    clips: Vec<bool>,
}

impl Plan {
    /// The plan of `config` (`None`: the follow is off).
    pub(crate) fn new(config: &HarmonicsAnalysisConfig) -> Option<Self> {
        let f = config.drive_follows_volume?;
        let reach = reach_of(&f);
        let mut ranges = own_ranges(config, reach);
        // One offset for the stage; a transformer core stops at the stage's
        // clipping edge (pinned from the whole config when this is part of
        // one, so a series layer or a trace keeps it).
        let top = cap_top(config, f.stage_cap_db);
        if let Some(top) = top {
            for (i, r) in ranges.iter_mut().enumerate() {
                if follows_volume(config, i) && capped(config, i) {
                    r.1 = r.1.min(top).max(r.0);
                }
            }
        }
        let start = f
            .volume_db
            .filter(|v| v.is_finite())
            .map_or(0.0, |v| f.offset_db(v))
            .clamp(reach.0, reach.1);
        let clips = config
            .layers
            .iter()
            .enumerate()
            .map(|(i, l)| match l {
                HarmonicsLayer::Chebyshev(c) => {
                    c.enabled
                        && c.amount > 0.0
                        && follows_volume(config, i)
                        && c.drive_db + ranges[i].1 > 1e-9
                }
                _ => false,
            })
            .collect();
        Some(Self {
            reference_db: f.reference_db,
            reach,
            ranges,
            top,
            start,
            clips,
        })
    }

    /// Whether layer `i` runs in a clip core the follow drives.
    pub(crate) fn clips(&self, i: usize) -> bool {
        self.clips.get(i).copied().unwrap_or(false)
    }

    /// The offset layer `i`'s core is built at: the top of its range for a
    /// clipping one, else where the stage starts.
    fn built(&self, i: usize) -> f64 {
        if self.clips(i) {
            self.top(i)
        } else {
            self.offset(i, self.start)
        }
    }

    /// The master offset `o` held within the reachable range.
    fn master(&self, o: f64) -> f64 {
        o.max(self.reach.0).min(self.reach.1)
    }

    /// The offset the layers after the volume run at for a master offset
    /// `o`, before their own ends: `o` within the reach (each layer clips
    /// past its own edge, so the stage goes on).
    fn applied(&self, o: f64) -> f64 {
        self.master(o)
    }

    /// Layer `i`'s offset at master offset `o`.
    pub(crate) fn offset(&self, i: usize, o: f64) -> f64 {
        let (lo, hi) = self.ranges.get(i).copied().unwrap_or((0.0, 0.0));
        o.max(lo).min(hi)
    }

    /// Whether master offset `o` has taken the stage to its clipping edge:
    /// the stage with the least headroom clips from here on (module docs,
    /// "The shared offset"). The edge is the layers' own headroom, so a
    /// volume whose own range ends below it has not reached it.
    fn at_limit(&self, o: f64) -> bool {
        self.top.is_some_and(|top| o >= top - 1e-9)
    }

    /// The top of layer `i`'s range.
    fn top(&self, i: usize) -> f64 {
        self.ranges.get(i).map_or(0.0, |r| r.1)
    }

    /// `config` with the follow off and every Chebyshev layer's drive moved
    /// to master offset `o` (sag/bias layers kept as configured with
    /// `dynamic_fixed`).
    fn shifted(
        &self,
        config: &HarmonicsAnalysisConfig,
        o: f64,
        dynamic_fixed: bool,
    ) -> HarmonicsAnalysisConfig {
        let mut c = config.clone();
        c.drive_follows_volume = None;
        for (i, layer) in c.layers.iter_mut().enumerate() {
            if let HarmonicsLayer::Chebyshev(l) = layer
                && !(dynamic_fixed && l.is_dynamic())
            {
                l.drive_db = shifted_drive(l.drive_db, self.offset(i, o));
            }
        }
        c
    }

    /// The offsets the bound is certified at: the layers' range ends, 0 and
    /// every [`GRID_STEP_DB`] between the lowest and the highest end.
    fn grid(&self, config: &HarmonicsAnalysisConfig) -> Vec<f64> {
        let active: Vec<(f64, f64)> = config
            .layers
            .iter()
            .zip(&self.ranges)
            .filter(|(l, _)| l.enabled())
            .map(|(_, &r)| r)
            .collect();
        let lo = active.iter().map(|r| r.0).fold(0.0, f64::min);
        let hi = active.iter().map(|r| r.1).fold(0.0, f64::max);
        let mut points = vec![0.0, lo, hi];
        for r in &active {
            points.push(r.0);
            points.push(r.1);
        }
        // Where each Chebyshev layer's renormalisation peaks (its terms are
        // largest there, between any grid points).
        for (i, layer) in config.layers.iter().enumerate() {
            if let HarmonicsLayer::Chebyshev(l) = layer
                && l.enabled
            {
                let (_, at) = self.fundamental_span(i, l);
                points.push(lin_to_db(at) - l.drive_db);
            }
        }
        let steps = ((hi - lo) / GRID_STEP_DB).floor() as usize;
        points.extend((1..=steps).map(|k| lo + k as f64 * GRID_STEP_DB));
        points.sort_by(f64::total_cmp);
        points.dedup_by(|a, b| (*a - *b).abs() < 1e-9);
        points
    }

    /// The drives Chebyshev layer `i` (`l`) can reach, dB.
    fn drive_span(&self, i: usize, l: &ChebyshevLayer) -> (f64, f64) {
        let (lo, hi) = self.ranges.get(i).copied().unwrap_or((0.0, 0.0));
        (shifted_drive(l.drive_db, lo), shifted_drive(l.drive_db, hi))
    }

    /// The smallest `|g|` of layer `i` (`l`) over the drives it can reach
    /// and the drive where it is (linear), [`min_fundamental`].
    fn fundamental_span(&self, i: usize, l: &ChebyshevLayer) -> (f64, f64) {
        let (lo, hi) = self.drive_span(i, l);
        min_fundamental(
            &fundamental_poly(&signed_levels(l)),
            db_to_lin(lo),
            db_to_lin(hi),
        )
    }
}

/// A Chebyshev layer's signed levels at drive 0 and amount 1.
fn signed_levels(l: &ChebyshevLayer) -> [f64; HARMONICS_ORDERS] {
    let mut raw = [0.0; HARMONICS_ORDERS];
    for (r, (level, sign)) in raw
        .iter_mut()
        .zip(l.levels_db.iter().zip(l.effective_signs()))
    {
        if let Some(db) = *level {
            *r = sign.factor() * db_to_lin(db);
        }
    }
    raw
}

/// `C(2m + 1, m)`: the fundamental of `cos^(2m+1)` is `C(2m + 1, m) / 4^m`.
const ODD_FUNDAMENTAL: [f64; 5] = [1.0, 3.0, 10.0, 35.0, 126.0];

/// The normalised fundamental `g(d) = H1(d) / d` of a curve with signed
/// levels `raw` (drive 0, amount 1) at drive `d` (linear), as a polynomial
/// in `s = d²`, `g = Σ c_m s^m` (`g(1) = 1`). [`layer_amplitudes`] divides
/// the curve's harmonics by `d g(d)`, so its roots are where the levels
/// cancel the fundamental.
fn fundamental_poly(raw: &[f64; HARMONICS_ORDERS]) -> [f64; 5] {
    let t = super::chebyshev_power_forms();
    let mut p = [0.0; LEN];
    p[1] = 1.0;
    for (i, &a) in raw.iter().enumerate() {
        for (pm, tm) in p.iter_mut().zip(&t[i + 2]).skip(1) {
            *pm += a * tm;
        }
    }
    std::array::from_fn(|m| p[2 * m + 1] * ODD_FUNDAMENTAL[m] / f64::powi(4.0, m as i32))
}

/// `Σ c_i s^i`.
fn horner(c: &[f64], s: f64) -> f64 {
    c.iter().rev().fold(0.0, |acc, &v| acc * s + v)
}

/// The real roots of `a s² + b s + c` (numerically stable form).
fn quadratic_roots(a: f64, b: f64, c: f64) -> [Option<f64>; 2] {
    if a == 0.0 {
        return [(b != 0.0).then(|| -c / b), None];
    }
    let disc = b * b - 4.0 * a * c;
    if disc < 0.0 {
        return [None, None];
    }
    let q = -0.5 * (b + b.signum() * disc.sqrt());
    if q == 0.0 {
        return [Some(0.0), None];
    }
    [Some(q / a), Some(c / q)]
}

/// The smallest `|g|` ([`fundamental_poly`] `c`) over the drives
/// `d_lo..=d_hi` (linear, `0 < d_lo <= d_hi`) and the drive where it is; 0
/// where `g` crosses zero there. Exact (no grid): `g` is monotone between
/// its critical points, the roots of the cubic `g'` (one at most in each
/// piece where the quadratic `g''` keeps its sign, found by bisection), so
/// its extremes are at those and the ends.
fn min_fundamental(c: &[f64; 5], d_lo: f64, d_hi: f64) -> (f64, f64) {
    let (lo, hi) = (d_lo * d_lo, d_hi * d_hi);
    let d1 = [c[1], 2.0 * c[2], 3.0 * c[3], 4.0 * c[4]];
    let mut cuts = vec![lo, hi];
    cuts.extend(
        quadratic_roots(3.0 * d1[3], 2.0 * d1[2], d1[1])
            .into_iter()
            .flatten()
            .filter(|&s| s > lo && s < hi),
    );
    cuts.sort_by(f64::total_cmp);
    let mut points = cuts.clone();
    for w in cuts.windows(2) {
        if let Some(s) = bisect(&d1, w[0], w[1]) {
            points.push(s);
        }
    }
    points.sort_by(f64::total_cmp);
    let vals: Vec<(f64, f64)> = points.iter().map(|&s| (s, horner(c, s))).collect();
    if vals.iter().any(|v| !v.1.is_finite()) {
        return (0.0, d_hi);
    }
    // A sign change: where `g` crosses zero.
    for w in vals.windows(2) {
        if w[0].1 == 0.0 {
            return (0.0, w[0].0.sqrt());
        }
        if let Some(s) = bisect(c, w[0].0, w[1].0) {
            return (0.0, s.sqrt());
        }
    }
    let (s, g) = vals
        .iter()
        .copied()
        .min_by(|x, y| x.1.abs().total_cmp(&y.1.abs()))
        .unwrap_or((hi, 1.0));
    (g.abs(), s.sqrt())
}

/// The root of the polynomial `p` between `a` and `b` where it changes sign
/// there (`None`: it does not, or is 0 at an end).
fn bisect(p: &[f64], mut a: f64, mut b: f64) -> Option<f64> {
    let (mut fa, fb) = (horner(p, a), horner(p, b));
    let sign = fa * fb;
    if sign.is_nan() || sign >= 0.0 {
        return None;
    }
    for _ in 0..200 {
        let m = 0.5 * (a + b);
        if m <= a || m >= b {
            break;
        }
        let fm = horner(p, m);
        if (fm < 0.0) == (fa < 0.0) {
            (a, fa) = (m, fm);
        } else {
            b = m;
        }
    }
    Some(0.5 * (a + b))
}

/// Every enabled Chebyshev layer of `config` at every drive the follow can
/// take it to (`plan`): refused where its levels cancel the fundamental
/// there (module docs).
fn check_reach(config: &HarmonicsAnalysisConfig, plan: &Plan) -> Result<(), String> {
    for (i, layer) in config.layers.iter().enumerate() {
        let HarmonicsLayer::Chebyshev(l) = layer else {
            continue;
        };
        if !l.enabled || l.clips() || plan.clips(i) {
            // A clipping layer's curve is never renormalised.
            continue;
        }
        let (min, at) = plan.fundamental_span(i, l);
        // A margin over the build's own check, for rounding.
        if min.is_nan() || min < 1.01 * MIN_DRIVEN_FUNDAMENTAL {
            let d = lin_to_db(at);
            return Err(format!(
                "drive_follows_volume: layer {i}: its levels cancel the fundamental at drive \
                 {d:.2} dB, which the volume reaches ({:+.1} dB from the reference)",
                d - l.drive_db
            ));
        }
    }
    Ok(())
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
/// re-expanded at the drive now ([`crate::harmonics_layer::TermsRamp`]).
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
    pub(crate) plan: Plan,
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

/// Layer `i`'s drive in `config` (0 if it is not a Chebyshev layer).
fn run_drive(config: &HarmonicsAnalysisConfig, i: usize) -> f64 {
    match config.layers.get(i) {
        Some(HarmonicsLayer::Chebyshev(l)) => l.drive_db,
        _ => 0.0,
    }
}

/// The direct gain of a bank with amplitudes `total`, `1 + Σ_odd a_k T_k'(0)`
/// (as [`Harmonics::try_analysis`] sums it).
fn direct_gain(total: &[f64; HARMONICS_ORDERS]) -> f64 {
    let mut all = [0.0; LEN];
    all[2..].copy_from_slice(total);
    1.0 + (3..LEN)
        .step_by(2)
        .map(|k| all[k] * T_SLOPE_0[k])
        .sum::<f64>()
}

/// Layer `i`'s small-signal gain as configured (alone, the follow off):
/// `1 +` its share of the stage's.
fn reference_linear(
    config: &HarmonicsAnalysisConfig,
    i: usize,
    rate: f64,
) -> Result<f64, HarmonicsError> {
    let mut alone = config.clone();
    alone.drive_follows_volume = None;
    for (j, l) in alone.layers.iter_mut().enumerate() {
        if j != i {
            match l {
                HarmonicsLayer::Chebyshev(l) => l.enabled = false,
                HarmonicsLayer::Flux(l) => l.enabled = false,
                HarmonicsLayer::Hysteresis(l) => l.enabled = false,
                HarmonicsLayer::RectifiedSet(l) => l.enabled = false,
            }
        }
    }
    Ok(
        Harmonics::try_single_layer_scaled(&alone, rate, 1, &[], &[], true, None)?
            .small_signal_gain(),
    )
}

/// Ramp `r` to `to` over `n` samples, or hold it there.
fn set(r: &mut FollowRamp, to: [f64; 3], n: usize, settle: bool) {
    if settle {
        *r = FollowRamp::at(to);
    } else {
        r.toward(to, n);
    }
}

/// The highest order of `raw`'s parity at or above `k` with a level: an
/// order a lower drive can move a term into (its re-expansion reaches every
/// lower order of the same parity).
fn reachable(levels: &[Option<f64>; HARMONICS_ORDERS], k: usize) -> bool {
    (k..=super::DEG)
        .step_by(2)
        .any(|m| levels.get(m - 2).is_some_and(Option::is_some))
}

/// A sag/bias layer's terms for the follow (held at zero until set): every
/// order a drive can reach with a tilt filter gets one at unit gain.
fn dynamic_terms(l: &ChebyshevLayer, rate: f64) -> TermsRamp {
    let mut filters = [None; LEN];
    let mut top = 1;
    for (k, f) in filters.iter_mut().enumerate().skip(2) {
        if !reachable(&l.levels_db, k) {
            continue;
        }
        *f = l
            .tilt
            .as_ref()
            .and_then(|t| TiltFilter::new(&t.order_shelves(k), k, rate));
        if f.is_none() {
            top = k;
        }
    }
    TermsRamp::new(filters, top)
}

/// The grid bounds already certified, by config (without the volume it is
/// built at) and rate.
static GRID: Mutex<Lru<(String, u64), f64>> = Mutex::new(Lru::new(GRID_ENTRIES));

/// Empty the grid bounds (with the readout caches).
pub(crate) fn clear_cache() {
    GRID.lock().unwrap_or_else(|e| e.into_inner()).clear();
}

impl Harmonics {
    /// Build the single-layer stage with drive following the volume
    /// (module docs).
    pub(super) fn try_follow(
        config: &HarmonicsAnalysisConfig,
        output_rate: f64,
        channels: usize,
    ) -> Result<Self, HarmonicsError> {
        let Some(mut plan) = Plan::new(config) else {
            return Self::try_single_layer_scaled(
                config,
                output_rate,
                channels,
                &[],
                &[],
                true,
                None,
            );
        };
        check_reach(config, &plan).map_err(HarmonicsError::InvalidLevel)?;
        // The layers as they run: static Chebyshev layers at the start (the
        // bank's terms are set from the follow below), sag/bias and flux
        // layers as configured (a sag/bias layer's terms are set from the
        // follow below), tape layers at the top of their range (untouched by
        // the follow unless the volume position puts one after the control).
        let mut run = plan.shifted(config, plan.start, true);
        // A layer the volume takes past its edge: its clip core at the top
        // of its range, the follow's gain on its drive.
        for (i, layer) in run.layers.iter_mut().enumerate() {
            if let (HarmonicsLayer::Chebyshev(l), Some(HarmonicsLayer::Chebyshev(c))) =
                (layer, config.layers.get(i))
                && plan.clips(i)
            {
                l.drive_db = shifted_drive(c.drive_db, plan.top(i));
            }
        }
        let scales: Vec<f64> = config
            .layers
            .iter()
            .enumerate()
            .map(|(i, l)| match l {
                HarmonicsLayer::Hysteresis(_) => db_to_lin(plan.top(i)),
                _ => 1.0,
            })
            .collect();
        // Load-following layers at the reference's direct gain.
        let mut held = vec![Held::default(); config.layers.len()];
        for (i, l) in config.layers.iter().enumerate() {
            if let HarmonicsLayer::Chebyshev(l) = l
                && l.enabled
                && follows_load(l, config)
            {
                let a = super::layer_amplitudes(l)?;
                held[i].linear = Some(direct_gain(&a));
            }
        }
        // A clipping layer at the reference's small-signal gain: the volume
        // in front of it and its inverse after, as a stage driven harder and
        // turned down again (`ClipCore::hold_linear`).
        for (i, h) in held.iter_mut().enumerate() {
            if plan.clips(i) {
                h.linear = Some(reference_linear(config, i, output_rate)?);
                h.clip_gain = Some((1.0, 1.0));
            }
        }
        let mut stage =
            Self::try_single_layer_scaled(&run, output_rate, channels, &scales, &held, true, None)?;
        // A tape layer's top where its loop still integrates stably.
        let mut top_scales = scales;
        for group in &stage.groups {
            if let LayerGroup::Hysteresis(g) = group {
                for (core, &i) in g.cores.iter().zip(&g.indices) {
                    top_scales[i] = core.drive_scale;
                    if let Some(r) = plan.ranges.get_mut(i) {
                        r.1 = r.1.min(lin_to_db(core.drive_scale)).max(r.0);
                    }
                }
            }
        }
        let mut follow = StageFollow {
            plan,
            rate: output_rate,
            target: 0.0,
            now: 0.0,
            ramp_from: 0.0,
            ramp_elapsed: SUB,
            primed: false,
            bank_layers: Vec::new(),
            linear: 1.0,
            dynamic: Vec::new(),
            load: Vec::new(),
            ramp: BankRamp {
                coef_v: [0.0; LEN],
                coef_d: [0.0; LEN],
                lin_v: 1.0,
                lin_d: 0.0,
                tilt_v: Vec::new(),
                tilt_d: Vec::new(),
            },
            tilt_w: Vec::new(),
        };
        follow.target = follow.plan.start;
        follow.now = follow.plan.start;
        stage.attach_bank(&mut follow, config, output_rate)?;
        // The small-signal gains held: the bank's and each sag/bias layer's
        // at the reference (its core is the configured one: `Λ` stays).
        let (_, total) = follow.bank_terms(0.0);
        follow.linear = direct_gain(&total);
        let mut lambda = 1.0;
        // Each load-following layer's core as it runs, for its bound between
        // the grid's points.
        let mut load_cores = Vec::new();
        for group in &mut stage.groups {
            let LayerGroup::Load(g) = group else {
                continue;
            };
            for (core, &i) in g.cores.iter_mut().zip(&g.indices) {
                let Some(HarmonicsLayer::Chebyshev(l)) = config.layers.get(i) else {
                    continue;
                };
                let start = run_drive(&run, i);
                core.attach_follow(l, dynamic_terms(l, core.rate()), start)?;
                if let Some(h) = held.get_mut(i) {
                    h.reach = Some(core.layer_reach());
                }
                follow.load.push((i, l.drive_db));
                load_cores.push((i, core.clone()));
            }
            g.gains = vec![FollowRamp::default(); g.cores.len()];
        }
        for group in &mut stage.groups {
            let LayerGroup::Dynamic(g) = group else {
                continue;
            };
            let mut terms = Vec::with_capacity(g.cores.len());
            for (core, &i) in g.cores.iter().zip(&g.indices) {
                let Some(HarmonicsLayer::Chebyshev(l)) = config.layers.get(i) else {
                    continue;
                };
                lambda += core.small_signal() - 1.0;
                // The grid's layers hold this reach at every drive.
                if let Some(h) = held.get_mut(i) {
                    h.reach = Some(core.bias_reach());
                }
                let dl = DynamicLayer {
                    index: i,
                    raw: signed_levels(l),
                    drive_db: l.drive_db,
                    amount: l.amount,
                };
                terms.push(dynamic_terms(l, output_rate));
                follow.dynamic.push(dl);
            }
            g.terms = terms;
        }
        let plan = &follow.plan;
        let spans = || -> Result<Vec<(usize, LoadSpan)>, HarmonicsError> {
            let mut spans = Vec::with_capacity(load_cores.len());
            for (i, core) in &load_cores {
                let Some(HarmonicsLayer::Chebyshev(l)) = config.layers.get(*i) else {
                    continue;
                };
                let d_max = db_to_lin(plan.drive_span(*i, l).1);
                let mut span = LoadSpan::new(core, l, *i, core.layer_reach(), d_max)?;
                span.cover_drive_span(plan.drive_span(*i, l))
                    .ok_or_else(|| {
                        HarmonicsError::InvalidLevel(format!(
                            "layer {i}: its levels cancel the fundamental in the reachable drives"
                        ))
                    })?;
                spans.push((*i, span));
            }
            Ok(spans)
        };
        let bound = grid_bound(
            config,
            plan,
            output_rate,
            &top_scales,
            &held,
            follow.linear,
            lambda,
            spans,
        )?;
        for group in &mut stage.groups {
            let n = group.len();
            match group {
                LayerGroup::Flux(g) => g.gains = vec![FollowRamp::default(); n],
                LayerGroup::Hysteresis(g) => g.gains = vec![FollowRamp::default(); n],
                LayerGroup::Clip(g) => g.gains = vec![FollowRamp::at([1.0, 1.0, 0.0]); n],
                LayerGroup::Dynamic(_) | LayerGroup::Load(_) => {}
            }
        }
        stage.bound = bound;
        let start = follow.now;
        stage.settle_follow(&mut follow, start);
        stage.follow = Some(Box::new(follow));
        if stage.resamples_load() {
            let half = stage.delay.as_ref().map_or(0, |d| d.len() / 2);
            stage.align_follow(half, half);
        }
        Ok(stage)
    }

    /// The bank's layers for the follow: every tilted order a drive can
    /// reach gets a filtered term at unit weight (weighted after its
    /// filter).
    fn attach_bank(
        &mut self,
        follow: &mut StageFollow,
        config: &HarmonicsAnalysisConfig,
        rate: f64,
    ) -> Result<(), HarmonicsError> {
        let mut terms: Vec<TiltTerm> = Vec::new();
        let mut top = 1;
        for (index, layer) in config.layers.iter().enumerate() {
            let HarmonicsLayer::Chebyshev(l) = layer else {
                continue;
            };
            if !l.enabled
                || l.amount <= 0.0
                || !super::in_bank(l, config)
                || follow.plan.clips(index)
            {
                continue;
            }
            super::check_chebyshev(l).map_err(HarmonicsError::InvalidLevel)?;
            let raw = signed_levels(l);
            let mut slot = [None; HARMONICS_ORDERS];
            for (i, s) in slot.iter_mut().enumerate() {
                let k = i + 2;
                if !reachable(&l.levels_db, k) {
                    continue;
                }
                let filter = l
                    .tilt
                    .as_ref()
                    .and_then(|t| TiltFilter::new(&t.order_shelves(k), k, rate));
                match filter {
                    None => top = top.max(k),
                    Some(f) => {
                        *s = Some(match terms.iter().position(|t| t.k == k && t.filter == f) {
                            Some(p) => p,
                            None => {
                                terms.push(TiltTerm {
                                    k,
                                    filter: f,
                                    weight: 0.0,
                                });
                                terms.len() - 1
                            }
                        });
                    }
                }
            }
            follow.bank_layers.push(BankLayer {
                index,
                raw,
                drive_db: l.drive_db,
                amount: l.amount,
                slot,
                last: [0.0; HARMONICS_ORDERS],
            });
        }
        let bank = &mut self.bank;
        bank.top = top;
        bank.tilt_top = terms.iter().map(|t| t.k).max().unwrap_or(1);
        bank.tilt_state = vec![TiltState::default(); self.channels * terms.len()];
        follow.tilt_w = vec![0.0; terms.len()];
        follow.ramp.tilt_v = vec![0.0; terms.len()];
        follow.ramp.tilt_d = vec![0.0; terms.len()];
        bank.tilt = terms;
        Ok(())
    }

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
        trim: crate::harmonics_volume::MatchTrim,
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
            .and_then(crate::harmonics_circuit::CircuitStage::drive_offset_db)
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

/// The largest certified bound of the stage at the grid of offsets and, for
/// its load-following layers, over every interval between them (module docs,
/// "Bound"); `top_scales` the tape layers' top scales (1 elsewhere),
/// `linear` the bank's direct gain and `lambda` the supply's `Λ`, both held
/// at the reference's, `spans` the load-following layers' spans (built only
/// when the bound is not cached).
#[allow(clippy::too_many_arguments)]
fn grid_bound(
    config: &HarmonicsAnalysisConfig,
    plan: &Plan,
    rate: f64,
    top_scales: &[f64],
    held: &[Held],
    linear: f64,
    lambda: f64,
    spans: impl FnOnce() -> Result<Vec<(usize, LoadSpan)>, HarmonicsError>,
) -> Result<f64, HarmonicsError> {
    let mut base = config.clone();
    base.system = None;
    if let Some(f) = &mut base.drive_follows_volume {
        f.volume_db = None;
    }
    let key = (format!("{base:?}"), rate.to_bits());
    if let Some(b) = GRID
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_mut(&key)
        .map(|b| *b)
    {
        return Ok(b);
    }
    let spans = spans()?;
    // Each load-following layer's drive at master offset `o`.
    let drive = |i: usize, o: f64| match config.layers.get(i) {
        Some(HarmonicsLayer::Chebyshev(l)) => shifted_drive(l.drive_db, plan.offset(i, o)),
        _ => 0.0,
    };
    let mut points = plan.grid(config);
    // The knee of each load-following layer's range, `d = 1/‖g‖₁` (its terms
    // turn there; rate dependent).
    for (i, span) in &spans {
        if let Some(HarmonicsLayer::Chebyshev(l)) = config.layers.get(*i) {
            let o = -lin_to_db(span.l1()) - l.drive_db;
            let (lo, hi) = plan.ranges.get(*i).copied().unwrap_or((0.0, 0.0));
            if o > lo && o < hi {
                points.push(o);
            }
        }
    }
    points.sort_by(f64::total_cmp);
    points.dedup_by(|a, b| (*a - *b).abs() < 1e-9);
    let mut bound: f64 = 0.0;
    // At each point, the stage's bound without its load-following layers'
    // residuals.
    let mut rest_at = Vec::with_capacity(points.len());
    for (j, &o) in points.iter().enumerate() {
        // Up to the next point (`bound_at`).
        let next = points.get(j + 1).copied().unwrap_or(o);
        let mut at = plan.shifted(config, o, false);
        // A clipping layer's core is the one built at its top, its gain
        // below 1 in front and its inverse after: its bound holds at every
        // offset (`ClipCore::hold_linear` with the held direct gain).
        for (i, layer) in at.layers.iter_mut().enumerate() {
            if let (HarmonicsLayer::Chebyshev(l), Some(HarmonicsLayer::Chebyshev(c))) =
                (layer, config.layers.get(i))
                && plan.clips(i)
            {
                l.drive_db = shifted_drive(c.drive_db, plan.top(i));
            }
        }
        let scales: Vec<f64> = config
            .layers
            .iter()
            .enumerate()
            .map(|(i, l)| match l {
                HarmonicsLayer::Flux(_) => db_to_lin(plan.offset(i, o)),
                HarmonicsLayer::Hysteresis(_) => top_scales.get(i).copied().unwrap_or(1.0),
                HarmonicsLayer::Chebyshev(_) | HarmonicsLayer::RectifiedSet(_) => 1.0,
            })
            .collect();
        // The supply there, `Λ` (module docs, "Bound"; the sag compresses
        // the curves, never the direct gain, so its lowest drive is 1).
        let (mut lambda_o, d_min) = (1.0, 1.0_f64);
        for l in at.active_layers() {
            // (A clipping layer runs on its own rail, its direct gain held.)
            if let HarmonicsLayer::Chebyshev(l) = l
                && l.is_dynamic()
                && !follows_load(l, &at)
                && !(l.amount > 0.0 && l.drive_db > 0.0)
            {
                let a = super::layer_amplitudes(l).map_err(|e| follow_error(o, e))?;
                lambda_o += direct_gain(&a) - 1.0;
            }
        }
        let gap = lambda - lambda_o;
        let mid = 0.5 * (1.0 + d_min);
        // Each clipping layer bounded at the gain it plays at here.
        let held_o: Vec<Held> = held
            .iter()
            .enumerate()
            .map(|(i, h)| Held {
                clip_gain: h.clip_gain.map(|_| {
                    (
                        db_to_lin(plan.offset(i, o) - plan.top(i)),
                        db_to_lin(plan.offset(i, next) - plan.top(i)),
                    )
                }),
                ..*h
            })
            .collect();
        let stage = Harmonics::try_single_layer_scaled(
            &at,
            rate,
            1,
            &scales,
            &held_o,
            false,
            Some(linear + mid * gap),
        )
        .map_err(|e| follow_error(o, e))?;
        // The sag's share of the gap, with room for rounding.
        let rest = gap.abs() * (0.5 * (1.0 - d_min) + 1e-12);
        bound = bound.max(stage.bound + rest);
        let loads: f64 = stage
            .groups
            .iter()
            .filter(|g| matches!(g, LayerGroup::Load(_)))
            .flat_map(LayerGroup::splits)
            .map(|s| match s {
                // (A load-following layer's split is fixed.)
                Split::Fixed { residual, .. } => residual,
                Split::Between { .. } => 0.0,
            })
            .sum();
        rest_at.push(stage.bound + rest - loads);
    }
    // Between two points every load-following layer held at any drive in
    // between, by its span's bound (the rest of the stage as at the points).
    if !spans.is_empty() {
        for (w, r) in points.windows(2).zip(rest_at.windows(2)) {
            let mut loads = 0.0;
            for (i, span) in &spans {
                loads += span
                    .residual(drive(*i, w[0]), drive(*i, w[1]))
                    .ok_or_else(|| {
                        follow_error(
                            w[0],
                            HarmonicsError::InvalidLevel(format!(
                                "layer {i}: its levels cancel the fundamental"
                            )),
                        )
                    })?;
            }
            bound = bound.max(r[0].max(r[1]) + loads * (1.0 + 1e-9));
        }
    }
    GRID.lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(key, || bound);
    Ok(bound)
}

/// A build error at offset `o`, saying where.
fn follow_error(o: f64, e: HarmonicsError) -> HarmonicsError {
    let at = format!("drive_follows_volume: at {o:+.1} dB from the reference: ");
    match e {
        HarmonicsError::InvalidLevel(m) => HarmonicsError::InvalidLevel(format!("{at}{m}")),
        HarmonicsError::Dynamics(i, m) => HarmonicsError::Dynamics(i, format!("{at}{m}")),
        HarmonicsError::Series(i, m) => HarmonicsError::Series(i, format!("{at}{m}")),
        other => other,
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

/// The drives other than its own that the follow of `config` (when on)
/// takes Chebyshev layer `i` to and a build there must pass: its range's
/// ends and where its renormalisation peaks (`validate_load_layers` builds
/// a load-following layer at each). Off the audio thread.
pub(crate) fn checked_drives(config: &HarmonicsAnalysisConfig, i: usize) -> Vec<f64> {
    let (Some(plan), Some(HarmonicsLayer::Chebyshev(l))) =
        (Plan::new(config), config.layers.get(i))
    else {
        return Vec::new();
    };
    let (lo, hi) = plan.drive_span(i, l);
    let (_, at) = plan.fundamental_span(i, l);
    let mut d = vec![lo, hi.min(0.0), lin_to_db(at)];
    // Past the edge a clip core runs it (built and checked with the stage).
    d.retain(|d| d.is_finite() && *d != l.drive_db && *d <= 0.0);
    d.sort_by(f64::total_cmp);
    d.dedup_by(|a, b| (*a - *b).abs() < 1e-9);
    d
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
#[path = "harmonics_follow_tests.rs"]
mod tests;
