//! Render compiled paths off the audio thread to measure level, clipping and cost.

use super::{Harmonics, HarmonicsError, Path};
use crate::Stage;
use crate::harmonics::volume::protect::{AMP_CLIP_COMPRESSION_DB, AMP_PROTECTION_MARGIN_DB};
use crate::math::db::db_to_lin;
use audivane_protocol::{CircuitSolverRate, HarmonicsConfig};

/// How far below the stage's loudness reference
/// [`Harmonics::small_signal_loudness_db`] plays, dB.
pub const SMALL_SIGNAL_KNOB_DB: f64 = -30.0;

/// Where a wired path's amp clip is measured ([`probe_amp_clip`]): the
/// knob's stage, the rate and channels, and the path's key in the shared
/// cache of results.
#[derive(Clone, Debug)]
pub(in crate::harmonics) struct ClipProbe {
    at: usize,
    rate: f64,
    channels: usize,
    key: std::sync::Arc<str>,
}

impl ClipProbe {
    pub(super) fn new(
        path: &Path<'_>,
        trace: Option<(usize, bool)>,
        at: usize,
        rate: f64,
        channels: usize,
    ) -> Self {
        // The sweep sets the knob itself and runs before protection is
        // added: neither the built volume nor the protection mode moves it.
        let mut plain = path.config.clone();
        plain.volume_db = None;
        plain.amp_protection = audivane_protocol::AmpProtection::Off;
        let key = format!("{plain:?}|{:?}|{trace:?}|{rate}|{channels}", path.order);
        Self {
            at,
            rate,
            channels,
            key: key.into(),
        }
    }

    /// The clip point and the sine's peak at the knob's input
    /// ([`probe_amp_clip`] on `root`, the path this probe belongs to): a
    /// few recent paths' results are kept, so a rebuild for a volume, a
    /// protection or a sweep change never sweeps again.
    pub(in crate::harmonics) fn measure(&self, root: &Harmonics) -> Option<(f64, f64)> {
        use std::sync::{Mutex, OnceLock};
        type Entry = (std::sync::Arc<str>, Option<(f64, f64)>);
        const KEEP: usize = 8;
        static CLIPS: OnceLock<Mutex<Vec<Entry>>> = OnceLock::new();
        let cache = CLIPS.get_or_init(|| Mutex::new(Vec::new()));
        let lock = || cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, clip)) = lock().iter().find(|(k, _)| *k == self.key) {
            return *clip;
        }
        // Not under the lock: a sweep takes a while.
        let clip = probe_amp_clip(root, self.at, self.rate, self.channels);
        let mut kept = lock();
        if !kept.iter().any(|(k, _)| *k == self.key) {
            if kept.len() >= KEEP {
                kept.remove(0);
            }
            kept.push((self.key.clone(), clip));
        }
        clip
    }
}

impl Harmonics {
    /// Set the test drive through the same knob and post-Source overdrive
    /// path as the amp clip probe. Use on a freshly built qualification
    /// stage before rendering any samples.
    #[cfg(feature = "qualification")]
    pub fn set_qualification_drive_db(&mut self, drive_db: f64) {
        self.set_source_clip(true);
        if let Some(clip) = &self.clip_probe {
            let knob = &mut self.series[clip.at];
            knob.set_amp_probe_drive(drive_db, knob.wire_gain.unwrap_or(1.0));
        }
    }

    fn set_amp_probe_drive(&mut self, knob_db: f64, after_knob: f64) {
        self.set_master_volume_db(knob_db.min(0.0));
        self.wire_gain = Some(after_knob * db_to_lin(knob_db.max(0.0)));
    }

    /// The wired path's level against Harmonics off, dB: the K-weighted
    /// level change, without a gate, of the stage's reference signal played
    /// [`SMALL_SIGNAL_KNOB_DB`] down (far below any amp's clipping) with
    /// the volume fully up, that level taken back out. It includes the
    /// output calibration, so it is what an A/B level match needs of a
    /// Harmonics side, wherever its volume sits: level independent while
    /// the amp plays linearly.
    pub fn small_signal_loudness_db(config: &HarmonicsConfig) -> Result<f64, HarmonicsError> {
        Self::small_signal_loudness_db_at(config, crate::level::loudness::STAGE_LOUDNESS_RATE)
    }

