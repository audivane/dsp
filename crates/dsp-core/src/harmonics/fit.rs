//! Offline identification of the fitted model of one wired amplifier.

use super::{Harmonics, wiring::FitWiring};
use crate::{Complex64, math::db::lin_to_db};
use audivane_protocol::circuit::OutputCoupling;
use audivane_protocol::output_stage::load_preset;
use audivane_protocol::{
    CircuitModel, HARMONICS_ORDERS, HarmonicsApproximation, HarmonicsConfig, HarmonicsFitAccuracy,
    HarmonicsFitCalibration, HarmonicsJackLevel, HarmonicsLayer, LoadRef,
};

pub use audivane_protocol::ipc::{
    HarmonicsFitPhase as FitPhase, HarmonicsFitResiduals as FitResiduals,
};

mod measure;
mod network;
mod parameters;
mod refinement;
mod subsonic;

pub use subsonic::{InputHighPassFit, SubsonicTone};

use measure::{Bench, MeasuredTone};
use parameters::{
    compare_at, fit_clip, fit_curve, fit_network, fit_pentode_seed, fit_primary_cutoff, fit_tilt,
    source_resistance, transformer_cores,
};

pub const FIT_RATE_HZ: f64 = 192_000.0;
const FREQUENCIES: [u32; 9] = [20, 40, 80, 160, 400, 1000, 2500, 5000, 10000];
const LEVELS: [f64; 7] = [-40.0, -30.0, -20.0, -12.0, -6.0, -3.0, 0.0];
const OVERDRIVE: [f64; 4] = [3.0, 6.0, 9.0, 12.0];
const MAX_ORDER: usize = 9;
const SIGNED_FLOOR_DB: f64 = -90.0;
const ACCURACY_FLOOR_DB: f64 = -60.0;
const ACCURACY_LEVELS: [f64; 2] = [-6.0, 0.0];
const MID_HZ: u32 = 1000;
pub(super) const SOURCE_HASH_PREFIX: &str = "v3-";
const SCAN_STEP_DB: f64 = 3.0;
const CLIP_PROBE_OVER_DB: f64 = 4.0;
const CLIP_COMPRESSION_DB: f64 = crate::harmonics::volume::protect::AMP_CLIP_COMPRESSION_DB;
const RESPONSE_TARGET_DB: f64 = 0.2;
const HARMONIC_TARGET_DB: f64 = 1.0;
const PHASE_TARGET_DEG: f64 = 15.0;
const THD_TARGET_DB: f64 = 2.0;

/// One coherent projection of the loaded output, with phase relative to H1.
#[derive(Clone, Copy, Debug)]
pub struct FitTone {
    pub settled: bool,
    pub gain_db: f64,
    pub thd_db: f64,
    pub harmonics: [Complex64; HARMONICS_ORDERS],
}

#[derive(Clone, Copy, Debug)]
pub struct FitPoint {
    pub hz: u32,
    pub level_db: f64,
    pub circuit: FitTone,
    pub approximation: FitTone,
}

/// Timing observed in the loaded burst and recovery. A missing time means
/// the detector found no measurable excursion or no crossing in the window.
#[derive(Clone, Copy, Debug)]
pub struct FitRecovery {
    pub disturbed_gain_db: f64,
    pub output_recovery_ms: Option<f64>,
    pub rail_drop_db: Option<f64>,
    pub rail_attack_ms: Option<f64>,
    pub rail_recovery_ms: Option<f64>,
}

#[derive(Debug)]
pub struct CircuitFit {
    pub approximation: HarmonicsApproximation,
    pub overdrive_db: f64,
    pub points: Vec<FitPoint>,
    pub residuals: FitResiduals,
    pub circuit_recovery: FitRecovery,
    pub approximation_recovery: FitRecovery,
    /// The unchanged stock/manual fit, measured before refitting.
    pub previous: Option<FitResiduals>,
}

/// Stable across graph ordering and approximation edits. Include only parts
/// that define the reference, including a coupled neighbor when present.
pub fn circuit_fit_hash(config: &HarmonicsConfig, device_id: &str) -> Result<String, String> {
    source_hash(&FitWiring::new(config, device_id)?)
}

/// Check a completed fit against the current graph before installing it.
pub fn check_fit_playback(
    config: &HarmonicsConfig,
    device_id: &str,
    fit: &HarmonicsApproximation,
) -> Result<(), String> {
    FitWiring::new(config, device_id)?
        .check_playback(fit)
        .map_err(display_error)
}

fn source_hash(wiring: &FitWiring<'_>) -> Result<String, String> {
    fn circuit_of(
        device: &audivane_protocol::HarmonicsDevice,
    ) -> Option<&audivane_protocol::HarmonicsCircuitModel> {
        match &device.kind {
            audivane_protocol::HarmonicsDeviceKind::Amplifier(amp) => amp.circuit.as_deref(),
            _ => None,
        }
    }
    let neighbor = wiring
        .coupled
        .map(|device| (circuit_of(device), &device.inputs, &device.outputs));
    let bytes = serde_json::to_vec(&(
        wiring.circuit,
        &wiring.device.inputs[0],
        wiring.device.outputs[0].nominal_peak_v,
        wiring.device.channels.count,
        &wiring.load,
        wiring.pad,
        wiring.dc_block,
        neighbor,
        wiring.drive_key(),
    ))
    .map_err(|error| error.to_string())?;
    let hash = bytes
        .into_iter()
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        });
    Ok(format!("{SOURCE_HASH_PREFIX}{hash:016x}"))
}

/// Fit and measure a device using the graph compiler's physical loading and
/// voltage references. This allocates and renders audio on an offline worker.
pub fn fit_circuit(
    config: &HarmonicsConfig,
    device_id: &str,
    progress: impl FnMut(FitPhase),
) -> Result<CircuitFit, String> {
    fit_circuit_until(config, device_id, progress, || false)
}

