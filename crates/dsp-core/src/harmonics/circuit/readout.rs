//! Readouts of a stage running its circuit: simulated from the same solver
//! as playback, off the audio thread.
//!
//! Every tone (the readout points, the level sweep, the sweep against
//! frequency) runs through playback's own path at the output rate (the
//! resampling, the budget, the drive and its makeup, the clamp: `Channel::out`)
//! from the settled rest, after `Built::settle_s` for the coupling,
//! bypass and supply networks to settle, and is measured over whole cycles
//! (`coherent_dft`); orders past the output's Nyquist are dropped. With a
//! mains-fed supply the same path at rest runs beside it and its output
//! (the circuit's own hum) is taken out first. The tones run in parallel
//! on `super::sim_threads` threads and the whole readout is cached by the
//! circuit, the load, the rate, the drive and the sweeps. The aliasing is
//! measured through the real path at the output rate (resampling included,
//! `crate::harmonics::readouts::alias`); the level change runs the loudness
//! reference through the real path at its rate.

use super::channel::Channel;
use super::{Built, follow_plan, load_ref, par_map};
use crate::harmonics::{
    Harmonics, HarmonicsAnalysisConfig, HarmonicsError, READOUT_FLOOR_DB, READOUT_FREQS_HZ,
    READOUT_LEVELS_DBFS, READOUT_SWEEP_FREQS_HZ, ReadoutSweeps, SWEEP_STEP_DB, SWEEP_STEPS,
    ToneSpectrum, coherent_dft, spectrum_point, tone_signal,
};
use crate::level::loudness::{
    STAGE_LOUDNESS_RATE, stage_loudness_change, stage_loudness_reference,
};
use crate::{
    Complex64, Stage,
    math::db::{db_to_lin, lin_to_db},
};
use audivane_protocol::LoadRef;
use audivane_protocol::ipc::{HarmonicsReadout, HarmonicsReadoutPoint};
use audivane_protocol::output_stage::load_preset;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// Measured length of a readout tone, s (at least 4 cycles).
const MEASURE_S: f64 = 0.1;
/// Fade-in of a readout tone, s.
const FADE_S: f64 = 0.02;
/// Readouts and level changes the caches keep.
const CACHE_ENTRIES: usize = 24;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

type Cache<T> = Mutex<Option<HashMap<String, T>>>;
static READOUTS: Cache<Arc<HarmonicsReadout>> = Mutex::new(None);
static LEVELS: Cache<f64> = Mutex::new(None);
static GRIDS: Cache<Arc<Vec<HarmonicsReadoutPoint>>> = Mutex::new(None);

fn get<T: Clone>(c: &Cache<T>, key: &str) -> Option<T> {
    lock(c).as_ref().and_then(|m| m.get(key).cloned())
}

fn put<T>(c: &Cache<T>, key: String, v: T) {
    let mut g = lock(c);
    let m = g.get_or_insert_with(HashMap::new);
    if m.len() >= CACHE_ENTRIES {
        m.clear();
    }
    m.insert(key, v);
}

/// Empty the readout caches and the built circuits.
pub fn clear_caches() {
    *lock(&READOUTS) = None;
    *lock(&LEVELS) = None;
    *lock(&GRIDS) = None;
    super::clear_cache();
}

/// The drive the config is built at, linear (1: the follow is off).
fn drive_gain(config: &HarmonicsAnalysisConfig) -> f64 {
    follow_plan(config).map_or(1.0, |p| p.start)
}

fn key(config: &HarmonicsAnalysisConfig, rate: f64, extra: &str) -> String {
    let dc_block = config.dc_block;
    let layers = config.active_rectified_set().map(|_| {
        (
            &config.layers,
            config.dc_block,
            crate::harmonics::follow::cache_key(config),
        )
    });
    format!(
        "{:?}|{:?}|{rate}|{dc_block}|{:?}|{layers:?}|{extra}",
        config.active_rectified_set(),
        load_ref(config),
        follow_plan(config),
    )
}

fn built_for(config: &HarmonicsAnalysisConfig, rate: f64) -> Result<Arc<Built>, HarmonicsError> {
    if let Some((_, layer)) = config.active_rectified_set() {
        crate::harmonics::validate_supply_links(config).map_err(HarmonicsError::InvalidLevel)?;
        return super::built_rectified_set(
            &layer.model,
            &load_ref(config),
            rate,
            super::gain_range(follow_plan(config)),
        )
        .map_err(HarmonicsError::Circuit);
    }
    Err(HarmonicsError::Circuit("no active circuit".into()))
}