    /// [`Self::small_signal_loudness_db`] with the stage at `rate`.
    pub fn small_signal_loudness_db_at(
        config: &HarmonicsConfig,
        rate: f64,
    ) -> Result<f64, HarmonicsError> {
        Self::small_signal_level_db_cancellable(config, rate, &|| false)
            .map(|level| level.unwrap_or(0.0))
    }

    /// [`Self::small_signal_loudness_db_at`], rendered in chunks with
    /// `cancel` asked between them (`None`: cancelled). Off the audio
    /// thread: a few seconds of audio.
    pub fn small_signal_level_db_cancellable(
        config: &HarmonicsConfig,
        rate: f64,
        cancel: &dyn Fn() -> bool,
    ) -> Result<Option<f64>, HarmonicsError> {
        if !config.enabled {
            return Ok(Some(0.0));
        }
        let mut full = config.clone();
        full.volume_db = Some(0.0);
        let mut stage = Self::try_new(&full, rate, 1)?;
        let quiet = db_to_lin(SMALL_SIGNAL_KNOB_DB);
        let input: Vec<f64> = crate::level::loudness::stage_loudness_reference_at(rate)
            .iter()
            .map(|x| x * quiet)
            .collect();
        let mut output = input.clone();
        for chunk in output.chunks_mut(4_096) {
            if cancel() {
                return Ok(None);
            }
            stage.process(&mut [chunk]);
        }
        Ok(Some(crate::level::loudness::stage_level_change_at(
            &input, &output, rate,
        )))
    }

    pub fn loudness_change_db(config: &HarmonicsConfig) -> Result<f64, HarmonicsError> {
        if !config.enabled {
            return Ok(0.0);
        }
        let mut stage = Self::try_new(config, crate::level::loudness::STAGE_LOUDNESS_RATE, 1)?;
        let input = crate::level::loudness::stage_loudness_reference();
        let mut output = input.clone();
        stage.process(&mut [&mut output]);
        Ok(crate::level::loudness::stage_loudness_change(
            &input, &output,
        ))
    }
}

/// The share of one core the stage takes in real time at `rate` (1.0: all
/// of real time) on a short clean multitone, for a config with an active
/// circuit whose solver floor is above Low; `None` otherwise. Such a
/// circuit is refused rather than run below its floor when the machine
/// is too slow for it. Take the fastest of three paced 30 ms runs after a
/// warm-up. A run stops once processing takes `FLOOR_PROBE_CLEARLY_OVER`
/// times its audio, and the probe stops at the first timed run clearly
/// over. The probe has a total wall-clock budget of `FLOOR_PROBE_MAX_RENDER`,
/// including pacing waits. The stage build is outside the budget.
pub fn measure_floor_circuit_share(
    config: &HarmonicsConfig,
    rate: f64,
    channels: usize,
) -> Result<Option<f64>, HarmonicsError> {
    use std::time::{Duration, Instant};

    if !config
        .active_circuits()
        .any(|(_, c)| c.model.min_solver_rate() != CircuitSolverRate::Low)
    {
        return Ok(None);
    }
    const BLOCK: usize = 128;
    let mut stage = Harmonics::try_new(config, rate, channels)?;
    stage.set_master_volume_db(0.0);
    let blocks = ((rate * 0.03) as usize).div_ceil(BLOCK);
    let tone = |i: usize, phase: f64| {
        let t = i as f64 / rate;
        let at = |hz: f64| (std::f64::consts::TAU * hz * t + phase).sin();
        0.25 * at(80.0) + 0.2 * at(700.0) + 0.1 * at(5_100.0)
    };
    let run_seconds = (blocks * BLOCK) as f64 / rate;
    let period = Duration::from_secs_f64(BLOCK as f64 / rate);
    let mut buffers = vec![[0.0; BLOCK]; channels];
    let mut frame = 0;
    let mut best = f64::INFINITY;
    let end = Instant::now() + FLOOR_PROBE_MAX_RENDER;
    for run in 0..4 {
        let mut next_block = Instant::now();
        let mut elapsed = Duration::ZERO;
        let mut rendered = 0;
        for _ in 0..blocks {
            for (channel, buffer) in buffers.iter_mut().enumerate() {
                for (k, sample) in buffer.iter_mut().enumerate() {
                    *sample = tone(frame + k, 0.5 * channel as f64);
                }
            }
            let mut lanes: Vec<&mut [f64]> = buffers.iter_mut().map(|b| &mut b[..]).collect();
            if run > 0 {
                let wait = next_block
                    .min(end)
                    .saturating_duration_since(Instant::now());
                if !wait.is_zero() {
                    std::thread::sleep(wait);
                }
                next_block += period;
            }
            let start = Instant::now();
            if start >= end {
                break;
            }
            stage.process(&mut lanes);
            elapsed += start.elapsed();
            frame += BLOCK;
            rendered += BLOCK;
            if elapsed.as_secs_f64() > FLOOR_PROBE_CLEARLY_OVER * run_seconds {
                break;
            }
        }
        if rendered == 0 {
            break;
        }
        let share = elapsed.as_secs_f64() * rate / rendered as f64;
        let out_of_time = Instant::now() >= end;
        if run > 0 || (out_of_time && best.is_infinite()) {
            best = best.min(share);
        }
        if (run > 0 && share > FLOOR_PROBE_CLEARLY_OVER) || out_of_time {
            break;
        }
    }
    Ok(Some(best))
}