/// The same offline fit with cooperative cancellation between render blocks.
pub fn fit_circuit_until(
    config: &HarmonicsConfig,
    device_id: &str,
    progress: impl FnMut(FitPhase),
    cancelled: impl Fn() -> bool,
) -> Result<CircuitFit, String> {
    fit_inner(config, device_id, progress, cancelled, None)
}

/// Daemon job cancellation also interrupts cold custom admissions, including
/// the extra load probes made to estimate the output impedance.
pub fn fit_circuit_cancellable(
    config: &HarmonicsConfig,
    device_id: &str,
    progress: impl FnMut(FitPhase),
    flag: &std::sync::atomic::AtomicBool,
) -> Result<CircuitFit, String> {
    fit_inner(
        config,
        device_id,
        progress,
        || flag.load(std::sync::atomic::Ordering::Relaxed),
        Some(flag),
    )
}

fn fit_inner(
    config: &HarmonicsConfig,
    device_id: &str,
    mut progress: impl FnMut(FitPhase),
    cancelled: impl Fn() -> bool,
    admission_cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<CircuitFit, String> {
    progress(FitPhase::Reference);
    if cancelled() {
        return Err("Circuit fit cancelled.".into());
    }
    let mut wiring = FitWiring::new(config, device_id)?;
    wiring.admission_cancel = admission_cancel;
    let mut reference = wiring.reference(None, FIT_RATE_HZ).map_err(display_error)?;
    let mut bench = Bench::new(&wiring, &cancelled);
    let playback_top = wiring.playback_drive_db(FIT_RATE_HZ)?;
    let MidbandSweep {
        levels: sweep,
        tones: mut mid,
        silent,
        scan_top,
        compression_edge,
    } = midband_sweep(&mut bench, &mut reference, playback_top)?;
    let anchor = *mid.iter().find(|row| row.level_db == LEVELS[0]).unwrap();
    let volume = VolumeRanges::new(playback_top, compression_edge);
    let edge = compression_edge.or_else(|| silent.first().copied());
    // A hard clip compresses a sine's fundamental by 0.5 dB about 1 dB
    // after its peaks touch the rails. With no crossing, keep the curve
    // inside its polynomial through the measured scan instead.
    let curve_edge = edge.map_or(scan_top, |level| level - 1.25).max(-24.0);
    if curve_edge > -audivane_protocol::HARMONICS_MIN_DRIVE_DB {
        return Err("The circuit's voltage range exceeds the fitted curve's drive range.".into());
    }
    let overdrive_db = edge
        .and_then(|edge| {
            sweep
                .iter()
                .copied()
                .find(|&level| level >= (edge + 3.0).max(3.0))
        })
        .unwrap_or(scan_top);
    let levels: Vec<_> = LEVELS
        .into_iter()
        .chain(
            OVERDRIVE
                .into_iter()
                .take_while(|&level| level <= overdrive_db),
        )
        .collect();
    // Extra knee detail only needs the midband. The wider grid stays
    // bounded to the original bass and treble drive levels.
    if let Some(edge) = edge {
        for level in [curve_edge, edge - 0.5, edge, edge + 1.0] {
            if level <= scan_top
                && !sweep.contains(&level)
                && let Some(tone) = bench.reference_tone(&mut reference, MID_HZ, level)?
            {
                mid.push(tone);
            }
        }
        mid.sort_by(|a, b| a.level_db.total_cmp(&b.level_db));
    }
    let mut rows = Vec::new();
    let mut silent_overdrive: Vec<_> = silent
        .iter()
        .map(|level| format!("{MID_HZ} Hz at {level:+.2} dBFS"))
        .collect();
    for hz in FREQUENCIES {
        let mut tone_levels = levels.clone();
        if hz == MID_HZ {
            tone_levels.extend(
                mid.iter()
                    .map(|row| row.level_db)
                    .filter(|level| *level <= overdrive_db),
            );
            tone_levels.sort_by(f64::total_cmp);
            tone_levels.dedup();
        }
        for level in tone_levels {
            let tone = if hz == MID_HZ {
                mid.iter().find(|row| row.level_db == level).copied()
            } else {
                bench.reference_tone(&mut reference, hz, level)?
            };
            if let Some(tone) = tone {
                rows.push(tone);
            } else if hz != MID_HZ {
                silent_overdrive.push(format!("{hz} Hz at {level:+} dBFS"));
            }
        }
    }
    let response: Vec<_> = rows
        .iter()
        .filter(|row| row.level_db == -40.0)
        .copied()
        .collect();
    let recovery = bench.recovery(&mut reference, overdrive_db)?;
    progress(FitPhase::Loading);
    let (source_ohm, source_limited) = source_resistance(&wiring, &mut bench);
    let magnitude = fit_network(&wiring, &response, source_ohm)?;
    let (output_network, _) = network::fit_loaded(
        &wiring,
        &mut bench,
        &mut reference,
        magnitude,
        anchor,
        source_ohm,
    )?;
    progress(FitPhase::Parameters);
    let fit = fit_curve(
        &wiring,
        &mid,
        curve_edge,
        output_network.as_ref(),
        source_ohm,
        recovery,
        anchor,
        mid.iter().find(|row| row.level_db == overdrive_db),
    )?;
    let polarity = anchor.fundamental.re.signum();
    let calibration = HarmonicsFitCalibration {
        gain: polarity,
        source_ohm,
        source_hash: source_hash(&wiring)?,
        circuit_name: Some(wiring.circuit.model.label().into()),
        load_name: Some(match &wiring.load {
            LoadRef::Archetype { id } => load_preset(id).map_or(id, |load| &load.name).clone(),
            LoadRef::Curve(curve) => curve.name.clone(),
            LoadRef::Resistor { ohm } => format!("Flat {ohm} Ω"),
        }),
        core_note: None,
        edited: false,
        limitations: Vec::new(),
        accuracy: None,
        across_volume_clean: false,
        across_volume_overdrive: None,
    };
    let mut network_fit = HarmonicsApproximation {
        layers: vec![HarmonicsLayer::Chebyshev(fit)],
        output_network,
        pp_supply: None,
        circuit_fit: Some(calibration),
        input_gain_db: None,
        input_high_pass: None,
    };

    if let Some(edge) = edge {
        fit_clip(&mut bench, &wiring, &mut network_fit, &rows, edge)?;
    }
    fit_primary_cutoff(&mut bench, &wiring, &mut network_fit, &rows)?;
    let HarmonicsLayer::Chebyshev(curve) = &network_fit.layers[0] else {
        unreachable!()
    };
    let mut fit = curve.clone();
    let base_curve = fit.clone();

    // Use the strongest bass residual to seed the core. The retained
    // candidate must improve the grid, which includes the knee.
    let bass_points = |row: &MeasuredTone| row.hz <= 80 && row.level_db >= -12.0;
    let mut preview = wiring
        .approximation(&network_fit, FIT_RATE_HZ)
        .map_err(display_error)?;
    let mut anchor = (-6.0, 0.0_f64);
    for row in rows.iter().filter(|row| bass_points(row) && row.hz == 20) {
        let trial = bench
            .training_tone(&mut preview, row.hz, row.level_db)?
            .tone;
        let residual = (row.tone.harmonics[1] - trial.harmonics[1]).norm();
        if residual > anchor.1 {
            anchor = (row.level_db, residual);
        }
    }
    let core_candidates = transformer_cores(
        &wiring,
        &network_fit,
        anchor.0,
        anchor.1.max(crate::math::db::db_to_lin(-80.0)),
    );
    let mut bass_score = if core_candidates.is_empty() {
        f64::INFINITY
    } else {
        compare_at(&mut bench, &wiring, &network_fit, &rows, bass_points)?
    };
    let core_tried = !core_candidates.is_empty();
    let mut best_core = None;
    for core in core_candidates {
        network_fit.layers.push(HarmonicsLayer::Flux(core.clone()));
        let score = compare_at(&mut bench, &wiring, &network_fit, &rows, bass_points);
        network_fit.layers.pop();
        if let Ok(score) = score
            && score < bass_score * 0.99
        {
            bass_score = score;
            best_core = Some(core);
        }
    }
    let core_improved = best_core.is_some();
    if let Some(core) = best_core {
        network_fit.layers.push(HarmonicsLayer::Flux(core));
    }

    fit.tilt = fit_tilt(&mut bench, &wiring, &network_fit, &rows)?;
    if fit.tilt.is_some() {
        let score_rows = |row: &MeasuredTone| row.hz >= 160 && [-6.0, 0.0].contains(&row.level_db);
        let before = refinement::objective(&mut bench, &wiring, &network_fit, &rows, score_rows)?.0;
        network_fit.layers[0] = HarmonicsLayer::Chebyshev(fit);
        if !matches!(
            refinement::objective(&mut bench, &wiring, &network_fit, &rows, score_rows),
            Ok((after, _)) if after < before
        ) {
            network_fit.layers[0] = HarmonicsLayer::Chebyshev(base_curve);
        }
    }

    if edge.is_some() {
        fit_pentode_seed(&mut bench, &wiring, &mut network_fit, &rows)?;
    }
    let (mut network_fit, constrained) = refinement::refine_playback(
        &mut bench,
        &wiring,
        network_fit,
        &rows,
        polarity,
        edge.is_some(),
    )?;
    // The circuit's sub-sonic coupling, measured against the finished
    // model's own low end (its output network).
    network_fit.input_high_pass =
        Some(subsonic::measure(&wiring, &network_fit, &cancelled)?.high_pass);
    wiring.check_playback(&network_fit).map_err(display_error)?;
    let mut stage = wiring
        .approximation(&network_fit, FIT_RATE_HZ)
        .map_err(display_error)?;
    progress(FitPhase::Residuals);
    // Check the complete wired span after fitting. The extra points can
    // rule out across-volume accuracy without pulling the knee fit toward
    // deep overdrive that the graph's conservative peak bound may include.
    for level in volume.levels().filter(|level| *level <= scan_top) {
        if rows
            .iter()
            .any(|row| row.hz == MID_HZ && row.level_db == level)
            || silent.contains(&level)
        {
            continue;
        }
        let tone = match mid.iter().find(|row| row.level_db == level) {
            Some(tone) => Some(*tone),
            None => bench.reference_tone(&mut reference, MID_HZ, level)?,
        };
        if let Some(tone) = tone {
            rows.push(tone);
        } else {
            silent_overdrive.push(format!("{MID_HZ} Hz at {level:+.2} dBFS"));
        }
    }
    rows.sort_by(|a, b| {
        a.hz.cmp(&b.hz)
            .then_with(|| a.level_db.total_cmp(&b.level_db))
    });
    let points = bench.measure_fit(&mut stage, &rows)?;
    if edge.is_none() {
        let baseline = points
            .iter()
            .find(|p| p.hz == MID_HZ && p.level_db == LEVELS[0])
            .unwrap();
        if points.iter().any(|point| {
            point.hz == MID_HZ
                && point.level_db <= playback_top + CLIP_PROBE_OVER_DB
                && (baseline.approximation.gain_db - point.approximation.gain_db)
                    >= CLIP_COMPRESSION_DB
        }) {
            return Err("The candidate compresses in the measured playback span of a circuit with no clip crossing.".into());
        }
    }
    let residuals = residuals(&points);
    let approximation_recovery = bench.recovery(&mut stage, overdrive_db)?;
    let previous = match &wiring.device.kind {
        audivane_protocol::HarmonicsDeviceKind::Amplifier(amp) => amp
            .approximation
            .as_ref()
            .filter(|old| old.circuit_fit.is_none())
            .map(|old| {
                let mut stage = wiring
                    .approximation(old, FIT_RATE_HZ)
                    .map_err(display_error)?;
                bench
                    .measure_fit(&mut stage, &rows)
                    .map(|points| self::residuals(&points))
            })
            .transpose()?,
        _ => None,
    };
    let core_retained = network_fit
        .layers
        .iter()
        .any(|layer| matches!(layer, HarmonicsLayer::Flux(_)));
    let calibration = network_fit.circuit_fit.as_mut().unwrap();
    calibration.core_note = Some(match (core_tried, core_improved, core_retained) {
        (_, _, true) => "A transformer core was tried and improved the 20 to 80 Hz fit.",
        (_, true, _) => "A transformer core improved the bass trial. The final refinement selected a different playback model.",
        (true, _, _) => "A transformer core was tried. A model with a core did not improve the 20 to 80 Hz fit enough to retain it.",
        _ => "No nonlinear output transformer to fit.",
    }.into());
    calibration.accuracy = Some(fit_accuracy(&points, &wiring.circuit.model));
    calibration.limitations = limitations(
        &wiring,
        residuals,
        &points,
        recovery,
        approximation_recovery,
        source_limited,
    );
    if edge.is_none() {
        calibration.limitations.push(format!(
            "No 0.5 dB compression crossing was measured through {scan_top:+.2} dBFS at the input jack."
        ));
    }
    if matches!(wiring.circuit.model, CircuitModel::Custom(_)) {
        if playback_top > scan_top {
            calibration.limitations.push(format!("The path can reach {playback_top:+.2} dBFS. Response above the declared input peak was not measured."));
        }
        calibration.limitations.push(format!(
            "Measured 20 Hz to 10 kHz, {:+.0} to {overdrive_db:+.2} dBFS. Signed errors at 1 kHz are approximation minus circuit, relative to H1, above {ACCURACY_FLOOR_DB:.0} dBc.",
            LEVELS[0]
        ));
        for point in points.iter().filter(|p| {
            p.hz == MID_HZ && ACCURACY_LEVELS.contains(&p.level_db) && p.approximation.settled
        }) {
            let mut errors = Vec::new();
            for (i, (&a, b)) in point.circuit.harmonics[..4]
                .iter()
                .zip(point.approximation.harmonics)
                .enumerate()
            {
                if db(a.norm()) >= ACCURACY_FLOOR_DB {
                    let phase = if b.norm() > 1e-8 {
                        format!("{:+.1}°", (b / a).arg().to_degrees())
                    } else {
                        "phase unavailable".into()
                    };
                    errors.push(format!(
                        "H{} {:+.2} dB / {phase}",
                        i + 2,
                        db(b.norm()) - db(a.norm())
                    ));
                }
            }
            if !errors.is_empty() {
                calibration.limitations.push(format!(
                    "{:+.0} dBFS · {}",
                    point.level_db,
                    errors.join(", ")
                ));
            }
        }
    }
    volume.record(calibration, &points);
    if !silent_overdrive.is_empty() {
        calibration.limitations.push(format!(
            "The circuit lost its measurable fundamental in overdrive at {}. These points have no signed harmonic or THD residual.",
            silent_overdrive.join(", ")
        ));
    }
    if constrained {
        calibration.limitations.push(
            "The fit uses the best tested combination within this graph's certified playback headroom.".into()
        );
    }
    Ok(CircuitFit {
        approximation: network_fit,
        overdrive_db,
        points,
        residuals,
        circuit_recovery: recovery,
        approximation_recovery,
        previous,
    })
}

/// The input high-pass of the device's Approximation `fit` (its own if
/// `None`), measured from its circuit in the graph of `config` without
/// refitting anything else ([`InputHighPassFit`]). Off the audio thread:
/// seconds of rendering.
pub fn measure_input_high_pass(
    config: &HarmonicsConfig,
    device_id: &str,
    fit: Option<&HarmonicsApproximation>,
) -> Result<InputHighPassFit, String> {
    let wiring = FitWiring::new(config, device_id)?;
    let own = match &wiring.device.kind {
        audivane_protocol::HarmonicsDeviceKind::Amplifier(amp) => amp.approximation.as_ref(),
        _ => None,
    };
    let fit = fit
        .or(own)
        .ok_or_else(|| format!("device {device_id:?} has no approximation"))?;
    subsonic::measure(&wiring, fit, &|| false)
}

fn display_error(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn residuals(points: &[FitPoint]) -> FitResiduals {
    let mut residual = FitResiduals::default();
    for row in points {
        let a = row.circuit;
        let b = row.approximation;
        if !a.settled || !b.settled {
            continue;
        }
        if row.level_db == -40.0 {
            residual.response_db = residual.response_db.max((a.gain_db - b.gain_db).abs());
        }
        if a.thd_db >= SIGNED_FLOOR_DB {
            residual.thd_db = residual.thd_db.max((a.thd_db - b.thd_db).abs());
        }
        if row.level_db >= -12.0 && row.level_db <= 0.0 {
            for (&reference, measured) in a.harmonics[..4].iter().zip(b.harmonics) {
                if db(reference.norm()) < SIGNED_FLOOR_DB {
                    continue;
                }
                let (magnitude_db, phase_deg) = harmonic_error(reference, measured);
                residual.harmonics_compared += 1;
                residual.h2_h5_db = residual.h2_h5_db.max(magnitude_db);
                residual.h2_h5_deg = residual.h2_h5_deg.max(phase_deg);
            }
        }
    }
    for pair in points.windows(2) {
        let [a, b] = pair else { unreachable!() };
        if a.hz == b.hz
            && a.circuit.settled
            && a.approximation.settled
            && b.circuit.settled
            && b.approximation.settled
            && a.circuit.thd_db >= SIGNED_FLOOR_DB
            && b.circuit.thd_db >= SIGNED_FLOOR_DB
        {
            let expected = b.circuit.thd_db - a.circuit.thd_db;
            let actual = b.approximation.thd_db - a.approximation.thd_db;
            residual.thd_trend_db = residual.thd_trend_db.max((expected - actual).abs());
        }
    }
    residual
}

fn harmonic_error(reference: Complex64, actual: Complex64) -> (f64, f64) {
    let magnitude_db = (db(reference.norm()) - db(actual.norm())).abs();
    let phase_deg = if actual.norm() > 1e-8 {
        (actual / reference).arg().to_degrees().abs()
    } else {
        180.0
    };
    (magnitude_db, phase_deg)
}

fn fit_accuracy(points: &[FitPoint], circuit: &CircuitModel) -> HarmonicsFitAccuracy {
    let mut worst: Option<(f64, f64)> = None;
    let mut settled = true;
    for level in ACCURACY_LEVELS {
        let Some(point) = points.iter().find(|point| {
            point.hz == MID_HZ
                && point.level_db == level
                && point.circuit.settled
                && point.approximation.settled
        }) else {
            settled = false;
            continue;
        };
        for (&reference, actual) in point.circuit.harmonics[..4]
            .iter()
            .zip(point.approximation.harmonics)
        {
            if db(reference.norm()) >= ACCURACY_FLOOR_DB {
                let (magnitude, phase) = harmonic_error(reference, actual);
                let (worst_magnitude, worst_phase) = worst.unwrap_or_default();
                worst = Some((magnitude.max(worst_magnitude), phase.max(worst_phase)));
            }
        }
    }
    let reason = if !settled {
        Some("Steady phasors could not be verified at both reference levels.".into())
    } else if worst.is_some_and(|(mag, phase)| mag > HARMONIC_TARGET_DB || phase > PHASE_TARGET_DEG)
    {
        Some(signed_harmonic_limitation(circuit).into())
    } else {
        None
    };
    HarmonicsFitAccuracy {
        magnitude_db: worst.map(|(magnitude, _)| magnitude),
        phase_deg: worst.map(|(_, phase)| phase),
        settled,
        reason,
    }
}

struct MidbandSweep {
    levels: Vec<f64>,
    tones: Vec<MeasuredTone>,
    silent: Vec<f64>,
    scan_top: f64,
    compression_edge: Option<f64>,
}

fn midband_sweep(
    bench: &mut Bench<'_>,
    reference: &mut Harmonics,
    playback_top: f64,
) -> Result<MidbandSweep, String> {
    // Custom admission certifies the declared input peak. The stock
    // +12 dB sweep can drive a linear deck into its safety clamp.
    let scan_top = if reference.circuit().is_some_and(|c| c.is_custom()) {
        0.0
    } else {
        (playback_top + CLIP_PROBE_OVER_DB).max(OVERDRIVE[3])
    };
    let mut levels = LEVELS.to_vec();
    levels.extend(OVERDRIVE.into_iter().filter(|level| *level <= scan_top));
    let mut level = OVERDRIVE[3] + SCAN_STEP_DB;
    while level < scan_top {
        levels.push(level);
        level += SCAN_STEP_DB;
    }
    if scan_top > OVERDRIVE[3] {
        levels.push(scan_top);
    }

    let mut tones = Vec::new();
    let mut silent = Vec::new();
    for &level in &levels {
        if let Some(tone) = bench.reference_tone(reference, MID_HZ, level)? {
            tones.push(tone);
        } else {
            silent.push(level);
        }
    }

    let gain = tones[0].tone.gain_db;
    let compression_edge = tones.windows(2).find_map(|pair| {
        let [lo, hi] = pair else { unreachable!() };
        if silent.first().is_some_and(|level| hi.level_db >= *level) {
            return None;
        }
        let lo_compression = gain - lo.tone.gain_db;
        let hi_compression = gain - hi.tone.gain_db;
        if lo_compression < CLIP_COMPRESSION_DB && hi_compression >= CLIP_COMPRESSION_DB {
            let fraction =
                (CLIP_COMPRESSION_DB - lo_compression) / (hi_compression - lo_compression);
            Some(lo.level_db + fraction * (hi.level_db - lo.level_db))
        } else {
            None
        }
    });
    Ok(MidbandSweep {
        levels,
        tones,
        silent,
        scan_top,
        compression_edge,
    })
}

struct VolumeRanges {
    clean: Vec<f64>,
    overdrive: Option<Vec<f64>>,
}

impl VolumeRanges {
    fn new(playback_top: f64, compression_edge: Option<f64>) -> Self {
        let clean_top = playback_top.min(compression_edge.unwrap_or(0.0)).min(0.0);
        let floor = audivane_protocol::HARMONICS_FIT_VOLUME_RANGE_DB;
        // Keep the quieter of the nominal reference and wired knob floors.
        // If the circuit clips below both, measure 30 dB below its clip.
        let low = (playback_top + floor).min(floor);
        let clean_low = if low < clean_top {
            low
        } else {
            clean_top + floor
        };
        Self {
            clean: volume_levels(clean_low, clean_top, None),
            overdrive: (clean_top < playback_top)
                .then(|| volume_levels(clean_top, playback_top, compression_edge)),
        }
    }

    fn levels(&self) -> impl Iterator<Item = f64> + '_ {
        self.clean
            .iter()
            .chain(self.overdrive.iter().flatten().skip(1))
            .copied()
    }

    fn record(&self, calibration: &mut HarmonicsFitCalibration, points: &[FitPoint]) {
        calibration.across_volume_clean = fits_across_volume(points, &self.clean);
        calibration.across_volume_overdrive = self
            .overdrive
            .as_deref()
            .map(|levels| fits_across_volume(points, levels));
        calibration.limitations.retain(|note| {
            ![
                "Across the volume at 1 kHz",
                "Clean range at 1 kHz",
                "Overdrive range at 1 kHz",
            ]
            .iter()
            .any(|prefix| note.starts_with(prefix))
        });
        if !calibration.across_volume_clean {
            calibration
                .limitations
                .push(volume_limitation("Clean range", points, &self.clean));
        }
        if calibration.across_volume_overdrive == Some(false)
            && let Some(levels) = &self.overdrive
        {
            calibration
                .limitations
                .push(volume_limitation("Overdrive range", points, levels));
        }
    }
}

fn volume_levels(low: f64, high: f64, compression_edge: Option<f64>) -> Vec<f64> {
    let mut levels = vec![low, high];
    levels.extend(compression_edge.filter(|level| (low..=high).contains(level)));
    levels.extend(
        LEVELS[1..]
            .iter()
            .copied()
            .filter(|level| (low..=high).contains(level)),
    );
    let mut level = (low / SCAN_STEP_DB).ceil() * SCAN_STEP_DB;
    while level < high {
        levels.push(level);
        level += SCAN_STEP_DB;
    }
    levels.sort_by(f64::total_cmp);
    levels.dedup();
    levels
}

fn volume_limitation(label: &str, points: &[FitPoint], levels: &[f64]) -> String {
    let mut gain_error = 0.0_f64;
    let mut worst = (0.0_f64, 0.0, 0);
    let mut settled = 0;
    for point in points
        .iter()
        .filter(|point| point.hz == MID_HZ && levels.contains(&point.level_db))
    {
        let (circuit, fit) = (point.circuit, point.approximation);
        if !(circuit.settled && fit.settled) {
            continue;
        }
        settled += 1;
        gain_error = gain_error.max((circuit.gain_db - fit.gain_db).abs());
        for (index, (&reference, actual)) in
            circuit.harmonics[..4].iter().zip(fit.harmonics).enumerate()
        {
            if db(reference.norm()) >= ACCURACY_FLOOR_DB {
                let error = harmonic_error(reference, actual).0;
                if error > worst.0 {
                    worst = (error, point.level_db, index + 2);
                }
            }
        }
    }
    // The "{label} at 1 kHz" prefix identifies the note (`VolumeRanges::record`, the app).
    let mut note = format!("{label} at 1 kHz:");
    if settled > 0 {
        note.push_str(&format!(" fundamental within {gain_error:.2} dB"));
        if worst.2 != 0 {
            note.push_str(&format!(
                ", H{} off by {:.2} dB at {:+.2} dBFS",
                worst.2, worst.0, worst.1
            ));
        }
        note.push('.');
    }
    if settled != levels.len() {
        note.push_str(" Some levels were silent or did not settle.");
    }
    note
}

/// Compare the magnitude and complex network fits, or retune the network
/// on an existing stock approximation without rerunning the nonlinear fit.
#[cfg(feature = "qualification")]
pub fn qualify_network(
    config: &HarmonicsConfig,
    device_id: &str,
    stock: Option<&HarmonicsApproximation>,
) -> Result<serde_json::Value, String> {
    let wiring = FitWiring::new(config, device_id)?;
    let (result, start, mut output) = if let Some(stock) = stock {
        let start = std::time::Instant::now();
        let (approximation, result) = network::refit_stock(&wiring, stock)?;
        (
            result,
            start,
            serde_json::json!({ "approximation": approximation }),
        )
    } else {
        let mut reference = wiring.reference(None, FIT_RATE_HZ).map_err(display_error)?;
        let mut bench = Bench::new(&wiring, &|| false);
        let rows = FREQUENCIES
            .into_iter()
            .map(|hz| bench.tone(&mut reference, hz, LEVELS[0]))
            .collect::<Result<Vec<_>, _>>()?;
        let anchor = *rows.iter().find(|row| row.hz == MID_HZ).unwrap();
        let (source_ohm, _) = source_resistance(&wiring, &mut bench);
        let start = std::time::Instant::now();
        let magnitude = fit_network(&wiring, &rows, source_ohm)?;
        let magnitude_ms = start.elapsed().as_secs_f64() * 1000.0;
        let start = std::time::Instant::now();
        let (network, result) = network::fit_loaded(
            &wiring,
            &mut bench,
            &mut reference,
            magnitude,
            anchor,
            source_ohm,
        )?;
        (
            result,
            start,
            serde_json::json!({ "output_network": network, "magnitude_ms": magnitude_ms }),
        )
    };
    output["baseline_rms"] = serde_json::json!(result.baseline_rms);
    output["complex_rms"] = serde_json::json!(result.complex_rms);
    output["worst_octave_db"] = serde_json::json!(result.worst_octave_db);
    output["decision"] = serde_json::json!(result.decision);
    output["fit_ms"] = serde_json::json!(1000.0 * start.elapsed().as_secs_f64());
    Ok(output)
}

/// Recheck the wired input span with the existing model. Catalog maintenance
/// can refresh the two claims without changing the fitted parameters.
#[cfg(feature = "qualification")]
pub fn verify_fit_volume(
    config: &HarmonicsConfig,
    device_id: &str,
    fit: &HarmonicsApproximation,
) -> Result<HarmonicsApproximation, String> {
    let wiring = FitWiring::new(config, device_id)?;
    let mut updated = fit.clone();
    let calibration = updated
        .circuit_fit
        .as_mut()
        .ok_or("No circuit calibration to verify.")?;
    if calibration.edited || calibration.source_hash != source_hash(&wiring)? {
        return Err("The fit must be current and unedited to verify its volume ranges.".into());
    }
    let playback_top = wiring.playback_drive_db(FIT_RATE_HZ)?;
    let mut reference = wiring.reference(None, FIT_RATE_HZ).map_err(display_error)?;
    let mut approximation = wiring
        .approximation(fit, FIT_RATE_HZ)
        .map_err(display_error)?;
    let mut bench = Bench::new(&wiring, &|| false);
    let sweep = midband_sweep(&mut bench, &mut reference, playback_top)?;
    let ranges = VolumeRanges::new(playback_top, sweep.compression_edge);
    let mut rows = Vec::new();
    for level in ranges.levels().filter(|level| *level <= sweep.scan_top) {
        let tone = if let Some(tone) = sweep.tones.iter().find(|tone| tone.level_db == level) {
            Some(*tone)
        } else if sweep.silent.contains(&level) {
            None
        } else {
            bench.reference_tone(&mut reference, MID_HZ, level)?
        };
        if let Some(tone) = tone {
            rows.push(tone);
        }
    }
    let points = bench.measure_fit(&mut approximation, &rows)?;
    ranges.record(calibration, &points);
    Ok(updated)
}

/// At each volume point the fit must reproduce the fundamental and the
/// qualifying H2 to H5. An absent or unsettled point leaves it unverified.
fn fits_across_volume(points: &[FitPoint], levels: &[f64]) -> bool {
    levels.iter().all(|&level| {
        points
            .iter()
            .find(|p| p.hz == MID_HZ && p.level_db == level)
            .is_some_and(|p| {
                let (a, b) = (p.circuit, p.approximation);
                a.settled
                    && b.settled
                    && (a.gain_db - b.gain_db).abs() <= VOLUME_RANGE_GAIN_DB
                    && a.harmonics[..4]
                        .iter()
                        .zip(b.harmonics)
                        .all(|(&reference, actual)| {
                            db(reference.norm()) < ACCURACY_FLOOR_DB
                                || harmonic_error(reference, actual).0 <= HARMONIC_TARGET_DB
                        })
            })
    })
}

/// How far the fit's fundamental may stray from the circuit's across the
/// volume's range, dB.
const VOLUME_RANGE_GAIN_DB: f64 = 0.5;

fn signed_harmonic_limitation(circuit: &CircuitModel) -> &'static str {
    match circuit {
        CircuitModel::SeTriode(_) => {
            "One static curve and per-harmonic shelves share settings across drive levels. The circuit changes harmonic generation with tube cutoff, transformer current and supply behavior."
        }
        CircuitModel::PpPentode(_) => {
            "The shared curve and shelves omit the separate feedback, screen-current and transfer paths of the two pentodes."
        }
        CircuitModel::PpTriode(_) => {
            "One curve and shared shelves simplify splitter phase, the two triodes' bias and the transformer interaction."
        }
        CircuitModel::MosfetFollower(_) => {
            "One curve and shared shelves simplify the input circuit, output conduction and rail limiting across drive levels."
        }
        CircuitModel::SsFeedback(_) => {
            "One curve and shared shelves simplify bias-dependent crossover, frequency-dependent loop feedback and rail limiting."
        }
        CircuitModel::LineStage(_) => {
            "One static curve and per-harmonic shelves simplify the shift of tube bias and coupling-capacitor charge with level."
        }
        CircuitModel::Custom(_) => {
            "One static curve and per-harmonic shelves simplify how the circuit's operating points shift with level."
        }
    }
}

