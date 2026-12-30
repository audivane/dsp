//! Fit and read out devices in the context of their compiled wiring.

use super::{Path, WiringTrace, empty, fit_config};
use crate::harmonics::circuit::CircuitStage;
use crate::harmonics::{Harmonics, HarmonicsError, ReadoutSweeps};
use crate::math::db::db_to_lin;
use audivane_protocol::ipc::{CustomCircuitReadout, CustomSignedPoint, CustomSolverCounts};
use audivane_protocol::{
    HarmonicsApproximation, HarmonicsCircuitModel, HarmonicsConfig, HarmonicsDevice,
    HarmonicsDeviceKind, HarmonicsLayer, HarmonicsModelKind, LoadRef,
};

impl Harmonics {
    /// The config indices of the layers this stage plays through a clip
    /// core (not a crossover alone), in its chain too.
    fn clip_core_layers(&self, out: &mut Vec<usize>) {
        for group in &self.groups {
            if let crate::harmonics::layer::dispatch::LayerGroup::Clip(group) = group {
                for (core, &index) in group.cores.iter().zip(&group.indices) {
                    if !core.is_crossover_only() {
                        out.push(index);
                    }
                }
            }
        }
        for stage in &self.series {
            stage.clip_core_layers(out);
        }
    }
}

/// `config` built at the master volume `volume_db`: the stage starts there
/// and a readout is taken there.
pub fn at_wiring_volume(config: &HarmonicsConfig, volume_db: f64) -> HarmonicsConfig {
    let mut config = config.clone();
    // A level that is not finite holds the one the config was built at.
    if volume_db.is_finite() {
        config.volume_db = Some(volume_db);
    }
    config
}

/// Gain to put the selected stock curve at its edge for a full-scale
/// recording, with the volume fully open and the amp gain switch at unity.
pub fn stock_curve_input_gain_db(
    config: &HarmonicsConfig,
    id: &str,
    rate: f64,
) -> Result<f64, String> {
    let mut config = config.clone();
    config.enabled = true;
    config.volume_db = Some(0.0);
    config.amp_gain = audivane_protocol::AmpGain::Unity;
    config.amp_protection = audivane_protocol::AmpProtection::Off;
    let device = config
        .devices
        .iter_mut()
        .find(|device| device.id == id)
        .ok_or_else(|| format!("no Harmonics device {id:?}"))?;
    let HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind else {
        return Err("the device is not an amplifier".into());
    };
    let Some(fit) = amp
        .approximation
        .as_mut()
        .filter(|fit| fit.circuit_fit.is_none())
    else {
        return Err("the amplifier has no stock approximation".into());
    };
    let [HarmonicsLayer::Chebyshev(curve)] = fit.layers.as_slice() else {
        return Err("the approximation must have one Chebyshev curve".into());
    };
    let edge_db = -curve.drive_db;
    fit.input_gain_db = Some(0.0);
    amp.active_model = HarmonicsModelKind::Approximation;
    let channels = device.channels.count as usize;
    let path = Path::new(&config)?;
    let device = config
        .devices
        .iter()
        .find(|device| device.id == id)
        .unwrap();
    let prefix = Harmonics::compile_wiring(&path, rate, channels, Some(WiringTrace::Input(id)))
        .map_err(|err| err.to_string())?;
    let gain_db = edge_db - prefix.input_reach_db(device);
    if !gain_db.is_finite() {
        return Err("the wired input level could not be determined".into());
    }
    let range = audivane_protocol::HARMONICS_INPUT_GAIN_DB;
    Ok(((gain_db * 100.0).floor() / 100.0).clamp(*range.start(), *range.end()))
}

