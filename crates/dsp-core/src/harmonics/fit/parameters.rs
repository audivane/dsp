//! Fit the existing circuit approximation parameters against loaded measurements.

use super::measure::{Bench, MeasuredTone};
use super::{FIT_RATE_HZ, FitRecovery, MAX_ORDER, MID_HZ, db, display_error};
use crate::harmonics::math::{chebyshev_power_forms, poly_harmonics};
use crate::harmonics::output_stage::{Load, Response};
use crate::harmonics::wiring::FitWiring;
use crate::math::vector_fit::fit_basis;
use crate::{Complex64, math::db::db_to_lin};
use audivane_protocol::circuit::Coupling;
use audivane_protocol::flux_link::TransformerMagnetization;
use audivane_protocol::output_stage::{OUTPUT_MAX_SOURCE_OHM, OutputResonance};
use audivane_protocol::{
    ChebyshevLayer, CircuitModel, ClipDevice, FluxLayer, HARMONICS_ORDERS, HarmonicSign,
    HarmonicsApproximation, HarmonicsClip, HarmonicsJackLevel, HarmonicsLayer, HarmonicsLoadLaw,
    HarmonicsOutputNetwork, HarmonicsSag, LoadRef, TransformerCore,
};
use std::f64::consts::TAU;

fn nominal_load(wiring: &FitWiring<'_>) -> f64 {
    match &wiring.circuit.model {
        CircuitModel::SeTriode(amp) => amp.transformer.nominal_ohm,
        CircuitModel::PpTriode(amp) => amp.transformer.nominal_ohm,
        CircuitModel::PpPentode(amp) => amp.transformer.nominal_ohm,
        _ => match &wiring.load {
            LoadRef::Resistor { ohm } => *ohm,
            load => Load::from_ref(load).map_or(8.0, |load| load.z(1000.0).norm()),
        },
    }
}

pub(super) fn source_resistance(wiring: &FitWiring<'_>, bench: &mut Bench) -> (f64, bool) {
    let output = &wiring.device.outputs[0];
    let max = if output.level == HarmonicsJackLevel::Line {
        1e6
    } else {
        OUTPUT_MAX_SOURCE_OHM
    };
    let nominal = nominal_load(wiring);
    let (r1, r2) = if output.level == HarmonicsJackLevel::Line {
        (
            (nominal * 0.5).clamp(50.0, 250_000.0),
            (nominal * 2.0).clamp(200.0, 1e6),
        )
    } else {
        ((nominal * 0.5).max(1.0), (nominal * 2.0).max(4.0))
    };
    let probe = |bench: &mut Bench, ohm| {
        bench.check_cancelled()?;
        let mut amp = wiring
            .reference(Some(LoadRef::Resistor { ohm }), FIT_RATE_HZ)
            .map_err(display_error)?;
        bench
            .tone(&mut amp, MID_HZ, -40.0)
            .map(|tone| tone.fundamental)
    };
    if let (Ok(v1), Ok(v2)) = (probe(bench, r1), probe(bench, r2)) {
        // Thevenin resistance from two complex loaded voltages at the
        // same drive. The linear fitted network can retain its real part.
        let z = (v2 - v1) / (v1 / r1 - v2 / r2);
        if z.re.is_finite() {
            return (z.re.clamp(0.0, max), !(0.0..=max).contains(&z.re));
        }
    }
    (output.impedance_ohm, true)
}