fn limitations(
    wiring: &FitWiring<'_>,
    r: FitResiduals,
    points: &[FitPoint],
    circuit: FitRecovery,
    fit: FitRecovery,
    source_limited: bool,
) -> Vec<String> {
    let mut notes = Vec::new();
    // One note for the signed H2 to H5: the grid's worst, the 1 kHz levels
    // over target, and the circuit's reason once.
    let signed_reason = signed_harmonic_limitation(&wiring.circuit.model);
    let mut signed = Vec::new();
    if r.h2_h5_db > HARMONIC_TARGET_DB || r.h2_h5_deg > PHASE_TARGET_DEG {
        signed.push(format!(
            "Signed H2 to H5 miss by up to {:.1} dB and {:.0}° across frequency at -12 to 0 dBFS.",
            r.h2_h5_db, r.h2_h5_deg
        ));
    }
    let mut over = Vec::new();
    let mut unverified = Vec::new();
    for point in points
        .iter()
        .filter(|point| point.hz == MID_HZ && ACCURACY_LEVELS.contains(&point.level_db))
    {
        if !point.circuit.settled || !point.approximation.settled {
            unverified.push(format!("{:.0} dBFS", point.level_db));
            continue;
        }
        let mut missed = Vec::new();
        for (index, (&reference, actual)) in point.circuit.harmonics[..4]
            .iter()
            .zip(point.approximation.harmonics)
            .enumerate()
        {
            if db(reference.norm()) < SIGNED_FLOOR_DB {
                continue;
            }
            let harmonic = index + 2;
            let (amplitude, phase) = harmonic_error(reference, actual);
            match (amplitude > HARMONIC_TARGET_DB, phase > PHASE_TARGET_DEG) {
                (true, true) => {
                    missed.push(format!("H{harmonic} {amplitude:.2} dB and {phase:.1}°"))
                }
                (true, false) => missed.push(format!("H{harmonic} {amplitude:.2} dB")),
                (false, true) => missed.push(format!("H{harmonic} {phase:.1}°")),
                (false, false) => {}
            }
        }
        if !missed.is_empty() {
            over.push(format!("{:.0} dBFS {}", point.level_db, missed.join(", ")));
        }
    }
    if !over.is_empty() {
        signed.push(format!("Over target at 1 kHz: {}.", over.join("; ")));
    }
    if !unverified.is_empty() {
        signed.push(format!(
            "At 1 kHz and {}, steady phasors could not be verified within the measurement window.",
            unverified.join(" and ")
        ));
    }
    let signed_noted = !signed.is_empty();
    if signed_noted {
        signed.push(signed_reason.into());
        notes.push(signed.join(" "));
    }
    let unsettled = points
        .iter()
        .filter(|point| !point.circuit.settled || !point.approximation.settled)
        .count();
    if unsettled != 0 {
        notes.push(format!(
            "{unsettled} grid points reached the settling cap with drifting phasors. The residual statistics exclude these points."
        ));
    }
    if r.thd_trend_db > THD_TARGET_DB || r.thd_db > THD_TARGET_DB {
        let reason = match &wiring.circuit.model {
            CircuitModel::SeTriode(_) => {
                "The core and clipping curve approximate the interaction of transformer current and tube cutoff in bass overdrive."
            }
            CircuitModel::PpPentode(_) => {
                "The curve and envelope simplify frequency-dependent feedback, screen and plate currents under drive."
            }
            CircuitModel::PpTriode(_) => {
                "The curve simplifies the splitter, mismatched half waves and transformer saturation."
            }
            CircuitModel::MosfetFollower(_) => {
                "The curve simplifies the input stage, output device conduction and rail limiting."
            }
            CircuitModel::SsFeedback(_) if signed_noted => "",
            CircuitModel::SsFeedback(_) => signed_reason,
            CircuitModel::LineStage(_) => {
                "The curve simplifies changes in tube operating point and coupling-capacitor charge under drive."
            }
            CircuitModel::Custom(_) => {
                "The curve simplifies changes in the circuit's operating points under drive."
            }
        };
        notes.push(
            format!("THD misses by up to {:.1} dB, with up to {:.1} dB error in the change between levels. {reason}", r.thd_db, r.thd_trend_db)
                .trim_end()
                .to_string(),
        );
    }
    if r.response_db > RESPONSE_TARGET_DB {
        let reason = if wiring.device.outputs[0].level == HarmonicsJackLevel::Line {
            "The line model has a resistive divider and lacks the circuit's coupling and bypass response."
        } else if matches!(
            &wiring.circuit.model,
            CircuitModel::LineStage(_)
                | CircuitModel::MosfetFollower(audivane_protocol::circuit::MosfetFollowerCircuit {
                    output_coupling: OutputCoupling::Capacitor,
                    ..
                })
        ) {
            "The passive fitted network approximates the coupled output and the circuit's other poles."
        } else {
            "The fitted network has one bass corner and one upper resonance for the circuit's combined poles and load interaction."
        };
        notes.push(format!(
            "Loaded gain misses by up to {:.2} dB. {reason}",
            r.response_db
        ));
    }
    match (circuit.output_recovery_ms, fit.output_recovery_ms) {
        (Some(a), Some(b)) if (a - b).abs() <= (0.2 * a).max(20.0)
            && (circuit.disturbed_gain_db - fit.disturbed_gain_db).abs() <= 0.2 => {}
        (None, None) if circuit.disturbed_gain_db.abs().max(fit.disturbed_gain_db.abs()) < 0.1 => {}
        _ => notes.push("The loaded burst shows different blocking or bias recovery. The fitted parts use lumped envelopes for charge and omit the circuit's separate bias and coupling states.".into()),
    }
    if circuit.rail_drop_db.is_some_and(|drop| drop.abs() >= 0.05) {
        let timing_matches = |a: Option<f64>, b: Option<f64>| matches!(a.zip(b), Some((a, b)) if (a - b).abs() <= (0.2 * a).max(20.0));
        let levels_match = matches!(
            circuit.rail_drop_db.zip(fit.rail_drop_db),
            Some((a, b)) if (a - b).abs() <= 0.2
        );
        if !levels_match
            || !timing_matches(circuit.rail_attack_ms, fit.rail_attack_ms)
            || !timing_matches(circuit.rail_recovery_ms, fit.rail_recovery_ms)
        {
            notes.push("The fitted rail step misses the measured sag depth or timing. One envelope combines the circuit's supply time constants and cannot reproduce rail rise, ripple or a separate screen recovery.".into());
        } else {
            notes.push("The measured average rail step is matched by one envelope. The circuit also has ripple and independent supply states.".into());
        }
    }
    if source_limited {
        notes.push("The two-load source resistance estimate was unavailable or outside the fitted network's passive range.".into());
    }
    if wiring.coupled.is_some() {
        notes.push("The fit measures this device in isolation into its connected jack impedance. A solver-coupled neighbor can also exchange signal-dependent current.".into());
    }
    notes
}

