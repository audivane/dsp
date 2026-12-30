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
    pub(super) at: usize,
    rate: f64,
    channels: usize,
    key: std::sync::Arc<str>,
}

// None means the sweep completed cleanly without a crossing. A failed
// measurement cannot authorize protection, even on a cache hit.
type ClipResult = Result<Option<(f64, f64)>, ()>;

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
        plain.post_gain_db = 0.0;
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
    pub(in crate::harmonics) fn measure(&self, root: &Harmonics) -> ClipResult {
        self.sweep(root).0
    }

    /// The protection result and whether the entire calibration sweep
    /// completed. A shorter clean custom sweep can establish standby,
    /// but cannot justify increasing drive to find a crossing.
    fn sweep(&self, root: &Harmonics) -> (ClipResult, bool) {
        use std::sync::{Mutex, OnceLock};
        type Entry = (std::sync::Arc<str>, (ClipResult, bool));
        const KEEP: usize = 8;
        static CLIPS: OnceLock<Mutex<Vec<Entry>>> = OnceLock::new();
        let cache = CLIPS.get_or_init(|| Mutex::new(Vec::new()));
        let lock = || cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, clip)) = lock().iter().find(|(k, _)| *k == self.key) {
            return *clip;
        }
        // Not under the lock: a sweep takes a while.
        let mut complete = true;
        let result = probe_amp_clip(root, self.at, self.rate, self.channels, &mut complete);
        let clip = (result, complete);
        let mut kept = lock();
        if !kept.iter().any(|(k, _)| *k == self.key) {
            if kept.len() >= KEEP {
                let _ = kept.remove(0);
            }
            kept.push((self.key.clone(), clip));
        }
        clip
    }

    pub(super) fn calibration(&self, root: &Harmonics) -> Result<Option<f64>, ()> {
        match self.sweep(root) {
            (Ok(crossing), true) => Ok(crossing.map(|(db, _)| db)),
            _ => Err(()),
        }
    }
}

impl Harmonics {
    /// Qualify feedback once from the original source, before any device
    /// overwrites the block with jack voltages. Probe renders stay inline.
    pub(super) fn prepare_probe_block(&mut self, chans: &[&mut [f64]]) {
        let scale = self.feedback_source_scale();
        self.prepare_feedback_block(&mut || true, chans, scale);
    }

    /// A custom reconstruction can hit its second clamp without any
    /// solver-rate guard tick. Check both lanes before the outgoing pad
    /// can hide it, also when there is no knob sweep.
    pub(super) fn finish_probe_block(&mut self, chans: &mut [&mut [f64]]) -> Result<(), ()> {
        if let Some(c) = self.circuit.as_deref()
            && c.is_custom()
            && chans
                .iter()
                .any(|ch| ch.iter().any(|y| y.abs() >= c.bound()))
        {
            return Err(());
        }
        self.process_output(chans);
        Ok(())
    }