/// The steady-state complex amplitudes `[DC, H1, ..., H15]` of the stage's
/// output for `amp cos(2 pi freq t)` at drive `g`, at `output_rate`, through
/// playback's own path (module docs).
pub(crate) fn tone(b: &Built, output_rate: f64, freq: f64, amp: f64, g: f64) -> ToneSpectrum {
    let (mut buf, settle, n, w, _) = tone_signal(output_rate, freq, amp, b.settle_s, MEASURE_S);
    let fade = ((FADE_S * output_rate) as usize).min(settle);
    for (i, x) in buf.iter_mut().enumerate().take(fade) {
        *x *= 0.5 - 0.5 * (std::f64::consts::PI * i as f64 / fade as f64).cos();
    }
    let mut ch = Channel::new(b);
    // The same path at rest beside it: its output (the circuit's own hum)
    // is taken out, so a mains harmonic is not read as the tone's.
    let mut rest = b.hum.is_some().then(|| Channel::new(b));
    let out: Vec<f64> = buf
        .iter()
        .map(|&x| {
            let y = ch.out(b, x, g, g);
            y - rest.as_mut().map_or(0.0, |r| r.out(b, 0.0, g, g))
        })
        .collect();
    harmonics(&out[settle..], n, w, output_rate)
}

pub(crate) fn mixed_tone(stage: &Harmonics, rate: f64, freq: f64, amp: f64) -> ToneSpectrum {
    let (mut buf, settle, n, w, _) =
        tone_signal(rate, freq, amp, stage.readout_settle_s(), MEASURE_S);
    let mut stage = stage.clone();
    let rest = stage.has_circuit_hum().then(|| {
        let mut quiet = vec![0.0; buf.len()];
        stage.clone().process(&mut [&mut quiet]);
        quiet
    });
    stage.process(&mut [&mut buf]);
    if let Some(rest) = rest {
        for (y, hum) in buf.iter_mut().zip(rest) {
            *y -= hum;
        }
    }
    harmonics(&buf[settle..], n, w, rate)
}

fn harmonics(out: &[f64], n: usize, w: f64, output_rate: f64) -> ToneSpectrum {
    let mut h = coherent_dft(out, n, w);
    let f_coh = w * output_rate / std::f64::consts::TAU;
    for (k, y) in h.iter_mut().enumerate().skip(1) {
        if k as f64 * f_coh > 0.5 * output_rate {
            *y = Complex64::new(0.0, 0.0);
        }
    }
    h
}

fn load_name(load: LoadRef) -> String {
    match load {
        LoadRef::Archetype { id } => load_preset(&id).map_or(id, |p| p.name.clone()),
        LoadRef::Curve(curve) => curve.name,
        LoadRef::Resistor { ohm } => format!("{ohm} Ω resistor"),
    }
}

