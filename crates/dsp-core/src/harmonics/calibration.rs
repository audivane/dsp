//! The calibration rules of a Harmonics system. The stock push-pull pentode
//! approximations keep their circuit-matched clip above knob zero at Gain 0.
//! See `tests/harmonics/stock_calibration.rs` for the stock checks and regeneration.
//!
//! 1. The Source plays at line level, [`HARMONICS_LINE_PEAK_V`] peak at
//!    digital full scale. A system whose Source sat elsewhere keeps its
//!    drive: the first amplifier after it takes the difference as its input
//!    gain, and a recording device (tape, which plays at the Source's drive)
//!    has its jacks scaled with the Source.
//! 2. The power amp (the last amplifier in the path that is not a
//!    recording device: the one amp protection guards) clips at 0 dB on
//!    the knob at Gain 0 with a full-scale Source on every channel: its
//!    input gain (its sensitivity) places the clip
//!    ([`Harmonics::measure_amp_clip_db`]).
//!    A path that does not compress within the probe's range, even with
//!    [`MAX_RAISE_DB`] more input gain, keeps its gain (no clip to place).
//! 3. Small-signal unity: the path's level against Harmonics off
//!    ([`Harmonics::small_signal_loudness_db`]) is 0 dB on its own load
//!    (the reference load). The terminal load's input reference (the
//!    voltage that plays at digital full scale) carries it, so the output
//!    full scale follows the small-signal level, not the worst case: peaks
//!    of an amp driven past its clip go above it and are the output
//!    limiter's job.

use crate::harmonics::{Harmonics, HarmonicsError};
use crate::{
    Stage,
    math::db::{db_to_lin, lin_to_db},
};
use audivane_protocol::{
    AmpGain, AmpProtection, HARMONICS_LINE_PEAK_V, HarmonicsConfig, HarmonicsDeviceKind,
};

/// Rate the clip is measured at (the circuits' solver rates at playback).
pub const CALIBRATION_RATE: f64 = 96_000.0;
/// How close a calibrated clip sits to 0 dB on the knob, dB.
pub const CLIP_TOLERANCE_DB: f64 = 0.1;
/// How close a calibrated small-signal level sits to Harmonics off, dB
/// (the rule allows 0.5 dB; calibration sets it exactly).
pub const LEVEL_TOLERANCE_DB: f64 = 0.1;
/// The most input gain added to find a clip that the probe misses, dB.
pub const MAX_RAISE_DB: f64 = 24.0;

/// A system's calibration as measured (rules 2 and 3).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Calibration {
    /// Knob level of the power amp's clip at Gain 0, dB (`None`: it does
    /// not compress within the probe's range).
    pub clip_db: Option<f64>,
    /// Level against Harmonics off on small signals, dB.
    pub small_signal_db: f64,
}

/// Device indices along the path, from the Source to the load.
pub fn path_order(config: &HarmonicsConfig) -> Vec<usize> {
    let Some(mut at) = config
        .devices
        .iter()
        .position(|d| matches!(d.kind, HarmonicsDeviceKind::Source))
    else {
        return Vec::new();
    };
    let mut order = vec![at];
    while let Some(edge) = config
        .edges
        .iter()
        .find(|e| e.from.device == config.devices[at].id)
    {
        let Some(next) = config.devices.iter().position(|d| d.id == edge.to.device) else {
            break;
        };
        if order.contains(&next) {
            break;
        }
        order.push(next);
        at = next;
    }
    order
}

fn is_amp(config: &HarmonicsConfig, i: usize) -> bool {
    matches!(config.devices[i].kind, HarmonicsDeviceKind::Amplifier(_))
        && !config.devices[i].is_recording()
}

/// The power amp: the last amplifier in the path that is not a recording
/// device (`None`: no such amplifier).
pub fn power_amp(config: &HarmonicsConfig) -> Option<usize> {
    path_order(config)
        .into_iter()
        .rev()
        .find(|&i| is_amp(config, i))
}

/// The system as the rules measure it: on, the knob fully up, Gain 0 and
/// no amp protection or independent output compensation.
fn as_measured(config: &HarmonicsConfig) -> HarmonicsConfig {
    let mut c = config.clone();
    c.enabled = true;
    c.volume_db = Some(0.0);
    c.amp_gain = AmpGain::Unity;
    c.post_gain_db = 0.0;
    c.amp_protection = AmpProtection::Off;
    c
}

/// The clip with every channel driven (a shared supply sags as it plays).
fn clip_db(config: &HarmonicsConfig) -> Result<Option<f64>, HarmonicsError> {
    let channels = path_order(config)
        .first()
        .map_or(1, |&s| config.devices[s].channels.count as usize)
        .max(1);
    Ok(Harmonics::try_new(&as_measured(config), CALIBRATION_RATE, channels)?.measure_amp_clip_db())
}