    /// The feedback solver deliberately renders overloaded rails on
    /// held and skipped ticks. This is part of its loaded clip sound.
    /// It can establish a crossing, never a clean sweep or quiet gain.
    /// Custom guards, resets and work-cap denials always invalidate a run.
    pub(super) fn clip_render_failed(&mut self, allow_rail: bool) -> bool {
        let mut failed = false;
        self.for_each_circuit_mut(&mut |c| {
            let stats = c.solve_stats();
            let rail = allow_rail && c.has_feedback() && stats.clipped > 0;
            failed |= c.custom_muted()
                || (c.is_custom() && (stats.clipped > 0 || c.custom_drive_stats().0 > 0))
                || (!rail && (stats.failed > 0 || stats.skipped > 0))
                || stats.resets > 0
                || stats.cap_denials > 0;
        });
        failed
    }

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
        stage.detach_measurement();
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
        if let Some(reason) = stage.measurement_failure(&output) {
            return Err(HarmonicsError::Circuit(reason));
        }
        crate::level::loudness::stage_level_change_at(&input, &output, rate)
            .map(Some)
            .ok_or_else(|| HarmonicsError::Circuit("No measurable output level".into()))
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
    probe.for_each_circuit_mut(&mut super::CircuitStage::detach_custom_latch);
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

/// Custom paths use the lowest crossing in knob volts. A clean tone
/// without a crossing contributes no bound. A failed render invalidates
/// the whole measurement, including any earlier crossings.
fn probe_amp_clip(
    root: &Harmonics,
    at: usize,
    rate: f64,
    channels: usize,
    complete: &mut bool,
) -> ClipResult {
    let mut probe = root.clone();
    // The crossing itself determines the playback drive calibration.
    // Start from the same uncalibrated root even on a later cache miss.
    probe.source_drive = 1.0;
    probe.series[at].protect = None;
    let mut custom = false;
    for (index, stage) in probe.series.iter_mut().enumerate() {
        stage.for_each_circuit_mut(&mut |c| {
            if c.is_custom() {
                custom = true;
                c.detach_custom_latch();
            }
        });
        if custom && index <= at {
            return Err(());
        }
    }
    if !custom {
        return sweep_tone(probe, at, rate, channels, 1000.0, None, complete);
    }
    if rate <= 12_000.0 {
        return Err(());
    }
    // The limiter acts after the pot. Measure the amplifier with a
    // calibrated gain here: a loaded pot's position-dependent treble loss
    // is passive attenuation and must not count as compression.
    probe.series[at].pot = None;
    let sweep = |extra, complete: &mut bool| {
        custom_clip(|hz| sweep_tone(probe.clone(), at, rate, channels, hz, Some(extra), complete))
    };
    // The normal +4 dB sweep includes overdrive beyond the knob.
    // If it fails, a separate clean sweep past the protection margin
    // can establish standby only. Never use a partial crossing.
    let measured = match sweep(4.0, complete) {
        Ok(result) => result,
        Err(()) => {
            *complete = false;
            return match sweep(2.0, complete) {
                Ok(None) => Ok(None),
                _ => Err(()),
            };
        }
    };
    if measured.is_some() {
        return Ok(measured);
    }
    // All tones are clean beyond maximum playback. An optional higher
    // drive probe can locate extra headroom for sensitivity calibration.
    // A failed extension supplies no threshold.
    Ok(sweep(12.0, complete).unwrap_or_else(|()| {
        *complete = false;
        None
    }))
}

fn custom_clip(mut sweep: impl FnMut(f64) -> Result<Option<(f64, f64)>, ()>) -> ClipResult {
    let mut earliest = f64::INFINITY;
    let mut volts = f64::INFINITY;
    for hz in [100.0, 1000.0, 6000.0] {
        if let Some((db, peak)) = sweep(hz)? {
            let v = peak * db_to_lin(db);
            if !v.is_finite() || v <= 0.0 {
                return Err(());
            }
            earliest = earliest.min(db);
            volts = volts.min(v);
        }
    }
    // The earliest knob crossing controls the marker and whether the
    // limiter engages. The lowest voltage independently sets its ceiling.
    // Return the equivalent pre-knob peak expected by the shared builder.
    Ok(earliest
        .is_finite()
        .then(|| (earliest, volts / db_to_lin(earliest))))
}

/// Each tone has its own -36 dB reference and a coherent 20 ms window.
fn sweep_tone(
    mut probe: Harmonics,
    at: usize,
    rate: f64,
    channels: usize,
    hz: f64,
    custom_top_db: Option<f64>,
    complete: &mut bool,
) -> ClipResult {
    let custom = custom_top_db.is_some();
    const STEP_DB: f64 = 2.0;
    const FROM_DB: f64 = -36.0;
    // The path as it plays: the Source clips at the virtual DAC's full
    // scale. Past the knob's top the probe raises the gain after the
    // Source instead (the amp's input, as the knob would), so the virtual
    // DAC's clip never counts as the amp's. It measures the amp, not
    // playback's real-time cap.
    probe.set_source_clip(true);
    probe.lift_work_cap();
    let after_knob = probe.series[at].wire_gain.unwrap_or(1.0);
    probe.reset();
    let w = std::f64::consts::TAU * hz / rate;
    let settle = (0.03 * rate).round() as usize;
    let measure = (0.02 * rate).round() as usize;
    let block = 256;
    let mut bufs = vec![vec![0.0; block]; channels];
    let mut t = 0usize;
    let mut reference = None;
    let mut last: Option<(f64, f64)> = None;
    let to_db = custom_top_db.unwrap_or(AMP_PROTECTION_MARGIN_DB + STEP_DB);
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
            probe.prepare_probe_block(&chans);
            for (e, stage) in probe.series.iter_mut().enumerate() {
                if e == at && done + n > settle {
                    for x in chans[0].iter() {
                        in_peak = in_peak.max(x.abs());
                    }
                }
                stage.process_layers_with_circuit_workers(&mut chans, false, false);
                stage.finish_probe_block(&mut chans)?;
            }
            if chans.iter().any(|ch| ch.iter().any(|y| !y.is_finite())) {
                *complete = false;
                if custom {
                    return Err(());
                }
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
        if probe.clip_render_failed(!custom && step > 0) || !in_peak.is_finite() || in_peak <= 0.0 {
            *complete = false;
            if custom {
                return Err(());
            }
        }
        let amp = 2.0 * re.hypot(im) / measure as f64;
        if amp <= 0.0 || !amp.is_finite() {
            return Err(());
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
            return Ok(Some((clip_db, in_peak)));
        }
        last = Some((knob_db, compression));
    }
    *complete &= !probe.clip_render_failed(false);
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feedback_sweep_replays_the_unprotected_build_after_calibration() {
        let mut config = audivane_protocol::harmonics_system("tube_pre_ss_power")
            .unwrap()
            .to_config();
        config.enabled = true;
        config.amp_protection = audivane_protocol::AmpProtection::Limiter;
        config.volume_db = Some(0.);
        let stage = Harmonics::try_new(&config, 48_000., 2).unwrap();
        let at = stage.clip_probe.as_ref().unwrap().at;
        let mut complete = true;
        let (db, _) = probe_amp_clip(&stage, at, 48_000., 2, &mut complete)
            .unwrap()
            .unwrap();
        assert!(complete);
        assert_eq!(stage.amp_clip_db(), Some(db));
    }

    #[test]
    fn custom_clip_tracks_the_earliest_knob_crossing_and_lowest_voltage_independently() {
        let mut tones = Vec::new();
        let clip = custom_clip(|hz| {
            tones.push(hz);
            Ok(match hz as usize {
                100 => Some((-6.0, 2.0)),
                1000 => None,
                6000 => Some((2.0, 0.4)),
                _ => unreachable!(),
            })
        });
        assert_eq!(tones, [100.0, 1000.0, 6000.0]);
        let (db, peak) = clip.unwrap().unwrap();
        assert_eq!(db, -6.0);
        assert!((peak * db_to_lin(db) - 0.4 * db_to_lin(2.0)).abs() < 1e-12);
    }
}