/// The readout of `config`'s active rectified-SET layer at `output_rate`.
/// Off the audio thread; cached.
pub fn readout(
    config: &HarmonicsAnalysisConfig,
    output_rate: f64,
    sweeps: Option<ReadoutSweeps>,
) -> Result<HarmonicsReadout, HarmonicsError> {
    let k = key(config, output_rate, &format!("{sweeps:?}"));
    if let Some(r) = get(&READOUTS, &k) {
        return Ok((*r).clone());
    }
    let g = drive_gain(config);
    let mixed = (config.active_rectified_set().is_some()
        && config.active_layers().filter(|l| l.amount() > 0.0).count() > 1)
        .then(|| Harmonics::try_analysis(config, output_rate, 1))
        .transpose()?;
    let b = mixed
        .is_none()
        .then(|| built_for(config, output_rate))
        .transpose()?;
    let mut tones: Vec<(f64, f64)> = Vec::new();
    for &level in &READOUT_LEVELS_DBFS {
        for &freq in &READOUT_FREQS_HZ {
            tones.push((freq, level));
        }
    }
    let mut grids = vec![("points".to_string(), tones)];
    let s = sweeps.unwrap_or_default();
    if sweeps.is_some() {
        let mut tones = Vec::new();
        for freq in s.level_freqs() {
            for step in SWEEP_STEPS {
                tones.push((freq, f64::from(step) * SWEEP_STEP_DB));
            }
        }
        grids.push((format!("level:{:?}", s.level_sweep_hz), tones));
        let mut tones = Vec::new();
        for level in s.freq_levels() {
            for &freq in &READOUT_SWEEP_FREQS_HZ {
                tones.push((freq, level));
            }
        }
        grids.push((format!("freq:{:?}", s.freq_sweep_dbfs), tones));
    }
    let mut missing = Vec::new();
    let results: Vec<_> = grids
        .into_iter()
        .map(|(name, tones)| {
            let k = key(config, output_rate, &name);
            match get(&GRIDS, &k) {
                Some(points) => (k, Ok(points)),
                None => {
                    let start = missing.len();
                    missing.extend(tones);
                    (k, Err(start..missing.len()))
                }
            }
        })
        .collect();
    let (measured, (level_change_db, aliasing, small_signal_gain_db)) = std::thread::scope(|sc| {
        let side = sc.spawn(|| -> Result<_, HarmonicsError> {
            let stage = Harmonics::try_analysis(config, output_rate, 1)?;
            let aliasing =
                crate::harmonics::readouts::alias::measure_cached(config, &stage, output_rate);
            let amp = db_to_lin(-60.0);
            let quiet = mixed_tone(&stage, output_rate, 1_000.0, amp);
            let gain = lin_to_db(quiet[1].norm() / amp);
            Ok((
                loudness_change_db(config).map_err(HarmonicsError::Circuit)?,
                aliasing,
                if gain.is_finite() {
                    gain.max(READOUT_FLOOR_DB)
                } else {
                    READOUT_FLOOR_DB
                },
            ))
        });
        let points: Vec<HarmonicsReadoutPoint> = par_map(missing.len(), |i| {
            let (freq, level) = missing[i];
            let amp = db_to_lin(level);
            let h = mixed.as_ref().map_or_else(
                || {
                    tone(
                        b.as_ref().expect("standalone circuit"),
                        output_rate,
                        freq,
                        amp,
                        g,
                    )
                },
                |stage| mixed_tone(stage, output_rate, freq, amp),
            );
            spectrum_point(level, freq, amp, &h, &[], output_rate)
        });
        let side = side.join().unwrap_or_else(|p| std::panic::resume_unwind(p));
        side.map(|s| (points, s))
    })?;
    let mut grids = results.into_iter().map(|(k, grid)| match grid {
        Ok(points) => (*points).clone(),
        Err(range) => {
            let points = measured[range].to_vec();
            put(&GRIDS, k, Arc::new(points.clone()));
            points
        }
    });
    let points = grids.next().unwrap_or_default();
    let sweep = grids.next().unwrap_or_default();
    let freq_sweep = grids.next().unwrap_or_default();
    let drive_follow = crate::harmonics::follow::drive_readout(config);
    let r = HarmonicsReadout {
        rate_hz: output_rate,
        solver_rate_hz: mixed
            .as_ref()
            .and_then(Harmonics::last_circuit)
            .map(super::CircuitStage::circuit_rate)
            .or_else(|| b.as_ref().map(|b| b.circuit_rate)),
        level_vs_off_db: level_change_db,
        peak_gain_db: mixed.as_ref().map_or_else(
            || lin_to_db(b.as_ref().expect("standalone circuit").bound),
            Harmonics::peak_gain_db,
        ),
        small_signal_gain_db,
        aliasing,
        below_clean_rate: Vec::new(),
        bias_limited: mixed.as_ref().map_or_else(Vec::new, |stage| {
            stage
                .bias_limits()
                .into_iter()
                .map(
                    |(layer, depth, reach)| audivane_protocol::ipc::HarmonicsBiasLimit {
                        layer: layer as u32,
                        depth,
                        reach,
                    },
                )
                .collect()
        }),
        clipping: Vec::new(),
        points,
        sweep,
        freq_sweep,
        under_load: Vec::new(),
        output_stage: None,
        circuit_load: Some(load_name(load_ref(config))),
        drive_follow,
        amp_protection_db: None,
        amp_clip_db: None,
    };
    put(&READOUTS, k, Arc::new(r.clone()));
    Ok(r)
}

/// The level change on music: the loudness reference through the real path
/// (resampling included) at its rate. Cached.
pub fn loudness_change_db(config: &HarmonicsAnalysisConfig) -> Result<f64, String> {
    let k = key(config, STAGE_LOUDNESS_RATE, "level");
    if let Some(l) = get(&LEVELS, &k) {
        return Ok(l);
    }
    let mut stage =
        Harmonics::try_analysis(config, STAGE_LOUDNESS_RATE, 1).map_err(|e| e.to_string())?;
    let input = stage_loudness_reference();
    let mut out = input.clone();
    for c in out.chunks_mut(1024) {
        stage.process(&mut [c]);
    }
    let lat = stage.latency_frames();
    out.drain(..lat.min(out.len()));
    out.resize(input.len(), 0.0);
    let l = stage_loudness_change(&input, &out);
    put(&LEVELS, k, l);
    Ok(l)
}

impl super::CircuitStage {
    /// A readout tone's settle, s.
    pub(crate) fn settle_s(&self) -> f64 {
        self.built.settle_s
    }
}