pub fn wiring_readout(
    config: &HarmonicsConfig,
    rate: f64,
    sweeps: Option<ReadoutSweeps>,
) -> Result<audivane_protocol::ipc::HarmonicsReadout, HarmonicsError> {
    use crate::harmonics::readouts::{
        READOUT_FREQS_HZ, READOUT_LEVELS_DBFS, READOUT_SWEEP_FREQS_HZ, SWEEP_STEP_DB, SWEEP_STEPS,
    };
    use audivane_protocol::ipc::{HarmonicsBiasLimit, HarmonicsCleanRate, HarmonicsReadout};
    use std::sync::{Mutex, OnceLock};
    type Cached = Option<(String, Option<ReadoutSweeps>, HarmonicsReadout)>;
    static CACHE: OnceLock<Mutex<Cached>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(None));
    if let Some(sweeps) = sweeps {
        sweeps.validate()?;
    }
    let key = format!("{config:?}|{rate}");
    // No sweep and a sweep at the default tones are distinct requests.
    let level_key = |s: Option<ReadoutSweeps>| s.map(|s| s.level_sweep_hz);
    let freq_key = |s: Option<ReadoutSweeps>| s.map(|s| s.freq_sweep_dbfs.map(f64::to_bits));
    let previous = cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .filter(|(k, _, _)| *k == key)
        .map(|(_, old, data)| {
            let level_changed = level_key(*old) != level_key(sweeps);
            let freq_changed = freq_key(*old) != freq_key(sweeps);
            (level_changed, freq_changed, data.clone())
        });
    if let Some((false, false, data)) = previous {
        return Ok(data);
    }
    let save = |data: HarmonicsReadout| {
        *cache.lock().unwrap_or_else(|e| e.into_inner()) = Some((key, sweeps, data.clone()));
        Ok(data)
    };
    let path = Path::new(config).map_err(HarmonicsError::Circuit)?;
    let stage = Harmonics::compile_wiring(&path, rate, 1, None)?;
    let has_dynamics = stage.dynamic_layers() > 0;
    let mut rest = config.clone();
    for device in &mut rest.devices {
        if let HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind
            && let Some(fit) = &mut amp.approximation
        {
            fit.pp_supply = None;
            for layer in &mut fit.layers {
                if let HarmonicsLayer::Chebyshev(curve) = layer {
                    curve.sag = None;
                    curve.bias = None;
                    curve.shared_supply = None;
                }
            }
        }
    }
    let resting = has_dynamics
        .then(|| Harmonics::try_new(&rest, rate, 1))
        .transpose()?;
    // Every grid's tones in one batch on the worker threads, the longest
    // first, so no grid waits on another's slowest tone.
    let measure = |grids: &[(&Harmonics, &[(f64, f64)])]| {
        let jobs: Vec<(&Harmonics, f64, f64)> = grids
            .iter()
            .flat_map(|&(stage, tones)| tones.iter().map(move |&(hz, level)| (stage, hz, level)))
            .collect();
        let mut order: Vec<usize> = (0..jobs.len()).collect();
        order.sort_by(|&a, &b| {
            crate::harmonics::circuit::readout::tone_seconds(jobs[b].1)
                .total_cmp(&crate::harmonics::circuit::readout::tone_seconds(jobs[a].1))
        });
        let measured = crate::harmonics::circuit::par_map(order.len(), |k| {
            let (stage, hz, level) = jobs[order[k]];
            let amp = db_to_lin(level);
            let h = crate::harmonics::circuit::readout::mixed_tone(stage, rate, hz, amp);
            h.point(level, hz, amp, rate)
        });
        let mut points: Vec<_> = (0..jobs.len()).map(|_| None).collect();
        for (k, point) in order.into_iter().zip(measured) {
            points[k] = Some(point);
        }
        let mut points = points
            .into_iter()
            .map(|p| p.expect("every tone is measured"));
        grids
            .iter()
            .map(|(_, tones)| points.by_ref().take(tones.len()).collect::<Vec<_>>())
            .collect::<Vec<_>>()
    };
    let tones: Vec<_> = READOUT_LEVELS_DBFS
        .into_iter()
        .flat_map(|level| READOUT_FREQS_HZ.map(|hz| (hz, level)))
        .collect();
    let mut level_tones = Vec::new();
    let mut freq_tones = Vec::new();
    if let Some(sweeps) = sweeps {
        let circuit = stage.last_circuit().is_some();
        for hz in sweeps.level_freqs() {
            level_tones.extend(
                SWEEP_STEPS
                    .step_by(if circuit { 2 } else { 1 })
                    .map(|step| (hz, f64::from(step) * SWEEP_STEP_DB)),
            );
        }
        for level in sweeps.freq_levels() {
            freq_tones.extend(
                READOUT_SWEEP_FREQS_HZ
                    .into_iter()
                    .step_by(if circuit { 3 } else { 1 })
                    .map(|hz| (hz, level)),
            );
        }
    }
    let reference = resting.as_ref().unwrap_or(&stage);
    let no_tones: &[(f64, f64)] = &[];
    let load_tones = if has_dynamics {
        &level_tones[..]
    } else {
        no_tones
    };
    // The sliders only select tones. All fixed measurements belong to
    // the same wiring and rate, and the loaded sweep follows the level grid.
    if let Some((level_changed, freq_changed, mut data)) = previous {
        let pick = |changed: bool, tones| if changed { tones } else { no_tones };
        let [sweep, under_load, freq_sweep]: [Vec<_>; 3] = measure(&[
            (reference, pick(level_changed, &level_tones[..])),
            (&stage, pick(level_changed, load_tones)),
            (reference, pick(freq_changed, &freq_tones[..])),
        ])
        .try_into()
        .expect("three grids");
        if level_changed {
            data.sweep = sweep;
            data.under_load = under_load;
        }
        if freq_changed {
            data.freq_sweep = freq_sweep;
        }
        return save(data);
    }
    let mut below_clean_rate = Vec::new();
    let mut clipping = Vec::new();
    let mut output_stage = None;
    let mut circuit_load = None;
    if config.enabled {
        for i in 1..path.order.len() - 1 {
            let device = path.device(i);
            let (downstream, _) = path.termination(i);
            if device.active_circuit().is_some() {
                circuit_load = Some(match &downstream {
                    LoadRef::Resistor { ohm } => format!("{ohm} Ω resistor"),
                    LoadRef::Curve(curve) => curve.name.clone(),
                    LoadRef::Archetype { id } => audivane_protocol::output_stage::load_preset(id)
                        .map_or_else(|| id.clone(), |preset| preset.name.clone()),
                });
            }
            if let Some(fit) = device.active_approximation() {
                let analysis = fit_config(path.config.dc_block, device, fit, &downstream)
                    .map_err(HarmonicsError::Circuit)?;
                below_clean_rate.extend(
                    crate::harmonics::below_clean_rate(&analysis, rate)
                        .into_iter()
                        .map(|(_, hz)| HarmonicsCleanRate {
                            layer: path.order[i] as u32,
                            clean_rate_hz: hz,
                        }),
                );
                let mut clips = crate::harmonics::readouts::clipping(&analysis, rate);
                // A layer at drive 0 dB or below plays a clip core when the
                // device's input can pass its edge (a fit, or an unfitted
                // curve the wiring drives past it): from `1 / d` on.
                let mut cores = Vec::new();
                if let Some(device_stage) = stage
                    .series
                    .iter()
                    .find(|d| d.device_index == Some(path.order[i]))
                {
                    device_stage.clip_core_layers(&mut cores);
                }
                for layer in cores {
                    if clips.iter().any(|clip| clip.layer as usize == layer) {
                        continue;
                    }
                    if let Some(HarmonicsLayer::Chebyshev(curve)) = analysis.layers.get(layer) {
                        clips.push(audivane_protocol::ipc::HarmonicsClipping {
                            layer: layer as u32,
                            onset_dbfs: -curve.drive_db,
                            oversampling: crate::harmonics::layer::clip::oversampler::factor(rate)
                                as u32,
                            latency_frames: crate::harmonics::layer::clip::oversampler::latency(
                                rate,
                            ) as u32,
                        });
                    }
                }
                clipping.extend(clips.into_iter().map(|mut clip| {
                    clip.layer = path.order[i] as u32;
                    clip
                }));
                if let Some(network) = &analysis.output_stage
                    && let Some(filter) = stage
                        .series
                        .iter()
                        .find(|d| d.device_index == Some(path.order[i]))
                        .and_then(Harmonics::output_filter)
                {
                    output_stage = Some(
                        crate::harmonics::output_stage::readout(network, filter)
                            .map_err(HarmonicsError::OutputStage)?,
                    );
                }
            }
        }
    }
    // The tones on the worker threads; the level change, the aliasing,
    // the quiet tone and the clip probe beside them.
    let (grids, quiet, level_vs_off_db, aliasing, clip) = std::thread::scope(|scope| {
        let level = scope.spawn(|| Harmonics::small_signal_loudness_db_at(config, rate));
        let aliasing = scope.spawn(|| {
            crate::harmonics::readouts::alias::measure(&empty(config.enabled, false), &stage, rate)
        });
        let clip = scope.spawn(|| super::clip_readout::measure(&path, rate));
        let quiet = scope
            .spawn(|| crate::harmonics::circuit::readout::mixed_tone(&stage, rate, 1_000.0, 0.001));
        let grids = measure(&[
            (reference, &tones[..]),
            (reference, &level_tones[..]),
            (reference, &freq_tones[..]),
            (&stage, load_tones),
        ]);
        fn join<T>(h: std::thread::ScopedJoinHandle<'_, T>) -> T {
            h.join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
        }
        (grids, join(quiet), join(level), join(aliasing), join(clip))
    });
    let (level_vs_off_db, level_failure) = match level_vs_off_db {
        Ok(level) => (level, None),
        Err(e) => (0.0, Some(e.to_string())),
    };
    let [points, sweep, freq_sweep, under_load]: [Vec<_>; 4] =
        grids.try_into().expect("four grids");
    let (amp_clip_db, clip_probe, amp_protection_db) = clip;
    let readout = HarmonicsReadout {
        level_failure,
        small_signal_failure: quiet.failure,
        rate_hz: rate,
        solver_rate_hz: stage.last_circuit().map(CircuitStage::circuit_rate),
        level_vs_off_db,
        peak_gain_db: stage.peak_gain_db(),
        small_signal_gain_db: crate::math::db::lin_to_db(quiet.h[1].norm() * 1_000.0)
            .max(crate::harmonics::READOUT_FLOOR_DB),
        aliasing,
        below_clean_rate,
        bias_limited: stage
            .series
            .iter()
            .filter_map(|device| device.device_index.map(|i| (device, i)))
            .flat_map(|(device, i)| {
                device
                    .bias_limits()
                    .into_iter()
                    .map(move |(_, depth, reach)| HarmonicsBiasLimit {
                        layer: i as u32,
                        depth,
                        reach,
                    })
            })
            .collect(),
        clipping,
        points,
        sweep,
        freq_sweep,
        under_load,
        output_stage,
        circuit_load,
        drive_follow: None,
        amp_protection_db,
        // Cached by path apart from the readout: moving the volume or a
        // sweep never runs the clip sweep again.
        amp_clip_db,
        clip_probe,
        custom_circuits: custom_readouts(config, &path, rate)?,
        stale: false,
    };
    save(readout)
}