fn db(value: f64) -> f64 {
    lin_to_db(value.max(1e-8))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dual_mono_preserves_legacy_wire_format_and_separates_fit_identity() {
        for id in ["pp_amp", "set_amp_rectified"] {
            let mut graph = audivane_protocol::harmonics_system(id).unwrap().to_config();
            let index = graph
                .devices
                .iter()
                .position(|d| {
                    matches!(d.kind, audivane_protocol::HarmonicsDeviceKind::Amplifier(_))
                })
                .unwrap();
            let device = graph.devices[index].id.clone();
            let hash = circuit_fit_hash(&graph, &device).unwrap();
            let audivane_protocol::HarmonicsDeviceKind::Amplifier(amp) =
                &mut graph.devices[index].kind
            else {
                unreachable!()
            };
            let model = &mut amp.circuit.as_mut().unwrap().model;
            let legacy = serde_json::to_string(model).unwrap();
            assert!(!legacy.contains("dual_mono"));
            assert_eq!(
                serde_json::from_str::<CircuitModel>(&legacy).unwrap(),
                *model
            );
            match model {
                CircuitModel::PpPentode(c) => c.dual_mono = true,
                CircuitModel::SeTriode(c) => c.dual_mono = true,
                _ => unreachable!(),
            }
            let dual = serde_json::to_string(model).unwrap();
            assert_eq!(serde_json::from_str::<CircuitModel>(&dual).unwrap(), *model);
            assert_ne!(circuit_fit_hash(&graph, &device).unwrap(), hash);
        }
    }

    #[test]
    fn volume_boundary_uses_the_first_of_nominal_clip_and_wired_reach() {
        let early_clip = VolumeRanges::new(5.0, Some(-6.42));
        assert_eq!(early_clip.clean.last(), Some(&-6.42));
        assert_eq!(early_clip.overdrive.unwrap().first(), Some(&-6.42));

        let no_clip = VolumeRanges::new(5.0, None);
        assert_eq!(no_clip.clean.last(), Some(&0.0));
        assert_eq!(no_clip.overdrive.unwrap().first(), Some(&0.0));

        for top in [-5.0, 0.0] {
            for clip in [None, Some(top), Some(6.0)] {
                let ranges = VolumeRanges::new(top, clip);
                assert_eq!(ranges.clean.last(), Some(&top));
                assert!(ranges.overdrive.is_none());
            }
        }
    }
}