/// A run of [`measure_floor_circuit_share`] that took this many times its
/// audio is clearly over real time: it stops there.
const FLOOR_PROBE_CLEARLY_OVER: f64 = 1.5;

/// Wall-clock budget for one [`measure_floor_circuit_share`] probe after
/// the stage is built. Four runs just under real time fit.
const FLOOR_PROBE_MAX_RENDER: std::time::Duration = std::time::Duration::from_millis(200);

/// The loudest output sample, linear, of a copy of the built path as it
/// plays (the Source clipping at the virtual DAC's full scale), with the
/// knob at its top (0 dB; protection and the gain switch in place), over
/// full-scale material: sines (bass, mid, treble) and squares (hard
/// clipped, broadband: what a loud master's bass can be), each from its
/// onset. It stops once the output passes `stop_above` (linear): the
/// peak so far is then above it. Off the audio thread.
pub(in crate::harmonics) fn probe_output_peak(
    root: &Harmonics,
    at: usize,
    rate: f64,
    channels: usize,
    stop_above: f64,
) -> f64 {
    let mut probe = root.clone();
    probe.set_source_clip(true);
    probe.lift_work_cap();
    let block = 256;
    let mut bufs = vec![vec![0.0; block]; channels];
    let mut loudest = 0.0f64;
    // Squares peak in their first periods (an output transformer's or a
    // coupling cap's tilt on each edge), most in the deep bass: they go
    // first.
    let probes = [
        (20.0, true, 0.1),
        (60.0, true, 0.1),
        (30.0, true, 0.1),
        (80.0, true, 0.1),
        (1_000.0, true, 0.04),
        (50.0, false, 0.08),
        (1_000.0, false, 0.04),
        (10_000.0, false, 0.04),
    ];
    for (hz, square, seconds) in probes {
        if loudest > stop_above {
            break;
        }
        if hz * 2.5 > rate {
            continue;
        }
        probe.reset();
        probe.series[at].set_master_volume_db(0.0);
        let w = std::f64::consts::TAU * hz / rate;
        let total = (seconds * rate).round() as usize;
        let mut done = 0;
        while done < total {
            let n = block.min(total - done);
            for b in &mut bufs {
                for (j, x) in b[..n].iter_mut().enumerate() {
                    let s = (w * (done + j) as f64).sin();
                    *x = if square { s.signum() } else { s };
                }
            }
            let mut chans: Vec<&mut [f64]> = bufs.iter_mut().map(|b| &mut b[..n]).collect();
            for stage in probe.series.iter_mut() {
                stage.process(&mut chans);
            }
            for chan in &chans {
                for &y in chan.iter() {
                    // A path that does not stay finite is not bounded.
                    loudest = loudest.max(if y.is_finite() {
                        y.abs()
                    } else {
                        f64::INFINITY
                    });
                }
            }
            done += n;
        }
    }
    loudest
}