/// Custom circuit readouts kept, by path, rate and device: a live edit
/// coming back to a revision reads it again at once.
const CUSTOM_READOUTS: usize = 16;

/// Each active custom circuit of `path` read at its output jack
/// ([`CustomCircuitReadout`]): the path traced up to the device, the
/// readout points through playback's own path, the signed harmonics and
/// the solver's counts over them. Cached by the path (the circuit's values
/// and load included) and rate.
fn custom_readouts(
    config: &HarmonicsConfig,
    path: &Path,
    rate: f64,
) -> Result<Vec<CustomCircuitReadout>, HarmonicsError> {
    use crate::harmonics::circuit::custom::{self, play};
    use crate::harmonics::readouts::{READOUT_FREQS_HZ, READOUT_LEVELS_DBFS};
    use std::sync::Mutex;
    type Kept = Vec<(String, CustomCircuitReadout)>;
    static KEPT: Mutex<Kept> = Mutex::new(Vec::new());
    let mut out = Vec::new();
    if !config.enabled {
        return Ok(out);
    }
    for i in 1..path.order.len() - 1 {
        let device = path.device(i);
        let Some(circuit) = device.active_circuit() else {
            continue;
        };
        let audivane_protocol::CircuitModel::Custom(stored) = &circuit.model else {
            continue;
        };
        let key = format!("{config:?}|{rate}|{}", device.id);
        let hit = KEPT
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, r)| r.clone());
        if let Some(hit) = hit {
            out.push(hit);
            continue;
        }
        let named = |e: String| HarmonicsError::Circuit(format!("device {:?}: {e}", device.id));
        let (downstream, _) = path.termination(i);
        let deck = super::custom_deck(device, stored).map_err(named)?;
        let load = custom::terminal_load(&downstream).map_err(named)?;
        let solver = custom::solver_rate(rate, circuit.solver_rate).map_err(named)?;
        let ready = play::verdict(&deck, &load, solver).map_err(named)?;
        let traced = Harmonics::trace_wiring(config, rate, &device.id, false)?;
        let tones: Vec<(f64, f64)> = READOUT_LEVELS_DBFS
            .into_iter()
            .flat_map(|level| READOUT_FREQS_HZ.map(|hz| (hz, level)))
            .collect();
        let runs = crate::harmonics::circuit::par_map(tones.len(), |k| {
            let (hz, level) = tones[k];
            crate::harmonics::circuit::readout::custom_tone(&traced, rate, hz, db_to_lin(level))
        });
        let mut solver_counts = CustomSolverCounts::default();
        let mut evals = 0u64;
        let mut signed = Vec::with_capacity(tones.len());
        let mut bounded_ticks = 0u64;
        let mut attenuation = 0.0f64;
        for (&(hz, level), (h, stats, (ticks, db))) in tones.iter().zip(&runs) {
            bounded_ticks += ticks;
            attenuation = attenuation.max(*db);
            signed.push(CustomSignedPoint {
                input_dbfs: level,
                freq_hz: hz,
                failure: h.failure.clone(),
                signed: if h.failure.is_none() {
                    signed_harmonics(&h.h)
                } else {
                    Default::default()
                },
            });
            solver_counts.full += stats.full;
            solver_counts.halves += stats.halves;
            solver_counts.failed += stats.failed;
            solver_counts.skipped += stats.skipped;
            solver_counts.faults += stats.resets;
            solver_counts.max_evals = solver_counts
                .max_evals
                .max(u32::try_from(stats.max_iter).unwrap_or(u32::MAX));
            evals += stats.iters;
        }
        let ticks = solver_counts.full
            + solver_counts.halves
            + solver_counts.failed
            + solver_counts.skipped;
        solver_counts.mean_evals = evals as f64 / ticks.max(1) as f64;
        let readout = CustomCircuitReadout {
            device: device.id.clone(),
            solver_rate_hz: solver,
            ceiling_v: ready.ceiling,
            rest_v: ready.admitted.compiled.rest_out,
            signed,
            solver: solver_counts,
            bounded_ticks: deck.bounded().then_some(bounded_ticks),
            peak_attenuation_db: deck.bounded().then_some(attenuation),
            internal_meters: play::STOCK_METERS_UNAVAILABLE.into(),
        };
        let mut kept = KEPT.lock().unwrap_or_else(|e| e.into_inner());
        kept.retain(|(k, _)| *k != key);
        if kept.len() >= CUSTOM_READOUTS {
            kept.remove(0);
        }
        kept.push((key, readout.clone()));
        out.push(readout);
    }
    Ok(out)
}

