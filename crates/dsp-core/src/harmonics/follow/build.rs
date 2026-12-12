use super::plan::{Plan, check_reach, shifted_drive, signed_levels};
use super::{BankLayer, BankRamp, DynamicLayer, SUB, StageFollow};
use crate::harmonics::layer::dispatch::LayerGroup;
use crate::harmonics::layer::group::FollowRamp;
use crate::harmonics::layer::load::applies as follows_load;
use crate::harmonics::layer::load::span::LoadSpan;
use crate::harmonics::layer::terms_ramp::TermsRamp;
use crate::harmonics::layer::tilt::{TiltFilter, TiltState};
use crate::harmonics::layer::{Held, Split};
use crate::harmonics::readouts::sim::Lru;
use crate::harmonics::{
    DEG, Harmonics, HarmonicsAnalysisConfig, HarmonicsError, LEN, T_SLOPE_0, TiltTerm,
    check_chebyshev, in_bank, layer_amplitudes,
};
use crate::math::db::{db_to_lin, lin_to_db};
use audivane_protocol::{ChebyshevLayer, HARMONICS_ORDERS, HarmonicsLayer};
use std::sync::Mutex;

/// Most stages' grid bounds kept (by config and rate).
const GRID_ENTRIES: usize = 32;

/// Layer `i`'s drive in `config` (0 if it is not a Chebyshev layer).
fn run_drive(config: &HarmonicsAnalysisConfig, i: usize) -> f64 {
    match config.layers.get(i) {
        Some(HarmonicsLayer::Chebyshev(l)) => l.drive_db,
        _ => 0.0,
    }
}

/// The direct gain of a bank with amplitudes `total`, `1 + Σ_odd a_k T_k'(0)`
/// (as [`Harmonics::try_analysis`] sums it).
pub(super) fn direct_gain(total: &[f64; HARMONICS_ORDERS]) -> f64 {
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

/// The highest order of `raw`'s parity at or above `k` with a level: an
/// order a lower drive can move a term into (its re-expansion reaches every
/// lower order of the same parity).
fn reachable(levels: &[Option<f64>; HARMONICS_ORDERS], k: usize) -> bool {
    (k..=DEG)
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
pub(in crate::harmonics) fn clear_cache() {
    GRID.lock().unwrap_or_else(|e| e.into_inner()).clear();
}

impl Harmonics {
    /// Build the single-layer stage with drive following the volume
    /// (module docs).
    pub(in crate::harmonics) fn try_follow(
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
                let a = layer_amplitudes(l)?;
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
            if !l.enabled || l.amount <= 0.0 || !in_bank(l, config) || follow.plan.clips(index) {
                continue;
            }
            check_chebyshev(l).map_err(HarmonicsError::InvalidLevel)?;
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
                let a = layer_amplitudes(l).map_err(|e| follow_error(o, e))?;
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
