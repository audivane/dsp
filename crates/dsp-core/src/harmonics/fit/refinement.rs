//! Joint refinement against the playback renderer and graph certificate.

use super::{
    FIT_RATE_HZ, MID_HZ, db, display_error,
    measure::{Bench, MeasuredTone},
};
use crate::{harmonics::wiring::FitWiring, math::db::db_to_lin};
use audivane_protocol::{ChebyshevLayer, HarmonicsApproximation, HarmonicsLayer};

type Corrections = [f64; 4];

pub(super) fn objective(
    bench: &mut Bench<'_>,
    wiring: &FitWiring<'_>,
    fit: &HarmonicsApproximation,
    rows: &[MeasuredTone],
    include: impl Fn(&MeasuredTone) -> bool,
) -> Result<(f64, Corrections), String> {
    let mut stage = wiring
        .approximation(fit, FIT_RATE_HZ)
        .map_err(display_error)?;
    let mut score = 0.0;
    let mut corrections = [0.0; 4];
    let mut weights = [0.0; 4];
    let mut gain_offset = None;
    for row in rows.iter().filter(|row| include(row)) {
        let model = bench.training_tone(&mut stage, row.hz, row.level_db)?.tone;
        let reference = row.tone;
        let midband = row.hz == MID_HZ;
        let anchor = if midband { 6.0 } else { 1.0 };
        if midband {
            let gain_error = reference.gain_db - model.gain_db;
            let offset = *gain_offset.get_or_insert(gain_error);
            score += 8.0 * (gain_error - offset).powi(2);
        }
        score += anchor * (reference.thd_db.max(-95.0) - model.thd_db.max(-95.0)).powi(2) / 36.0;
        for (i, (&want, got)) in reference.harmonics[..4]
            .iter()
            .zip(model.harmonics)
            .enumerate()
        {
            let a = want.norm();
            let b = got.norm();
            let weight = (a / 0.001).sqrt().clamp(0.03, 2.0) * anchor;
            let delta = db(a).max(-95.0) - db(b).max(-95.0);
            let phase = (got * want.conj()).arg();
            score += weight * ((delta / 4.0).powi(2) + 6.0 * (1.0 - phase.cos()));
            if midband
                && (audivane_protocol::HARMONICS_FIT_VOLUME_RANGE_DB..=0.0).contains(&row.level_db)
            {
                corrections[i] += weight * delta.clamp(-10.0, 10.0);
                weights[i] += weight;
            }
        }
    }
    for (delta, weight) in corrections.iter_mut().zip(weights) {
        *delta /= weight.max(1e-6);
    }
    Ok((score, corrections))
}

fn curve(fit: &mut HarmonicsApproximation) -> &mut ChebyshevLayer {
    let HarmonicsLayer::Chebyshev(curve) = &mut fit.layers[0] else {
        unreachable!()
    };
    curve
}

fn calibrate(
    bench: &mut Bench<'_>,
    wiring: &FitWiring<'_>,
    fit: &mut HarmonicsApproximation,
    reference: &MeasuredTone,
    polarity: f64,
) -> Result<(), String> {
    fit.circuit_fit.as_mut().unwrap().gain = polarity;
    let mut stage = wiring
        .approximation(fit, FIT_RATE_HZ)
        .map_err(display_error)?;
    let trial = bench
        .training_tone(&mut stage, reference.hz, reference.level_db)?
        .tone;
    fit.circuit_fit.as_mut().unwrap().gain =
        polarity * db_to_lin(reference.tone.gain_db - trial.gain_db);
    Ok(())
}

const BLOCKING: u8 = 1 << 0;
const CUTOFF: u8 = 1 << 1;
const SUPPLY: u8 = 1 << 2;
const CORE: u8 = 1 << 3;
const TILT: u8 = 1 << 4;