/// H2..=H15 of `h` (`[DC, H1, ..]`) relative to H1, signed: each order's
/// part in phase with H1's phase times the order.
fn signed_harmonics(
    h: &crate::harmonics::ToneSpectrum,
) -> [f64; audivane_protocol::HARMONICS_READOUT_ORDERS] {
    let mut out = [0.0; audivane_protocol::HARMONICS_READOUT_ORDERS];
    let h1 = h[1];
    let level = h1.norm();
    if !(level.is_finite() && level > 0.0) {
        return out;
    }
    let unit = h1 / level;
    for (k, slot) in out.iter_mut().enumerate() {
        let order = k + 2;
        let Some(&hk) = h.get(order) else {
            break;
        };
        *slot = (hk * unit.conj().powu(order as u32)).re / level;
    }
    out
}

/// Playback termination and calibration for an isolated device.
pub(in crate::harmonics) struct FitWiring<'a> {
    pub admission_cancel: Option<&'a std::sync::atomic::AtomicBool>,
    path: Path<'a>,
    position: usize,
    pub device: &'a HarmonicsDevice,
    pub circuit: &'a HarmonicsCircuitModel,
    pub load: LoadRef,
    pub pad: f64,
    pub dc_block: bool,
    pub coupled: Option<&'a HarmonicsDevice>,
}

