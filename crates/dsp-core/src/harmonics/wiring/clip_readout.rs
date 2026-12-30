//! Calibration runs separately from the mono readout grids. Every tone
//! drives the loaded stereo path together, including any shared supply.

use super::{Harmonics, HarmonicsError, Path};
use crate::harmonics::tone_signal;
use crate::harmonics::volume::protect::AMP_CLIP_COMPRESSION_DB;
use crate::math::db::lin_to_db;
use audivane_protocol::HarmonicsConfig;
use audivane_protocol::ipc::{
    HarmonicsClipDevice, HarmonicsClipProbe, HarmonicsClipReadout, HarmonicsClipStatus as Status,
};

/// The calibration part of a wired readout, without the slower grids.
pub fn wiring_clip_readout(
    config: &HarmonicsConfig,
    rate: f64,
) -> Result<HarmonicsClipReadout, HarmonicsError> {
    let path = Path::new(config).map_err(HarmonicsError::Circuit)?;
    let (amp_clip_db, clip_probe, _) = measure(&path, rate);
    Ok(HarmonicsClipReadout {
        rate_hz: rate,
        amp_clip_db,
        clip_probe,
        stale: false,
    })
}

pub(super) fn measure(
    path: &Path<'_>,
    rate: f64,
) -> (Option<f64>, Option<HarmonicsClipProbe>, Option<f64>) {
    if !path.config.enabled {
        return (None, None, None);
    }
    let channels = path.device(0).channels.count.min(2);
    let mut report = HarmonicsClipProbe {
        status: Status::Unavailable,
        rate_hz: rate,
        channels,
        quiet_gain_db: None,
        upstream_compression_db: None,
        upstream_device: None,
        first_compression_device: None,
        devices: Vec::new(),
    };
    let mut config = path.config.clone();
    config.volume_db = Some(0.0);
    let Ok(path) = Path::new(&config) else {
        return (None, Some(report), None);
    };
    let Ok(mut stage) = Harmonics::compile_wiring(&path, rate, channels as usize, None) else {
        return (None, Some(report), None);
    };
    let protection = stage.amp_protection_db();
    let Some(probe) = &stage.clip_probe else {
        return (None, Some(report), protection);
    };
    // Protection was set from the unprotected path. Take it out for
    // both the knob sweep and the independent fixed-drive check.
    stage.series[probe.at].protect = None;
    let before = if config.volume_inside() {
        probe.at
    } else {
        stage.series.len()
    };
    let clip = if config.volume_inside() {
        match probe.calibration(&stage) {
            Ok(Some(db)) => {
                report.status = Status::Crossing;
                Some(db)
            }
            Ok(None) => {
                report.status = Status::NoCrossing;
                None
            }
            Err(()) => None,
        }
    } else {
        report.status = Status::FixedDrive;
        None
    };
    if levels(&stage, &path, before, &mut report).is_none() {
        report.status = Status::Unavailable;
        return (None, Some(report), protection);
    }
    (clip, Some(report), protection)
}

