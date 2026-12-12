//! The under-load readout: simulated tones and a level sweep.

use super::spec::{TubeDynamicsConfig, TubeDynamicsError};
use super::stage::TubeDynamics;
use crate::harmonics::{LEN, READOUT_FLOOR_DB, harmonic_amplitudes};
use crate::{
    Complex64, Stage,
    math::db::{db_to_lin, lin_to_db},
};
use audivane_protocol::HARMONICS_ORDERS;
use std::f64::consts::PI;

/// Cost of simulating one sag/bias layer in a harmonics readout, in tape
/// layers (measured on the readout tones at 96 kHz, presettling included:
/// 0.20 of `tape_master`'s simulation, which is 1.07 by the substep count).
pub(crate) const READOUT_COST: f64 = 0.2;

/// Highest rate the readout tones are simulated at (as the harmonics
/// readout).
const READOUT_MAX_SIM_RATE: f64 = 96_000.0;

/// Settling of a readout tone: this many of the longest time constant, at
/// least `READOUT_MIN_SETTLE_S` and at most `READOUT_MAX_SETTLE_S`.
const READOUT_SETTLE_TAUS: f64 = 8.0;

const READOUT_MIN_SETTLE_S: f64 = 0.5;

const READOUT_MAX_SETTLE_S: f64 = 30.0;

/// Measured length of a readout tone, seconds.
const READOUT_SECONDS: f64 = 0.25;

/// One "under load" point: a steady sine after the envelopes settle, next
/// to the static curve at the same level.
#[derive(Clone, Debug, PartialEq)]
pub struct UnderLoadPoint {
    pub input_dbfs: f64,
    pub freq_hz: f64,
    /// Mean supply rail over the measured window, dB (<= 0).
    pub rail_db: f64,
    /// Mean operating point over the window, fraction of full scale.
    pub bias: f64,
    /// Fundamental under load minus the static curve's, dB (the sag's level
    /// law; both with this stage's output scale).
    pub fundamental_change_db: f64,
    /// H2–H9 of the static curve at this level, dBc (closed form).
    pub static_db: [f64; HARMONICS_ORDERS],
    /// H2–H9 under load, dBc (simulated).
    pub loaded_db: [f64; HARMONICS_ORDERS],
}

/// Under-load readout at `output_rate` for sines at `freq_hz` and each of
/// `levels_dbfs`: the envelopes settle on the steady sine (8 of the longest
/// time constant), then a coherent window is measured. Simulated at most at
/// 96 kHz, as the harmonics readout. Off the audio thread (allocates; tens
/// of ms per point with second-long envelopes).
pub fn under_load(
    config: &TubeDynamicsConfig,
    output_rate: f64,
    freq_hz: f64,
    levels_dbfs: &[f64],
) -> Result<Vec<UnderLoadPoint>, TubeDynamicsError> {
    let rate = output_rate.min(READOUT_MAX_SIM_RATE);
    let stage = TubeDynamics::try_new(
        &TubeDynamicsConfig {
            enabled: true,
            ..config.clone()
        },
        rate,
        1,
    )?;
    if !freq_hz.is_finite() || freq_hz <= 0.0 || 2.0 * freq_hz >= rate {
        return Err(TubeDynamicsError::InvalidParameter(format!(
            "readout frequency {freq_hz} Hz must be below half of {rate} Hz"
        )));
    }
    Ok(levels_dbfs
        .iter()
        .map(|&db| under_load_point(&stage, config, rate, freq_hz, db))
        .collect())
}

fn under_load_point(
    stage: &TubeDynamics,
    config: &TubeDynamicsConfig,
    rate: f64,
    freq: f64,
    level_db: f64,
) -> UnderLoadPoint {
    let amp = db_to_lin(level_db);
    let settle_s = (READOUT_SETTLE_TAUS * config.longest_tau_s())
        .clamp(READOUT_MIN_SETTLE_S, READOUT_MAX_SETTLE_S);
    let tone = simulate_tone(stage, rate, freq, amp, settle_s);
    let h = &tone.harmonics;
    let h1 = h[1].norm();
    let dbc = |v: f64, h1: f64| {
        let db = lin_to_db(v / h1);
        if db.is_finite() {
            db.max(READOUT_FLOOR_DB)
        } else {
            READOUT_FLOOR_DB
        }
    };
    let st = harmonic_amplitudes(config.amplitudes, amp);
    let st1 = st[1].abs();
    UnderLoadPoint {
        input_dbfs: level_db,
        freq_hz: freq,
        rail_db: lin_to_db(tone.mean_rail),
        bias: tone.mean_bias,
        fundamental_change_db: lin_to_db(h1 / (stage.scale * st1)),
        static_db: std::array::from_fn(|i| dbc(st[i + 2].abs(), st1)),
        loaded_db: std::array::from_fn(|i| dbc(h[i + 2].norm(), h1)),
    }
}

/// A simulated tone: complex `[DC, H1, …, H9]` and the mean envelopes.
pub(crate) struct Tone {
    pub(crate) harmonics: [Complex64; LEN],
    pub(crate) mean_rail: f64,
    pub(crate) mean_bias: f64,
}

/// Run a cosine at about `freq` (made coherent with the window) and peak
/// `amp` through a copy of `stage` (reset) for `settle_s`, then measure a
/// window of about [`READOUT_SECONDS`].
pub(crate) fn simulate_tone(
    stage: &TubeDynamics,
    rate: f64,
    freq: f64,
    amp: f64,
    settle_s: f64,
) -> Tone {
    let mut stage = stage.clone();
    stage.reset();
    let cycles = (freq * READOUT_SECONDS).round().max(4.0);
    let n = (cycles * rate / freq).round() as usize;
    let w = 2.0 * PI * cycles / n as f64;
    let settle = (settle_s * rate) as usize;
    // Settle in blocks (no buffer of the whole settling time).
    let mut buf = vec![0.0; 4096];
    let mut i = 0;
    while i < settle {
        let len = buf.len().min(settle - i);
        for (j, s) in buf[..len].iter_mut().enumerate() {
            *s = amp * (w * (i + j) as f64).cos();
        }
        stage.process(&mut [&mut buf[..len]]);
        i += len;
    }
    let (mut sum_d, mut sum_b) = (0.0, 0.0);
    let mut tail = vec![0.0; n];
    for (j, y) in tail.iter_mut().enumerate() {
        let mut s = [amp * (w * (settle + j) as f64).cos()];
        stage.process(&mut [&mut s]);
        *y = s[0];
        let (d, b) = stage.operating_point(0);
        sum_d += d;
        sum_b += b;
    }
    // The window starts at phase w·settle: rotate back to cosine phase.
    let phase0 = w * settle as f64;
    let mut out = [Complex64::new(0.0, 0.0); LEN];
    for (k, slot) in out.iter_mut().enumerate() {
        let kw = w * k as f64;
        let mut acc = Complex64::new(0.0, 0.0);
        for (j, &y) in tail.iter().enumerate() {
            acc += Complex64::from_polar(y, -kw * j as f64);
        }
        let rot = Complex64::from_polar(1.0, -(k as f64) * phase0);
        *slot = acc * rot * if k == 0 { 1.0 } else { 2.0 } / n as f64;
    }
    Tone {
        harmonics: out,
        mean_rail: sum_d / n as f64,
        mean_bias: sum_b / n as f64,
    }
}