impl<'a> FitWiring<'a> {
    pub fn new(config: &'a HarmonicsConfig, id: &str) -> Result<Self, String> {
        let path = Path::new(config)?;
        let i = (1..path.order.len() - 1)
            .find(|&i| path.device(i).id == id)
            .ok_or_else(|| format!("no connected device {id:?}"))?;
        let device = path.device(i);
        let HarmonicsDeviceKind::Amplifier(amp) = &device.kind else {
            return Err(format!("device {id:?} is not an amplifier"));
        };
        let circuit = amp
            .circuit
            .as_deref()
            .ok_or_else(|| format!("device {id:?} has no circuit"))?;
        let (load, pad) = path.termination(i);
        let coupled_to_next = !path.split_before(i + 1)
            && path.series_after[i] == 0.0
            && path
                .device(i + 1)
                .active_circuit()
                .is_some_and(|next| circuit.can_couple_to(next));
        // The circuit's own input gain decides it, whichever model plays.
        let coupled_to_previous = path.knob != Some(i)
            && path.trim_at(i) == 0.0
            && amp.input_gain_db == 0.0
            && path.series_after[i - 1] == 0.0
            && path
                .device(i - 1)
                .active_circuit()
                .is_some_and(|previous| previous.can_couple_to(circuit));
        let coupled = if coupled_to_next {
            Some(path.device(i + 1))
        } else if coupled_to_previous {
            Some(path.device(i - 1))
        } else {
            None
        };
        Ok(Self {
            admission_cancel: None,
            device,
            circuit,
            load,
            pad,
            dc_block: config.dc_block,
            path,
            position: i,
            coupled,
        })
    }