pub(super) fn fit_network(
    wiring: &FitWiring<'_>,
    reference: &[MeasuredTone],
    source_ohm: f64,
) -> Result<Option<HarmonicsOutputNetwork>, String> {
    if wiring.device.outputs[0].level == HarmonicsJackLevel::Line {
        return Ok(None);
    }
    let nominal_ohm = nominal_load(wiring).clamp(1.0, 1000.0);
    // An output transformer always has a low corner (its primary
    // inductance), even where the 20 Hz and up response cannot place it:
    // without one the realised network would pass DC.
    let keep_low = source_ohm > 0.0
        && matches!(
            wiring.circuit.model,
            CircuitModel::SeTriode(_) | CircuitModel::PpTriode(_) | CircuitModel::PpPentode(_)
        );
    let mut network = HarmonicsOutputNetwork {
        preset: None,
        nominal_ohm,
        low_hz: keep_low.then_some(1.0),
        feedback: None,
        high: None,
    };
    let mid = reference
        .iter()
        .find(|row| row.hz == MID_HZ)
        .unwrap()
        .tone
        .gain_db;
    let cost = |network: &HarmonicsOutputNetwork| {
        let stage = network.terminated(source_ohm, wiring.load.clone());
        let Ok(model) = Response::new(&stage) else {
            return f64::INFINITY;
        };
        let mid_predict = db(model.raw(f64::from(MID_HZ)).norm());
        reference
            .iter()
            .map(|row| {
                let error =
                    db(model.raw(f64::from(row.hz)).norm()) - mid_predict - row.tone.gain_db + mid;
                error * error
            })
            .sum::<f64>()
    };
    let max_q = network.terminated(source_ohm, wiring.load.clone()).max_q();
    let mut best = cost(&network);
    for round in 0..3 {
        let low = network.low_hz.unwrap_or(1.0);
        let trial_low: Vec<_> = if round == 0 {
            vec![
                None,
                Some(1.0),
                Some(2.0),
                Some(4.0),
                Some(8.0),
                Some(16.0),
                Some(32.0),
                Some(64.0),
                Some(128.0),
            ]
        } else {
            let delta = 0.3_f64.powi(round);
            [
                None,
                Some((low * (1.0 - delta)).max(1.0)),
                Some((low * (1.0 + delta)).min(200.0)),
            ]
            .to_vec()
        };
        if source_ohm > 0.0 {
            for candidate in trial_low
                .into_iter()
                .filter(|low| low.is_some() || !keep_low)
            {
                let trial = HarmonicsOutputNetwork {
                    low_hz: candidate,
                    ..network.clone()
                };
                let error = cost(&trial);
                if error < best {
                    (best, network) = (error, trial);
                }
            }
        }
        let hz = network.high.map_or(80_000.0, |high| high.hz);
        let frequencies = if round == 0 {
            vec![
                5_000.0, 8_000.0, 12_000.0, 20_000.0, 35_000.0, 55_000.0, 80_000.0, 125_000.0,
                250_000.0,
            ]
        } else {
            let delta = 0.4_f64.powi(round);
            [hz * (1.0 - delta), hz, hz * (1.0 + delta)]
                .into_iter()
                .map(|hz| hz.clamp(5_000.0, 500_000.0))
                .collect()
        };
        for hz in frequencies {
            for q in [0.3_f64, 0.45, 0.55, 0.65, 0.707, 0.85, 1.0, 1.4, 2.0] {
                let trial = HarmonicsOutputNetwork {
                    high: Some(OutputResonance {
                        hz,
                        q: q.min(max_q),
                    }),
                    ..network.clone()
                };
                let error = cost(&trial);
                if error < best {
                    (best, network) = (error, trial);
                }
            }
        }
    }
    if !best.is_finite() {
        return Err("could not fit a passive output network".into());
    }
    Ok(Some(network))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn fit_curve(
    wiring: &FitWiring<'_>,
    mid: &[MeasuredTone],
    edge: f64,
    network: Option<&HarmonicsOutputNetwork>,
    source_ohm: f64,
    recovery: FitRecovery,
    anchor: MeasuredTone,
    burst: Option<&MeasuredTone>,
) -> Result<ChebyshevLayer, String> {
    let fundamental = anchor.fundamental;
    let polarity = fundamental.re.signum();
    let response = network
        .map(|network| Response::new(&network.terminated(source_ohm, wiring.load.clone())))
        .transpose()?;
    let h1 = response
        .as_ref()
        .map_or(Complex64::new(1.0, 0.0), |response| {
            response.raw(f64::from(MID_HZ))
        });
    let forms = chebyshev_power_forms();
    let mut targets = Vec::new();
    let mut basis = Vec::new();
    let mut weights = Vec::new();
    for row in mid.iter().filter(|row| row.level_db <= edge) {
        let swing = db_to_lin(row.level_db - edge);
        let forms: Vec<_> = forms
            .iter()
            .map(|form| poly_harmonics(form, swing))
            .collect();
        let relative_gain = row.fundamental.norm() / fundamental.norm();
        for order in 1..=MAX_ORDER {
            let hk = response.as_ref().map_or(h1, |response| {
                response.raw(f64::from(MID_HZ) * order as f64)
            });
            let filter = hk * (h1 / h1.norm()).conj().powu(order as u32) / h1.norm();
            let want = if order == 1 {
                Complex64::new(1.0, 0.0)
            } else {
                row.tone.harmonics[order - 2]
            };
            targets.push(want * (swing * relative_gain * polarity.powi(order as i32 - 1)) / filter);
            basis.push(std::array::from_fn::<_, MAX_ORDER, _>(|i| {
                forms[i + 1][order]
            }));
            weights.push(if order <= 5 {
                1.0 / swing.max(0.03)
            } else {
                0.25 / swing.max(0.03)
            });
        }
    }
    let coefficients = fit_basis(&targets, &weights, MAX_ORDER, |i, row| {
        for (coefficient, value) in row.iter_mut().zip(basis[i]) {
            *coefficient = Complex64::new(value, 0.0);
        }
    });
    let scale = coefficients[0].abs().max(0.1);
    let amplitudes: [f64; HARMONICS_ORDERS] = std::array::from_fn(|i| coefficients[i + 1] / scale);

    let model = &wiring.circuit.model;
    let kind = match model {
        CircuitModel::PpPentode(_) => ClipDevice::Pentode,
        CircuitModel::MosfetFollower(_) | CircuitModel::SsFeedback(_) => ClipDevice::SolidState,
        _ => ClipDevice::Triode,
    };
    let mut clip = HarmonicsClip::for_device(kind);
    let mut blocking_set = false;
    match model {
        CircuitModel::SeTriode(amp)
            if amp.grid.coupling == Coupling::Capacitor && amp.grid.grid_current =>
        {
            let tau_ms = amp.grid.leak_kohm * amp.grid.cap_uf;
            let conduct_from = amp.power.bias_v.abs()
                / (amp.drive_v * db_to_lin(edge) * wiring.device.inputs[0].nominal_peak_v)
                - 1.0;
            clip.positive.conduct_from = conduct_from.clamp(0.0, 8.0);
            let block = clip.blocking.as_mut().unwrap();
            block.recover_ms = tau_ms;
            block.charge_ms = (amp.grid.stopper_ohm * amp.grid.cap_uf * 0.001).max(0.1);
            blocking_set = true;
        }
        CircuitModel::PpPentode(_) => {
            // Symmetric, as in the previous circuit-derived PP fit.
            clip.positive.conduct_from = 1.2;
            clip.negative = clip.positive;
            let block = clip.blocking.as_mut().unwrap();
            block.recover_ms = 22.0;
        }
        CircuitModel::PpTriode(_) => {
            clip.negative = clip.positive;
            clip.blocking = None;
        }
        _ => {
            clip.positive.conduct = 1.0;
            clip.blocking = None;
            clip.recovery_ms = None;
        }
    }
    if polarity < 0.0 && blocking_set {
        std::mem::swap(&mut clip.positive, &mut clip.negative);
    }
    let sag = if let CircuitModel::PpPentode(amp) = model {
        let nominal = nominal_load(wiring);
        let voltage = wiring.device.outputs[0].nominal_peak_v * nominal / (nominal + source_ohm);
        let seed = crate::harmonics::circuit::pp_pentode::fitted_sag(
            amp.supply,
            voltage,
            nominal,
            wiring.device.fitted_supply_channels(),
        )?;
        measured_sag(recovery, edge, anchor.tone.gain_db, burst, Some(seed))
    } else {
        measured_sag(recovery, edge, anchor.tone.gain_db, burst, None)
    };
    let load_law = if network.is_some() && sag.is_some() {
        Some(HarmonicsLoadLaw {
            supply_gain: Some(if matches!(model, CircuitModel::PpPentode(_)) {
                0.76
            } else {
                0.5
            }),
            ..HarmonicsLoadLaw::new(0.0)
        })
    } else {
        None
    };
    Ok(ChebyshevLayer {
        enabled: true,
        preset: None,
        drive_db: -edge,
        amount: 1.0,
        invert_even: false,
        levels_db: amplitudes.map(|a| (a.abs() >= 1e-6).then(|| db(a.abs()).min(-20.0))),
        signs: amplitudes.map(|a| {
            if a < 0.0 {
                HarmonicSign::Negative
            } else {
                HarmonicSign::Positive
            }
        }),
        tilt: None,
        sag,
        shared_supply: None,
        bias: None,
        load_law,
        clip: Some(clip),
        crossover: None,
    })
}

fn measured_sag(
    recovery: FitRecovery,
    edge: f64,
    small_gain_db: f64,
    burst: Option<&MeasuredTone>,
    seed: Option<HarmonicsSag>,
) -> Option<HarmonicsSag> {
    let drop = recovery.rail_drop_db?;
    if drop < 0.05 {
        return seed.filter(HarmonicsSag::is_on);
    }
    let loud = burst?;
    let compressed_peak = db_to_lin(loud.level_db - edge + loud.tone.gain_db - small_gain_db);
    // Approximate the mean detector excitation for the training sine
    // before reducing the rail step to one attack and one release.
    let detector = (compressed_peak * 2.0 / std::f64::consts::PI).clamp(0.1, 1.0);
    Some(HarmonicsSag::new(
        (drop / detector).clamp(0.0, 6.0),
        recovery
            .rail_attack_ms
            .unwrap_or_else(|| seed.map_or(40.0, |sag| sag.attack_ms))
            .max(0.1),
        recovery
            .rail_recovery_ms
            .unwrap_or_else(|| seed.map_or(400.0, |sag| sag.release_ms))
            .max(0.1),
    ))
}

pub(super) fn transformer_cores(
    wiring: &FitWiring<'_>,
    fit: &HarmonicsApproximation,
    level: f64,
    residual: f64,
) -> Vec<FluxLayer> {
    let core = match &wiring.circuit.model {
        CircuitModel::SeTriode(amp) if amp.transformer.gap_share < 1.0 => TransformerCore {
            dc_bias: -amp.transformer.dc_flux,
            gap: (amp.transformer.gap_share / (1.0 - amp.transformer.gap_share)).min(100.0),
            hysteresis: 0.0,
            ..TransformerCore::default()
        },
        CircuitModel::PpTriode(_) | CircuitModel::PpPentode(_) => TransformerCore {
            magnetization: TransformerMagnetization::Smooth,
            hysteresis: 0.0,
            ..TransformerCore::default()
        },
        _ => return Vec::new(),
    };
    let corner_hz = fit
        .output_network
        .as_ref()
        .and_then(|network| network.low_hz)
        .unwrap_or(20.0);
    [-14.0, -7.0, 0.0]
        .map(|offset| FluxLayer {
            enabled: true,
            preset: None,
            corner_hz,
            max_boost_db: 0.0,
            transformer: Some(core),
            target_h3_db: (db(residual) + offset).clamp(-100.0, -10.0),
            calibration_level_db: level,
            calibration_hz: 20.0,
            calibration_thd: false,
            follow_output: None,
        })
        .to_vec()
}

pub(super) fn compare_at(
    bench: &mut Bench,
    wiring: &FitWiring<'_>,
    fit: &HarmonicsApproximation,
    rows: &[MeasuredTone],
    include: impl Fn(&MeasuredTone) -> bool,
) -> Result<f64, String> {
    let mut trial = wiring
        .approximation(fit, FIT_RATE_HZ)
        .map_err(display_error)?;
    let anchor = rows
        .iter()
        .find(|row| row.hz == MID_HZ && row.level_db == -40.0)
        .unwrap();
    let midband_error = bench
        .training_tone(&mut trial, anchor.hz, anchor.level_db)?
        .tone
        .gain_db
        - anchor.tone.gain_db;
    let mut score = 0.0;
    for reference in rows.iter().filter(|row| include(row)) {
        let tone = bench
            .training_tone(&mut trial, reference.hz, reference.level_db)?
            .tone;
        score += ((tone.gain_db - reference.tone.gain_db - midband_error) * 0.01).powi(2);
        score += reference.tone.harmonics[..4]
            .iter()
            .zip(tone.harmonics)
            .map(|(&a, b)| (a - b).norm_sqr() / a.norm().max(1e-4))
            .sum::<f64>();
    }
    Ok(score)
}

pub(super) fn fit_tilt(
    bench: &mut Bench,
    wiring: &FitWiring<'_>,
    fit: &HarmonicsApproximation,
    rows: &[MeasuredTone],
) -> Result<Option<Box<audivane_protocol::HarmonicsTilt>>, String> {
    use crate::harmonics::layer::tilt::TiltFilter;
    use audivane_protocol::{HarmonicsTilt, OrderTilt, TiltShelf};
    let mut stage = wiring
        .approximation(fit, FIT_RATE_HZ)
        .map_err(display_error)?;
    let points: Vec<_> = rows
        .iter()
        .filter(|row| row.hz >= 80 && [-6.0, 0.0].contains(&row.level_db))
        .map(|row| {
            bench
                .training_tone(&mut stage, row.hz, row.level_db)
                .map(|trial| (row, trial.tone))
        })
        .collect::<Result<_, _>>()?;
    let mut tilt = HarmonicsTilt::default();
    for i in 0..4 {
        let mut shelves = tilt.order_shelves(i + 2);
        let score = |shelves: &OrderTilt| {
            let filter = TiltFilter::new(shelves, i + 2, FIT_RATE_HZ);
            points
                .iter()
                .map(|(row, trial)| {
                    let want = row.tone.harmonics[i];
                    let got = trial.harmonics[i]
                        * filter.as_ref().map_or(Complex64::new(1.0, 0.0), |filter| {
                            filter.response(TAU * f64::from(row.hz) * (i + 2) as f64 / FIT_RATE_HZ)
                        });
                    let anchor = if row.hz == MID_HZ { 10.0 } else { 1.0 };
                    anchor * (want - got).norm_sqr() / want.norm().max(2e-4).powf(1.4)
                })
                .sum::<f64>()
        };
        let mut best = score(&shelves);
        for low in [true, false, true] {
            let frequencies: &[f64] = if low {
                &[80.0, 250.0, 630.0, 1000.0, 1600.0, 2000.0]
            } else {
                &[500.0, 1500.0, 3000.0, 5000.0, 8000.0]
            };
            let current = shelves;
            for hz in frequencies {
                for db in [0.0, -24.0, -18.0, -12.0, -6.0, 6.0, 12.0, 18.0, 24.0] {
                    for slope in [6, 12, 18, 24] {
                        let shelf = TiltShelf {
                            hz: *hz,
                            db,
                            slope: Some(slope),
                        };
                        let candidate = if low {
                            OrderTilt {
                                low: shelf,
                                ..current
                            }
                        } else {
                            OrderTilt {
                                high: shelf,
                                ..current
                            }
                        };
                        let cost = score(&candidate);
                        if cost < best {
                            best = cost;
                            shelves = candidate;
                        }
                    }
                }
            }
        }
        tilt.orders[i] = (shelves.low.db != 0.0 || shelves.high.db != 0.0).then_some(shelves);
    }
    Ok(tilt
        .orders
        .iter()
        .any(Option::is_some)
        .then(|| Box::new(tilt)))
}

pub(super) fn fit_primary_cutoff(
    bench: &mut Bench,
    wiring: &FitWiring<'_>,
    fit: &mut HarmonicsApproximation,
    rows: &[MeasuredTone],
) -> Result<(), String> {
    if !matches!(wiring.circuit.model, CircuitModel::SeTriode(_))
        || fit
            .output_network
            .as_ref()
            .is_none_or(|network| network.low_hz.is_none())
    {
        return Ok(());
    }
    let HarmonicsLayer::Chebyshev(base) = &fit.layers[0] else {
        unreachable!()
    };
    let mut curve = base.clone();
    let base_law = curve.load_law.unwrap_or_else(|| HarmonicsLoadLaw::new(0.0));
    let include = |row: &MeasuredTone| row.hz <= 80 && row.level_db >= -6.0;
    let mut best = compare_at(bench, wiring, fit, rows, include)?;
    let mut selected = curve.load_law;
    for coupling in [0.35, 0.75] {
        let law = HarmonicsLoadLaw {
            primary_cutoff: Some(coupling),
            oversample: true,
            ..base_law
        };
        curve.load_law = Some(law);
        fit.layers[0] = HarmonicsLayer::Chebyshev(curve.clone());
        if let Ok(score) = compare_at(bench, wiring, fit, rows, include)
            && score < best
        {
            best = score;
            selected = Some(law);
        }
    }
    curve.load_law = selected;
    fit.layers[0] = HarmonicsLayer::Chebyshev(curve);
    Ok(())
}

pub(super) fn fit_clip(
    bench: &mut Bench,
    wiring: &FitWiring<'_>,
    fit: &mut HarmonicsApproximation,
    rows: &[MeasuredTone],
    edge: f64,
) -> Result<(), String> {
    let HarmonicsLayer::Chebyshev(curve) = &fit.layers[0] else {
        unreachable!()
    };
    let mut curve = curve.clone();
    let anchor = rows
        .iter()
        .find(|row| row.hz == MID_HZ && row.level_db == -40.0)
        .unwrap();
    let cost = |bench: &mut Bench, trial: &HarmonicsApproximation| {
        let mut stage = wiring
            .approximation(trial, FIT_RATE_HZ)
            .map_err(display_error)?;
        let gain = bench
            .training_tone(&mut stage, anchor.hz, anchor.level_db)?
            .tone
            .gain_db;
        let mut error = 0.0;
        for row in rows
            .iter()
            .filter(|row| row.hz == MID_HZ && row.level_db >= edge - 2.0)
        {
            let want = row.tone;
            let actual = bench.training_tone(&mut stage, row.hz, row.level_db)?.tone;
            let compression_db = (want.gain_db - anchor.tone.gain_db) - (actual.gain_db - gain);
            // A sizeable level error near the knee matters even when the
            // signed harmonic residual is numerically larger in overdrive.
            let weight = if (row.level_db - edge).abs() <= 1.0 {
                3.0
            } else {
                1.0
            };
            error += weight * (compression_db * 0.2).powi(2);
            error += want.harmonics[..4]
                .iter()
                .zip(actual.harmonics)
                .map(|(&a, b)| (a - b).norm_sqr())
                .sum::<f64>();
        }
        Ok::<_, String>(error)
    };
    let mut best = cost(bench, fit)?;
    // The full playback builder certifies each candidate. Limit the
    // search to shared compression and one pass over asymmetric headroom.
    let symmetric = [
        (0.02, 0.02, 3.0),
        (0.10, 0.10, 3.0),
        (0.40, 0.40, 2.0),
        (1.20, 1.20, 2.0),
        (3.00, 3.00, 2.0),
    ];
    let asymmetric = [(0.20, 1.20, 2.0), (1.20, 0.20, 2.0)];
    let is_pentode = matches!(wiring.circuit.model, CircuitModel::PpPentode(_));
    let candidates = if is_pentode {
        &symmetric[..4]
    } else {
        &symmetric
    };
    for &(positive, negative, knee) in candidates
        .iter()
        .chain(asymmetric.iter().filter(|_| !is_pentode))
    {
        let mut trial = curve.clone();
        let clip = trial.clip.as_mut().unwrap();
        clip.positive.headroom = positive;
        clip.negative.headroom = negative;
        clip.positive.knee = knee;
        clip.negative.knee = knee;
        fit.layers[0] = HarmonicsLayer::Chebyshev(trial.clone());
        if let Ok(error) = cost(bench, fit)
            && error < best
        {
            best = error;
            curve = trial;
        }
    }
    fit.layers[0] = HarmonicsLayer::Chebyshev(curve);
    Ok(())
}

/// Compare the newly fitted curve with the measured PP curve used in the
/// earlier calibration. Both candidates use the new loaded output network.
pub(super) fn fit_pentode_seed(
    bench: &mut Bench,
    wiring: &FitWiring<'_>,
    fit: &mut HarmonicsApproximation,
    rows: &[MeasuredTone],
) -> Result<(), String> {
    let CircuitModel::PpPentode(circuit) = &wiring.circuit.model else {
        return Ok(());
    };
    static SEED: std::sync::OnceLock<HarmonicsLayer> = std::sync::OnceLock::new();
    let seed = SEED.get_or_init(|| {
        serde_json::from_str(include_str!("pp_pentode_seed.json")).expect("PP fit seed parses")
    });
    let HarmonicsLayer::Chebyshev(seed) = seed else {
        unreachable!("embedded PP seed is a Chebyshev layer")
    };
    let HarmonicsLayer::Chebyshev(fitted_curve) = &fit.layers[0] else {
        unreachable!()
    };
    let mut seed = seed.clone();
    let mut candidate = fit.clone();
    candidate.pp_supply = Some(circuit.supply);
    candidate.layers = vec![HarmonicsLayer::Chebyshev(seed.clone())];
    let cost = |bench: &mut Bench, model: &HarmonicsApproximation| {
        let mut stage = wiring
            .approximation(model, FIT_RATE_HZ)
            .map_err(display_error)?;
        let mut score = 0.0;
        for row in rows.iter().filter(|row| {
            [20, 1000, 10_000].contains(&row.hz) && [-6.0, 0.0, 3.0].contains(&row.level_db)
        }) {
            let trial = bench.training_tone(&mut stage, row.hz, row.level_db)?.tone;
            score += ((row.tone.thd_db - trial.thd_db) / 6.0).powi(2);
            for (&want, got) in row.tone.harmonics[..4].iter().zip(trial.harmonics) {
                let scale = want.norm().max(0.0001);
                score += (want - got).norm_sqr() / (scale * scale).max(1e-8);
            }
        }
        Ok::<_, String>(score)
    };
    let mut best = cost(bench, fit)?;
    let mut selected = None;
    if let Ok(score) = cost(bench, &candidate)
        && score < best
    {
        best = score;
        selected = Some(candidate.clone());
    }
    if let Some(sag) = fitted_curve.sag {
        candidate.pp_supply = None;
        seed.sag = Some(sag);
        candidate.layers[0] = HarmonicsLayer::Chebyshev(seed);
        if let Ok(score) = cost(bench, &candidate)
            && score < best
        {
            selected = Some(candidate);
        }
    }
    if let Some(selected) = selected {
        *fit = selected;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harmonics::fit::FitTone;

    #[test]
    fn measured_sag_uses_the_burst_voltage_and_compression() {
        let tone = MeasuredTone {
            hz: MID_HZ,
            level_db: 6.0,
            fundamental: Complex64::new(1.0, 0.0),
            tone: FitTone {
                settled: true,
                gain_db: -3.0,
                thd_db: -40.0,
                harmonics: [Complex64::default(); HARMONICS_ORDERS],
            },
        };
        let recovery = FitRecovery {
            disturbed_gain_db: 0.0,
            output_recovery_ms: None,
            rail_drop_db: Some(0.54),
            rail_attack_ms: Some(17.0),
            rail_recovery_ms: Some(61.0),
        };
        let sag = measured_sag(recovery, 0.5, 0.0, Some(&tone), None).unwrap();
        let detector = db_to_lin(2.5) * 2.0 / std::f64::consts::PI;
        assert!((sag.depth_db - 0.54 / detector).abs() < 1e-12);
        assert_eq!(sag.attack_ms, 17.0);
        assert_eq!(sag.release_ms, 61.0);
    }
}