/// The level against Harmonics off on small signals as rule 3 measures it,
/// with the stage at `rate`, dB: what the output calibration moves by for
/// the load in use ([`trim_to_load`]). Renders the path for a few seconds:
/// off the audio thread.
pub fn load_level_db(config: &HarmonicsConfig, rate: f64) -> Result<f64, HarmonicsError> {
    Harmonics::small_signal_loudness_db_at(&as_measured(config), rate)
}

/// [`load_level_db`], asking `cancel` between chunks of the render
/// (`None`: cancelled).
pub fn load_level_db_cancellable(
    config: &HarmonicsConfig,
    rate: f64,
    cancel: &dyn Fn() -> bool,
) -> Result<Option<f64>, HarmonicsError> {
    Harmonics::small_signal_level_db_cancellable(&as_measured(config), rate, cancel)
}

/// The level against Harmonics off as [`load_level_db`] measures it, with
/// the output calibration for the load as the chain plays it: a live gain
/// of `gain_db` at the path's end
/// ([`Harmonics::set_load_calibration_db`]). Off the audio thread.
pub fn load_level_with_gain_db(
    config: &HarmonicsConfig,
    rate: f64,
    gain_db: f64,
) -> Result<f64, HarmonicsError> {
    let mut stage = Harmonics::try_new(&as_measured(config), rate, 1)?;
    stage.detach_measurement();
    stage.set_load_calibration_db(gain_db, rate);
    let quiet = db_to_lin(crate::harmonics::SMALL_SIGNAL_KNOB_DB);
    let input: Vec<f64> = crate::level::loudness::stage_loudness_reference_at(rate)
        .iter()
        .map(|x| x * quiet)
        .collect();
    let mut output = input.clone();
    for chunk in output.chunks_mut(4_096) {
        stage.process(&mut [chunk]);
    }
    if let Some(reason) = stage.measurement_failure(&output) {
        return Err(HarmonicsError::Circuit(reason));
    }
    crate::level::loudness::stage_level_change_at(&input, &output, rate)
        .ok_or_else(|| HarmonicsError::Circuit("No measurable output level".into()))
}

/// A steady `freq_hz` tone's RMS level through the path against its input,
/// dB, played [`crate::harmonics::SMALL_SIGNAL_KNOB_DB`] down with the
/// volume fully up and a live calibration gain of `gain_db` at the end:
/// an independent check of the level (no weighting, no gate). Off the
/// audio thread.
pub fn tone_level_db(
    config: &HarmonicsConfig,
    rate: f64,
    gain_db: f64,
    freq_hz: f64,
) -> Result<f64, HarmonicsError> {
    let mut stage = Harmonics::try_new(&as_measured(config), rate, 1)?;
    stage.detach_measurement();
    stage.set_load_calibration_db(gain_db, rate);
    let amp = db_to_lin(crate::harmonics::SMALL_SIGNAL_KNOB_DB);
    let n = rate as usize;
    let input: Vec<f64> = (0..n)
        .map(|i| amp * (std::f64::consts::TAU * freq_hz * i as f64 / rate).sin())
        .collect();
    let mut output = input.clone();
    for chunk in output.chunks_mut(1_024) {
        stage.process(&mut [chunk]);
    }
    let skip = n / 2;
    let rms = |x: &[f64]| (x[skip..].iter().map(|v| v * v).sum::<f64>() / (n - skip) as f64).sqrt();
    Ok(crate::math::db::lin_to_db(rms(&output) / rms(&input)))
}

/// The terminal load: the last device of the path when it is a load.
pub fn terminal_load(config: &HarmonicsConfig) -> Option<usize> {
    path_order(config)
        .last()
        .copied()
        .filter(|&i| matches!(config.devices[i].kind, HarmonicsDeviceKind::Load { .. }))
}

/// `config` with its output calibration moved by `level_db` (the level
/// [`load_level_db`] measured): the terminal load's input reference takes
/// it, as rule 3 sets it, so the level returns to unity.
pub fn trim_to_load(config: &mut HarmonicsConfig, level_db: f64) {
    if let Some(load) = terminal_load(config)
        && let Some(jack) = config.devices[load].inputs.first_mut()
    {
        jack.nominal_peak_v *= db_to_lin(level_db);
    }
}