/// Read each device's loaded output in one pass per input level. The
/// power stage can compress further, or hide an earlier stage's loss.
/// Only stages strictly before the knob run at fixed drive.
fn levels(
    stage: &Harmonics,
    path: &Path<'_>,
    before: usize,
    report: &mut HarmonicsClipProbe,
) -> Option<()> {
    let rate = report.rate_hz;
    let hum = if stage.has_circuit_hum() {
        tones(stage, rate, 0.0)?
    } else {
        vec![Tone::default(); stage.series.len()]
    };
    let quiet = tones(stage, rate, 0.01)?;
    let full = tones(stage, rate, 1.0)?;
    let mut max_before = 0.0_f64;
    let mut located = false;
    for (i, device) in stage.series.iter().enumerate() {
        let gain = lin_to_db((quiet[i].fundamental - hum[i].fundamental).norm() / 0.01);
        let compression = gain - lin_to_db((full[i].fundamental - hum[i].fundamental).norm());
        if !gain.is_finite() || !compression.is_finite() {
            return None;
        }
        if i < before {
            max_before = max_before.max(compression);
        }
        if let Some(idx) = device.device_index {
            let position = path.order.iter().position(|&v| v == idx)?;
            let (_, pad) = path.termination(position);
            report.devices.push(HarmonicsClipDevice {
                device: path.device(position).id.clone(),
                input_peak_v: full[i.checked_sub(1)?].peak,
                output_peak_v: full[i].peak / pad,
                compression_db: compression,
            });
        }
        if compression >= AMP_CLIP_COMPRESSION_DB && !located {
            located = true;
            let id = device
                .device_index
                .map(|idx| path.config.devices[idx].id.clone());
            if i < before {
                report.upstream_device = id.clone();
            }
            report.first_compression_device = id;
        }
        if i + 1 == stage.series.len() {
            report.quiet_gain_db = Some(gain);
        }
    }
    report.upstream_compression_db = Some(max_before);
    Some(())
}

#[derive(Default, Clone)]
struct Tone {
    fundamental: crate::Complex64,
    peak: f64,
}

