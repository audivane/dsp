use super::{GRID_STEP_DB, follows_volume, layer_range};
use crate::harmonics::{
    HarmonicsAnalysisConfig, LEN, MIN_DRIVEN_FUNDAMENTAL, chebyshev_power_forms,
};
use crate::math::db::{db_to_lin, lin_to_db};
use audivane_protocol::ipc::{VOLUME_MAX_DB, VOLUME_MIN_DB};
use audivane_protocol::{
    ChebyshevLayer, DriveFollow, HARMONICS_FOLLOW_MAX_DRIVE_DB, HARMONICS_MIN_DRIVE_DB,
    HARMONICS_ORDERS, HarmonicsLayer,
};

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
/// its own core (`crate::harmonics::layer::clip`) and goes on to the top of its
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
pub(super) fn core_top(config: &HarmonicsAnalysisConfig) -> Option<f64> {
    config.drive_follows_volume?;
    cap_top(config, None)
}

/// A Chebyshev drive moved by `offset`, held within the drive range.
pub(super) fn shifted_drive(drive_db: f64, offset: f64) -> f64 {
    if offset == 0.0 {
        // Held (a clipping layer keeps a drive above the follow's top).
        return drive_db;
    }
    (drive_db + offset).clamp(HARMONICS_MIN_DRIVE_DB, HARMONICS_FOLLOW_MAX_DRIVE_DB)
}

/// Where the follow can take each layer of a config.
#[derive(Clone, Debug)]
pub(super) struct Plan {
    pub(super) reference_db: f64,
    /// The offsets the master volume can reach (its range minus the
    /// reference).
    pub(super) reach: (f64, f64),
    /// Each config layer's offset range within `reach` (`lo <= 0 <= hi`):
    /// (0, 0) for a layer that holds its drive, its own floor and the
    /// stage's shared top otherwise.
    pub(super) ranges: Vec<(f64, f64)>,
    /// The top offset the layers after the volume share before the volume's
    /// reach (module docs, "The shared offset"); `None`: none follows.
    pub(super) top: Option<f64>,
    /// The offset the stage is built at.
    pub(super) start: f64,
    /// The layers the volume can take past their edge: each runs in a
    /// clip core built at the top of its range, the follow's gain on its
    /// drive (`crate::harmonics::layer::clip`).
    clips: Vec<bool>,
}

impl Plan {
    /// The plan of `config` (`None`: the follow is off).
    pub(super) fn new(config: &HarmonicsAnalysisConfig) -> Option<Self> {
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
    pub(super) fn clips(&self, i: usize) -> bool {
        self.clips.get(i).copied().unwrap_or(false)
    }

    /// The offset layer `i`'s core is built at: the top of its range for a
    /// clipping one, else where the stage starts.
    pub(super) fn built(&self, i: usize) -> f64 {
        if self.clips(i) {
            self.top(i)
        } else {
            self.offset(i, self.start)
        }
    }

    /// The master offset `o` held within the reachable range.
    pub(super) fn master(&self, o: f64) -> f64 {
        o.max(self.reach.0).min(self.reach.1)
    }

    /// The offset the layers after the volume run at for a master offset
    /// `o`, before their own ends: `o` within the reach (each layer clips
    /// past its own edge, so the stage goes on).
    pub(super) fn applied(&self, o: f64) -> f64 {
        self.master(o)
    }

    /// Layer `i`'s offset at master offset `o`.
    pub(super) fn offset(&self, i: usize, o: f64) -> f64 {
        let (lo, hi) = self.ranges.get(i).copied().unwrap_or((0.0, 0.0));
        o.max(lo).min(hi)
    }

    /// Whether master offset `o` has taken the stage to its clipping edge:
    /// the stage with the least headroom clips from here on (module docs,
    /// "The shared offset"). The edge is the layers' own headroom, so a
    /// volume whose own range ends below it has not reached it.
    pub(super) fn at_limit(&self, o: f64) -> bool {
        self.top.is_some_and(|top| o >= top - 1e-9)
    }

    /// The top of layer `i`'s range.
    pub(super) fn top(&self, i: usize) -> f64 {
        self.ranges.get(i).map_or(0.0, |r| r.1)
    }

    /// `config` with the follow off and every Chebyshev layer's drive moved
    /// to master offset `o` (sag/bias layers kept as configured with
    /// `dynamic_fixed`).
    pub(super) fn shifted(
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
    pub(super) fn grid(&self, config: &HarmonicsAnalysisConfig) -> Vec<f64> {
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
    pub(super) fn drive_span(&self, i: usize, l: &ChebyshevLayer) -> (f64, f64) {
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
pub(super) fn signed_levels(l: &ChebyshevLayer) -> [f64; HARMONICS_ORDERS] {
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
/// in `s = d²`, `g = Σ c_m s^m` (`g(1) = 1`). [`crate::harmonics::layer_amplitudes`] divides
/// the curve's harmonics by `d g(d)`, so its roots are where the levels
/// cancel the fundamental.
pub(super) fn fundamental_poly(raw: &[f64; HARMONICS_ORDERS]) -> [f64; 5] {
    let t = chebyshev_power_forms();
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
pub(super) fn horner(c: &[f64], s: f64) -> f64 {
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
pub(super) fn min_fundamental(c: &[f64; 5], d_lo: f64, d_hi: f64) -> (f64, f64) {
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
pub(super) fn check_reach(config: &HarmonicsAnalysisConfig, plan: &Plan) -> Result<(), String> {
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

/// The drives other than its own that the follow of `config` (when on)
/// takes Chebyshev layer `i` to and a build there must pass: its range's
/// ends and where its renormalisation peaks (`validate_load_layers` builds
/// a load-following layer at each). Off the audio thread.
pub(in crate::harmonics) fn checked_drives(config: &HarmonicsAnalysisConfig, i: usize) -> Vec<f64> {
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