/// The knob level, dB, at which a full-scale 1 kHz sine at the Source drives
/// the path past [`AMP_CLIP_COMPRESSION_DB`] of compression (its fundamental
/// gain against the knob at -36 dB), and the sine's peak at the knob's input.
/// The sweep goes past the knob's top by the protection margin, so an amp
/// that clips just above 0 dB is still protected below it. `None` when it
/// does not compress by then. Runs a copy of the built path as it plays,
/// element by element (off the audio thread).
fn probe_amp_clip(root: &Harmonics, at: usize, rate: f64, channels: usize) -> Option<(f64, f64)> {
    const STEP_DB: f64 = 2.0;
    const FROM_DB: f64 = -36.0;
    let mut probe = root.clone();
    // The path as it plays: the Source clips at the virtual DAC's full
    // scale. Past the knob's top the probe raises the gain after the
    // Source instead (the amp's input, as the knob would), so the virtual
    // DAC's clip never counts as the amp's. It measures the amp, not
    // playback's real-time cap.
    probe.set_source_clip(true);
    probe.lift_work_cap();
    let after_knob = probe.series[at].wire_gain.unwrap_or(1.0);
    probe.reset();
    let w = std::f64::consts::TAU * 1000.0 / rate;
    let settle = (0.03 * rate).round() as usize;
    let measure = (0.02 * rate).round() as usize;
    let block = 256;
    let mut bufs = vec![vec![0.0; block]; channels];
    let mut t = 0usize;
    let mut reference = None;
    let mut last: Option<(f64, f64)> = None;
    let to_db = AMP_PROTECTION_MARGIN_DB + STEP_DB;
    let steps = ((to_db - FROM_DB) / STEP_DB).round() as usize;
    for step in 0..=steps {
        let knob_db = FROM_DB + STEP_DB * step as f64;
        probe.series[at].set_amp_probe_drive(knob_db, after_knob);
        let (mut re, mut im, mut in_peak) = (0.0f64, 0.0f64, 0.0f64);
        let mut done = 0;
        while done < settle + measure {
            let n = block.min(settle + measure - done);
            for b in &mut bufs {
                for (j, x) in b[..n].iter_mut().enumerate() {
                    *x = (w * (t + j) as f64).sin();
                }
            }
            let mut chans: Vec<&mut [f64]> = bufs.iter_mut().map(|b| &mut b[..n]).collect();
            for (e, stage) in probe.series.iter_mut().enumerate() {
                if e == at && done + n > settle {
                    for x in chans[0].iter() {
                        in_peak = in_peak.max(x.abs());
                    }
                }
                stage.process(&mut chans);
            }
            for (j, &y) in chans[0].iter().enumerate() {
                if done + j >= settle && y.is_finite() {
                    let ph = w * (t + j) as f64;
                    re += y * ph.cos();
                    im += y * ph.sin();
                }
            }
            done += n;
            t += n;
        }
        let amp = 2.0 * re.hypot(im) / measure as f64;
        if amp <= 0.0 || !amp.is_finite() {
            return None;
        }
        let gain_db = crate::math::db::lin_to_db(amp) - knob_db;
        let reference = *reference.get_or_insert(gain_db);
        let compression = reference - gain_db;
        if compression >= AMP_CLIP_COMPRESSION_DB {
            // Interpolated between this step and the last.
            let clip_db = match last {
                Some((prev_db, prev_c)) if compression > prev_c => {
                    prev_db + STEP_DB * (AMP_CLIP_COMPRESSION_DB - prev_c) / (compression - prev_c)
                }
                _ => knob_db,
            };
            // The knob's input does not depend on the knob.
            return Some((clip_db, in_peak));
        }
        last = Some((knob_db, compression));
    }
    None
}