/// The 1 kHz fundamental after each compiled stage. As for the knob
/// sweep, read the first channel with the same signal on every channel.
fn tones(stage: &Harmonics, rate: f64, amplitude: f64) -> Option<Vec<Tone>> {
    let mut stage = stage.measurement_clone();
    stage.set_source_clip(true);
    stage.lift_work_cap();
    let (mut signal, settle, n, w, _) = tone_signal(rate, 1_000.0, amplitude, 0.06, 0.06);
    // Keep the turn-on transient out of the circuit overload path.
    let fade = (0.01 * rate) as usize;
    for (i, x) in signal.iter_mut().take(fade).enumerate() {
        *x *= 0.5 - 0.5 * (std::f64::consts::PI * i as f64 / fade as f64).cos();
    }
    let mut outputs = vec![Tone::default(); stage.series.len()];
    let weights: Vec<_> = (0..n)
        .map(|i| crate::Complex64::from_polar(2.0 / n as f64, -w * i as f64))
        .collect();
    let mut buffers = vec![signal; stage.channels];
    // Prepare the same source qualification as the complete path before
    // any stage overwrites these samples. Repeating it at the individual
    // device would feed jack volts to a budget defined in source units.
    const BLOCK: usize = 256;
    for start in (0..settle + n).step_by(BLOCK) {
        let end = (start + BLOCK).min(settle + n);
        let mut lanes: Vec<_> = buffers
            .iter_mut()
            .map(|lane| &mut lane[start..end])
            .collect();
        stage.prepare_probe_block(&lanes);
        for (device, out) in stage.series.iter_mut().zip(&mut outputs) {
            device.process_layers_with_circuit_workers(&mut lanes, false, false);
            device.finish_probe_block(&mut lanes).ok()?;
            if lanes.iter().any(|ch| ch.iter().any(|x| !x.is_finite())) {
                return None;
            }
            let skip = settle.saturating_sub(start).min(end - start);
            for (&x, weight) in lanes[0][skip..]
                .iter()
                .zip(&weights[start.saturating_sub(settle)..])
            {
                out.fundamental += x * weight;
                out.peak = out.peak.max(x.abs());
            }
        }
    }
    if stage.clip_render_failed(amplitude == 1.0) {
        return None;
    }
    Some(outputs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Stage;
    use crate::harmonics::{coherent_dft, wiring_readout};
    use audivane_protocol::{
        AmpProtection, HarmonicsDeviceKind, HarmonicsVolumePosition, harmonics_system,
    };

    fn stock(id: &str) -> HarmonicsConfig {
        HarmonicsConfig {
            enabled: true,
            ..harmonics_system(id).unwrap().to_config()
        }
    }

    fn drive(config: &mut HarmonicsConfig, id: &str, delta: f64) {
        let device = config.devices.iter_mut().find(|d| d.id == id).unwrap();
        let HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind else {
            panic!()
        };
        amp.input_gain_db += delta;
    }

    fn probe(config: &HarmonicsConfig, rate: f64) -> (Option<f64>, HarmonicsClipProbe) {
        let (clip, report, _) = measure(&Path::new(config).unwrap(), rate);
        (clip, report.unwrap())
    }

    #[test]
    fn readout_drives_both_channels_at_the_requested_rate() {
        let mut config = stock("tube_pre_ss_power");
        let fast = wiring_clip_readout(&config, 48_000.0).unwrap();
        config.volume_db = Some(-32.0);
        config.amp_protection = AmpProtection::Limiter;
        let data = wiring_readout(&config, 48_000.0, None).unwrap();
        assert_eq!(data.amp_clip_db, fast.amp_clip_db);
        assert_eq!(data.clip_probe, fast.clip_probe);
        let report = data.clip_probe.unwrap();
        assert_eq!(report.status, Status::Crossing);
        assert_eq!((report.channels, report.rate_hz), (2, 48_000.0));
        let db = data.amp_clip_db.unwrap();
        assert!((db - 0.015).abs() < 0.03, "{db}");
        assert!((data.amp_protection_db.unwrap() - (db - 1.0)).abs() < 1e-9);
        assert!((report.quiet_gain_db.unwrap() - 0.05).abs() < 0.02);
        let (clip, report) = probe(&config, 44_100.0);
        assert_eq!(report.rate_hz, 44_100.0);
        assert_eq!(
            clip,
            Harmonics::try_new(&config, 44_100.0, 2)
                .unwrap()
                .amp_clip_db()
        );
    }

    #[test]
    fn device_taps_keep_the_complete_paths_feedback_drive() {
        let config = stock("tube_pre_ss_power");
        let rate = 48_000.0;
        let mut stage = Harmonics::try_new(&config, rate, 2).unwrap();
        let taps = tones(&stage, rate, 1.0).unwrap();
        stage.set_source_clip(true);
        stage.lift_work_cap();
        let (mut left, settle, n, w, _) = tone_signal(rate, 1_000.0, 1.0, 0.06, 0.06);
        for (i, x) in left.iter_mut().take(480).enumerate() {
            *x *= 0.5 - 0.5 * (std::f64::consts::PI * i as f64 / 480.0).cos();
        }
        let mut right = left.clone();
        for (a, b) in left.chunks_mut(256).zip(right.chunks_mut(256)) {
            stage.process(&mut [a, b]);
        }
        let reference = coherent_dft(&left[settle..], n, w)[1];
        assert!((reference - taps.last().unwrap().fundamental).norm() < 1e-9);
    }

    #[test]
    fn custom_reconstruction_clamp_is_checked_before_a_pad_on_either_lane() {
        use crate::harmonics::circuit::custom::{fixtures, install, wire_from_deck};
        let mut config = stock("tube_output_stage");
        let (circuit, jacks) = wire_from_deck(&fixtures::tube_output_stage().unwrap()).unwrap();
        let line = config
            .devices
            .iter_mut()
            .find(|d| d.id == "line_stage")
            .unwrap();
        install(line, circuit, &jacks).unwrap();
        config.volume_position = HarmonicsVolumePosition::AfterHarmonics;
        let mut stage = Harmonics::try_new(&config, 48_000.0, 2).unwrap();
        let device = stage
            .series
            .iter_mut()
            .find(|d| d.circuit.is_some())
            .unwrap();
        let bound = device.circuit.as_ref().unwrap().bound();
        device.output_trim = 0.1;
        let mut right = [-bound];
        assert!(
            device
                .finish_probe_block(&mut [&mut [0.0], &mut right])
                .is_err()
        );
        assert_eq!(right, [-bound]);
        right[0] *= 0.99;
        device
            .finish_probe_block(&mut [&mut [0.0], &mut right])
            .unwrap();
        assert!(right[0].abs() < bound * 0.1);
    }

    #[test]
    fn fixed_preamp_compression_survives_a_missing_knob_crossing() {
        let mut config = stock("tube_preamps_class_a");
        drive(&mut config, "first_preamp", 36.0);
        drive(&mut config, "power", -36.0);
        config.volume_position = HarmonicsVolumePosition::Device {
            device: "power".into(),
        };
        let (clip, report) = probe(&config, 48_000.0);
        assert_eq!(clip, None);
        assert_eq!(report.status, Status::NoCrossing);
        assert!(report.upstream_compression_db.unwrap() > 5.0);
        assert_eq!(report.upstream_device.as_deref(), Some("first_preamp"));
        assert_eq!(report.devices.len(), 3);
        assert_eq!(report.devices[0].device, "first_preamp");
        assert!(report.devices[0].compression_db > 1.0);
        assert!(report.devices[0].input_peak_v > 30.0);
        assert!(report.devices[0].output_peak_v > 60.0);
        assert_eq!(
            report.upstream_compression_db,
            Some(report.devices[1].compression_db)
        );
        assert_eq!(report.first_compression_device, report.upstream_device);
        config.volume_position = HarmonicsVolumePosition::AfterHarmonics;
        let (clip, fixed) = probe(&config, 48_000.0);
        assert_eq!(clip, None);
        assert_eq!(fixed.status, Status::FixedDrive);
        assert_eq!(fixed.upstream_device, report.upstream_device);
        config.volume_position = HarmonicsVolumePosition::Digital;
        let (clip, digital) = probe(&config, 48_000.0);
        assert!(clip.unwrap() < -10.0);
        assert_eq!(digital.upstream_compression_db, Some(0.0));
        assert_eq!(digital.first_compression_device, report.upstream_device);
    }

    #[test]
    fn compensation_restores_quiet_transfer_without_changing_drive_or_jack_voltage() {
        let mut config = stock("tube_preamps_class_a");
        let rate = 48_000.0;
        let (_, initial) = probe(&config, rate);
        drive(&mut config, "power", 3.0);
        let before = Harmonics::try_new(&config, rate, 2).unwrap();
        let trace = Harmonics::trace_wiring(&config, rate, "power", false).unwrap();
        let (clip, driven) = probe(&config, rate);
        assert!(clip.unwrap() < -3.0);
        config.post_gain_db = initial.quiet_gain_db.unwrap() - driven.quiet_gain_db.unwrap();
        assert!((config.post_gain_db + 3.0).abs() < 0.02);
        let (adjusted, after) = probe(&config, rate);
        assert_eq!(clip, adjusted);
        assert_eq!(driven.devices, after.devices);
        assert!((initial.quiet_gain_db.unwrap() - after.quiet_gain_db.unwrap()).abs() < 1e-8);
        let stage = Harmonics::try_new(&config, rate, 2).unwrap();
        assert!((stage.peak_gain_db() - before.peak_gain_db() - config.post_gain_db).abs() < 1e-8);
        assert_eq!(
            trace.peak_gain_db(),
            Harmonics::trace_wiring(&config, rate, "power", false)
                .unwrap()
                .peak_gain_db()
        );
    }

    #[test]
    fn a_clean_sweep_is_distinct_from_a_failed_render() {
        let mut config = stock("tube_preamps_class_a");
        drive(&mut config, "power", -6.0);
        let (clip, report) = probe(&config, 48_000.0);
        assert_eq!(clip, None);
        assert_eq!(report.status, Status::NoCrossing);
        assert_eq!(report.upstream_compression_db, Some(0.0));
        let (clip, report) = probe(&config, 0.0);
        assert_eq!(clip, None);
        assert_eq!(report.status, Status::Unavailable);
        assert_eq!(report.quiet_gain_db, None);
    }
}