    /// Certified voltage at this input with the configured gain and the
    /// volume fully open. The prefix uses the same loading and pot wiring
    /// as playback. For a coupled pair it ends before the device being fit.
    pub fn playback_drive_db(&self, rate: f64) -> Result<f64, String> {
        let prefix = self.playback_prefix(rate, None)?;
        let drive = prefix.peak_gain_db()
            - crate::math::db::lin_to_db(self.device.inputs[0].nominal_peak_v);
        if !drive.is_finite() {
            return Err("The device's input reach could not be certified.".into());
        }
        Ok(drive)
    }

    /// The playback path up to this device's input with the volume fully
    /// open, the device playing its circuit (`None`) or approximation `fit`.
    fn playback_prefix(
        &self,
        rate: f64,
        fit: Option<&HarmonicsApproximation>,
    ) -> Result<Harmonics, String> {
        let mut config = self.path.config.clone();
        config.enabled = true;
        config.volume_db = Some(0.0);
        config.amp_protection = audivane_protocol::AmpProtection::Off;
        let device = config
            .devices
            .iter_mut()
            .find(|device| device.id == self.device.id)
            .unwrap();
        if let HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind {
            if let Some(fit) = fit {
                amp.approximation = Some(fit.clone());
                amp.active_model = HarmonicsModelKind::Approximation;
            } else {
                amp.active_model = HarmonicsModelKind::Circuit;
            }
        }
        let path = Path::new(&config)?;
        Harmonics::compile_wiring(
            &path,
            rate,
            self.channels(),
            Some(WiringTrace::Input(&self.device.id)),
        )
        .map_err(|error| error.to_string())
    }