fn without(fit: &HarmonicsApproximation, mask: u8) -> HarmonicsApproximation {
    let mut trial = fit.clone();
    let curve = curve(&mut trial);
    if mask & BLOCKING != 0
        && let Some(clip) = &mut curve.clip
    {
        clip.blocking = None;
        clip.recovery_ms = None;
    }
    if mask & CUTOFF != 0
        && let Some(law) = &mut curve.load_law
    {
        law.primary_cutoff = None;
    }
    if mask & SUPPLY != 0 {
        curve.sag = None;
        curve.load_law = None;
        trial.pp_supply = None;
    }
    if mask & TILT != 0 {
        let HarmonicsLayer::Chebyshev(layer) = &mut trial.layers[0] else {
            unreachable!()
        };
        layer.tilt = None;
    }
    if mask & CORE != 0 {
        trial.layers.truncate(1);
    }

    trial
}

pub(super) fn refine_playback(
    bench: &mut Bench<'_>,
    wiring: &FitWiring<'_>,
    mut fit: HarmonicsApproximation,
    rows: &[MeasuredTone],
    polarity: f64,
    fit_knee: bool,
) -> Result<(HarmonicsApproximation, bool), String> {
    let anchor = rows
        .iter()
        .find(|row| row.hz == MID_HZ && row.level_db == -40.0)
        .unwrap();
    let sample = |row: &MeasuredTone| {
        row.hz == MID_HZ || ([40, 400, 10_000].contains(&row.hz) && row.level_db == 0.0)
    };
    let score = |bench: &mut Bench<'_>, fit: &HarmonicsApproximation| {
        objective(bench, wiring, fit, rows, sample)
    };
    calibrate(bench, wiring, &mut fit, anchor, polarity)?;
    let constrained = wiring.check_playback(&fit).is_err();
    if constrained {
        let mut admissible = Vec::new();
        // Try competing component subsets. Refit curve coefficients on each
        // subset before ranking, since missing dynamics change the harmonics.
        for mask in [
            BLOCKING,
            CUTOFF,
            BLOCKING | CUTOFF,
            SUPPLY,
            CORE,
            TILT,
            BLOCKING | CUTOFF | SUPPLY,
            BLOCKING | CUTOFF | SUPPLY | CORE | TILT,
        ] {
            bench.check_cancelled()?;
            let mut trial = without(&fit, mask);
            if trial.layers == fit.layers && trial.pp_supply == fit.pp_supply {
                continue;
            }
            if let Ok((_, correction)) = score(bench, &trial) {
                adjust_levels(curve(&mut trial), correction, 0.7);
                if calibrate(bench, wiring, &mut trial, anchor, polarity).is_ok()
                    && wiring.check_playback(&trial).is_ok()
                    && let Ok((cost, _)) = score(bench, &trial)
                {
                    admissible.push((cost, trial));
                }
            }
        }
        fit = admissible
            .into_iter()
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, fit)| fit)
            .ok_or("No fitted combination is within this graph's playback bounds.")?;
    }
    let (mut best, mut correction) = score(bench, &fit)?;
    // Move several terms together, then trade off curve drive and the
    // clipping knee on the same measured objective.
    for (gain, drive_delta, headroom) in [
        (0.7, 0.0, 1.0),
        (0.45, 0.6, 0.7),
        (0.45, -0.6, 1.4),
        (0.45, 0.0, 1.0),
        (0.35, 1.2, 1.0),
        (0.35, -1.2, 1.0),
    ] {
        bench.check_cancelled()?;
        let mut trial = fit.clone();
        let curve = curve(&mut trial);
        adjust_levels(curve, correction, gain);
        if fit_knee {
            curve.drive_db = (curve.drive_db + drive_delta).clamp(-40.0, 24.0);
        }
        if fit_knee && let Some(clip) = &mut curve.clip {
            clip.positive.headroom = (clip.positive.headroom * headroom).min(8.0);
            clip.negative.headroom = (clip.negative.headroom * headroom).min(8.0);
        }
        if let Ok((cost, next)) = score(bench, &trial)
            && cost < best
            && calibrate(bench, wiring, &mut trial, anchor, polarity).is_ok()
            && wiring.check_playback(&trial).is_ok()
        {
            (best, correction, fit) = (cost, next, trial);
        }
    }
    Ok((fit, constrained))
}

fn adjust_levels(curve: &mut ChebyshevLayer, correction: Corrections, fraction: f64) {
    for (level, delta) in curve.levels_db.iter_mut().zip(correction) {
        if let Some(level) = level {
            *level = (*level + fraction * delta).clamp(-120.0, -20.0);
        }
    }
}