/// `base` playing into `from`'s load: `from`'s terminal load impedance and
/// response on `base`'s load, which keeps its jack and input reference (the
/// system's calibration), as the app keeps the listener's load across
/// systems. `base` as it is when either has no single-input load.
pub fn with_load_of(base: &HarmonicsConfig, from: &HarmonicsConfig) -> HarmonicsConfig {
    let mut c = base.clone();
    let (Some(to), Some(src)) = (terminal_load(&c), terminal_load(from)) else {
        return c;
    };
    let (to_dev, src_dev) = (&mut c.devices[to], &from.devices[src]);
    if to_dev.inputs.len() != 1 || src_dev.inputs.len() != 1 {
        return c;
    }
    to_dev.inputs[0].impedance = src_dev.inputs[0].impedance.clone();
    let jack = to_dev.inputs[0].id.clone();
    if let (
        HarmonicsDeviceKind::Load { sections },
        HarmonicsDeviceKind::Load { sections: theirs },
    ) = (&mut to_dev.kind, &src_dev.kind)
    {
        *sections = theirs
            .iter()
            .map(|s| audivane_protocol::HarmonicsLoadSection {
                input: jack.clone(),
                ..s.clone()
            })
            .collect();
    }
    c
}

/// Measure a system's clip and small-signal level (renders the path for
/// a few seconds: off the audio thread).
pub fn measure(config: &HarmonicsConfig) -> Result<Calibration, HarmonicsError> {
    Ok(Calibration {
        clip_db: if power_amp(config).is_some() {
            clip_db(config)?
        } else {
            None
        },
        small_signal_db: Harmonics::small_signal_loudness_db(&as_measured(config))?,
    })
}

/// Test fixture: the stock class AB system with its amp at the drive the
/// feedback budget's checks were tuned on (a 1.5 V Source), its clip
/// about 2.5 dB above full scale (the stock calibration puts it at full
/// scale).
#[cfg(test)]
pub(crate) fn class_ab_as_tuned() -> HarmonicsConfig {
    let mut c = audivane_protocol::harmonics_system("class_ab_ss_amp")
        .expect("class AB")
        .to_config();
    if let Some(power) = power_amp(&c)
        && let HarmonicsDeviceKind::Amplifier(amp) = &mut c.devices[power].kind
    {
        amp.input_gain_db = lin_to_db(CLASS_AB_TUNED_SOURCE_V / HARMONICS_LINE_PEAK_V);
    }
    c
}

/// The stock class AB system's Source before the calibration rules, V
/// peak: its amp's drive then.
#[cfg(test)]
const CLASS_AB_TUNED_SOURCE_V: f64 = 1.5;

fn add_input_gain(config: &mut HarmonicsConfig, i: usize, db: f64) {
    if let HarmonicsDeviceKind::Amplifier(amp) = &mut config.devices[i].kind {
        // Rounded to a hundredth of a dB: stored data stays readable.
        amp.input_gain_db = ((amp.input_gain_db + db) * 100.0).round() / 100.0;
    }
}

/// `config` calibrated by the rules (module docs). Renders the path a few
/// times: off the audio thread.
pub fn calibrate(config: &HarmonicsConfig) -> Result<HarmonicsConfig, HarmonicsError> {
    let mut c = config.clone();
    let order = path_order(&c);
    let (Some(&source), Some(&load)) = (order.first(), order.last()) else {
        return Err(HarmonicsError::Circuit(
            "a system needs a source and a load".into(),
        ));
    };
    // Rule 1: the Source at line level, every device at its old drive.
    let old = c.devices[source].outputs[0].nominal_peak_v;
    let ratio = HARMONICS_LINE_PEAK_V / old;
    if (ratio - 1.0).abs() > 1e-9 {
        c.devices[source].outputs[0].nominal_peak_v = HARMONICS_LINE_PEAK_V;
        for &i in &order[1..] {
            if c.devices[i].is_recording() {
                for jack in &mut c.devices[i].inputs {
                    jack.nominal_peak_v *= ratio;
                }
                for jack in &mut c.devices[i].outputs {
                    jack.nominal_peak_v *= ratio;
                }
            } else if is_amp(&c, i) {
                add_input_gain(&mut c, i, -lin_to_db(ratio));
                break;
            }
        }
    }
    // Rule 2: the power amp's clip at 0 dB on the knob.
    if let Some(power) = power_amp(&c) {
        let start = c.clone();
        let mut raised = 0.0;
        let mut placed = false;
        for _ in 0..8 {
            match clip_db(&c)? {
                Some(clip) if clip.abs() < CLIP_TOLERANCE_DB / 4.0 => {
                    placed = true;
                    break;
                }
                Some(clip) => add_input_gain(&mut c, power, clip),
                None if raised < MAX_RAISE_DB => {
                    raised += 6.0;
                    add_input_gain(&mut c, power, 6.0);
                }
                None => break,
            }
        }
        if !placed && clip_db(&c)?.is_none() {
            c = start;
        }
    }
    // Rule 3: small-signal unity on its own load.
    let level = Harmonics::small_signal_loudness_db(&as_measured(&c))?;
    let reference = &mut c.devices[load].inputs[0].nominal_peak_v;
    *reference *= db_to_lin(level);
    Ok(c)
}