    /// The parts of the path that can move the drive range, in signal order.
    /// An upstream approximation's input high-pass is left out: it is
    /// measured from that device's own circuit (and added to saved fits by
    /// migration), so it never makes a fit after it look stale.
    pub fn drive_key(&self) -> serde_json::Value {
        let trim = self.path.trim_at(self.position);
        // Keep existing fully open fit keys. At partial travel, the pot
        // response depends on trim even when the combined gain is unchanged.
        let mut key = serde_json::json!((
            &self.path.config.volume_position,
            self.path.config.amp_gain,
            self.path
                .input_db_with(self.position, HarmonicsModelKind::Circuit),
            self.device.pot(),
            &self.path.series_after[..self.position],
            (0..self.position)
                .map(|i| {
                    let mut device = self.path.device(i).clone();
                    if let HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind {
                        match amp.active_model {
                            HarmonicsModelKind::Circuit => amp.approximation = None,
                            HarmonicsModelKind::Approximation => {
                                amp.circuit = None;
                                if let Some(fit) = &mut amp.approximation {
                                    fit.input_high_pass = None;
                                }
                            }
                        }
                    }
                    device
                })
                .collect::<Vec<_>>(),
        ));
        if trim != 0.0 {
            key.as_array_mut().unwrap().push(serde_json::json!(trim));
        }
        key
    }

    /// Certify the actual source-to-load chain with this model selected.
    pub fn check_playback(&self, fit: &HarmonicsApproximation) -> Result<(), HarmonicsError> {
        let mut graph = self.path.config.clone();
        graph.enabled = true;
        let device = graph
            .devices
            .iter_mut()
            .find(|device| device.id == self.device.id)
            .unwrap();
        let HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind else {
            unreachable!()
        };
        amp.approximation = Some(fit.clone());
        amp.active_model = HarmonicsModelKind::Approximation;
        let path = Path::new(&graph).map_err(HarmonicsError::Circuit)?;
        for rate in [44_100.0, 48_000.0, 96_000.0] {
            Harmonics::compile_wiring(&path, rate, self.channels(), None)?;
        }
        Ok(())
    }

    pub fn channels(&self) -> usize {
        (self.device.channels.count as usize).min(2)
    }

    pub fn reference(&self, load: Option<LoadRef>, rate: f64) -> Result<Harmonics, HarmonicsError> {
        let mut reference = Harmonics::wired_circuit(
            self.device,
            self.circuit,
            None,
            load.map_or_else(|| (self.load.clone(), self.pad), |load| (load, 1.0)),
            rate,
            self.channels(),
            false,
            self.admission_cancel,
        )?;
        reference.for_each_circuit_mut(&mut super::CircuitStage::detach_custom_latch);
        Ok(reference)
    }

    pub fn approximation(
        &self,
        fit: &HarmonicsApproximation,
        rate: f64,
    ) -> Result<Harmonics, HarmonicsError> {
        Harmonics::wired_approximation(
            self.dc_block,
            self.device,
            fit,
            (&self.load, self.pad),
            rate,
            self.channels(),
            || {
                let prefix = self
                    .playback_prefix(rate, Some(fit))
                    .map_err(HarmonicsError::Circuit)?;
                Ok(prefix.input_reach_db(self.device))
            },
        )
    }
}

#[cfg(all(test, feature = "qualification"))]
mod readout_tests {
    use super::*;

    use crate::harmonics::circuit::custom::{fixtures, install, wire_from_deck};
    /// The stock line stage system with its amplifier playing the trimmed
    /// tube output stage on an `r2` ohm plate resistor.
    fn config(r2: f64) -> HarmonicsConfig {
        let mut config = audivane_protocol::harmonics_system("tube_output_stage")
            .unwrap()
            .to_config();
        let deck = fixtures::trimmed_output_stage(r2, 1e-9).unwrap();
        let (circuit, jacks) = wire_from_deck(&deck).unwrap();
        let device = config
            .devices
            .iter_mut()
            .find(|d| d.id == "line_stage")
            .unwrap();
        install(device, circuit, &jacks).unwrap();
        config
    }

    #[test]
    fn custom_fit_plays_without_solver() {
        let mut graph = config(22e3);
        let fit = crate::harmonics::fit::fit_circuit(&graph, "line_stage", |_| {}).unwrap();
        let device = graph
            .devices
            .iter_mut()
            .find(|d| d.id == "line_stage")
            .unwrap();
        let HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind else {
            unreachable!()
        };
        amp.approximation = Some(fit.approximation);
        amp.active_model = HarmonicsModelKind::Approximation;
        assert!(super::super::custom_admissions(&graph).is_empty());
        let stage = Harmonics::build_wiring(&graph, 48_000.0, 2, true).unwrap();
        assert!(stage.last_circuit().is_none());
    }
}
