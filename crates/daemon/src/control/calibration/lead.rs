//! Shared IR lead and playback status for a room calibration.

use crate::control::follower_chain;
use crate::engine::ir::{DecodedIr, check_lead_source, decode_wav_ir};
use audivane_dsp_core::math::db::db_to_lin;
use audivane_dsp_core::upsampling::resample::ir_lead_error;
use audivane_protocol::ipc::{
    CalibrationConfig, CalibrationDeviceStatus, CalibrationStatus, EngineConfig, FollowerState,
    OutputsStatus,
};
use audivane_protocol::{ALLOWED_RATES, CalibrationIrLead, ConvolutionConfig};
use std::{collections::HashMap, path::PathBuf};

const AMPLITUDE_THRESHOLD: f64 = 0.001;
const ROW_ERROR_LIMIT: f64 = 0.001;
const MARGIN_DENOMINATOR_HZ: u32 = 4_000; // 0.25 ms

struct Tap<'a> {
    samples: &'a [f64],
    rate: u32,
    peak: f64,
    gain: f64,
    row: (usize, usize),
}

fn gcd(a: u32, b: u32) -> u32 {
    if b == 0 { a } else { gcd(b, a % b) }
}

fn items(cal: &CalibrationConfig) -> impl Iterator<Item = &ConvolutionConfig> {
    cal.master
        .iter()
        .chain(cal.followers.iter().map(|p| &p.item))
}

pub(super) fn recorded(cal: &CalibrationConfig) -> Option<CalibrationIrLead> {
    items(cal).next().and_then(|item| item.ir_lead)
}

pub(super) fn needs_prepare(item: &ConvolutionConfig) -> bool {
    item.ir_lead.is_none_or(|lead| {
        lead.frames > 0
            && item
                .matrix
                .iter()
                .flatten()
                .any(|entry| entry.ir_digest.is_none())
    })
}

pub(super) fn clear_cut(cal: &mut CalibrationConfig) -> bool {
    let mut changed = false;
    for item in cal
        .master
        .iter_mut()
        .chain(cal.followers.iter_mut().map(|p| &mut p.item))
    {
        changed |= item.ir_lead.take().is_some();
    }
    changed
}

/// Rejoin uses a fresh read even when the file retains its modification time.
pub(super) fn check_rejoin(item: &ConvolutionConfig) -> Result<(), String> {
    if item.ir_lead.is_some_and(|lead| lead.frames > 0) {
        for entry in item.matrix.iter().flatten() {
            let wav = decode_wav_ir(&entry.ir_path).map_err(|e| e.message)?;
            check_lead_source(&entry.ir_path, &wav, entry.ir_digest.as_deref())
                .map_err(|e| e.message)?;
        }
    }
    Ok(())
}

pub(super) fn prepare(cal: &mut CalibrationConfig) -> Result<(), String> {
    let mut sources = HashMap::new();
    for entry in items(cal).flat_map(|item| item.matrix.iter().flatten()) {
        if let std::collections::hash_map::Entry::Vacant(slot) =
            sources.entry(entry.ir_path.clone())
        {
            slot.insert(decode_wav_ir(&entry.ir_path).map_err(|e| e.message)?);
        }
    }
    let lead = find(cal, &sources)?;
    for item in cal
        .master
        .iter_mut()
        .chain(cal.followers.iter_mut().map(|p| &mut p.item))
    {
        item.ir_lead = Some(lead);
        for entry in item.matrix.iter_mut().flatten() {
            entry.ir_digest = (lead.frames > 0).then(|| sources[&entry.ir_path].digest.clone());
        }
    }
    Ok(())
}

fn find(
    cal: &CalibrationConfig,
    sources: &HashMap<PathBuf, DecodedIr>,
) -> Result<CalibrationIrLead, String> {
    let mut taps = Vec::new();
    let mut grid = 0;
    for (part, item) in items(cal).enumerate() {
        for entry in item.matrix.iter().flatten() {
            let ir = &sources[entry.ir_path.as_path()];
            let samples = ir
                .channels
                .get(entry.channel.unwrap_or(0))
                .filter(|_| entry.channel.is_some() || ir.channels.len() == 1)
                .ok_or_else(|| {
                    format!(
                        "IR '{}' has the wrong channel count",
                        entry.ir_path.display()
                    )
                })?;
            if samples.iter().any(|x| !x.is_finite()) {
                return Err(format!(
                    "IR '{}' has non-finite samples",
                    entry.ir_path.display()
                ));
            }
            grid = gcd(grid, ir.native_rate);
            taps.push(Tap {
                samples,
                rate: ir.native_rate,
                peak: samples.iter().fold(0.0_f64, |peak, x| peak.max(x.abs())),
                gain: db_to_lin(entry.gain_db),
                row: (part, entry.output),
            });
        }
    }
    if taps.is_empty() || taps.iter().all(|tap| tap.peak == 0.0) {
        return Ok(CalibrationIrLead {
            frames: 0,
            rate: grid.max(1),
        });
    }

    let candidate = taps
        .iter()
        .map(|tap| {
            // Silent paths don't constrain the onset but need a remaining sample.
            let onset = tap
                .samples
                .iter()
                .position(|x| x.abs() > AMPLITUDE_THRESHOLD * tap.peak)
                .unwrap_or(tap.samples.len() - 1);
            let margin = tap.rate.div_ceil(MARGIN_DENOMINATOR_HZ) as usize;
            onset.saturating_sub(margin) / (tap.rate / grid) as usize
        })
        .min()
        .unwrap_or(0);
    let mut row_limits = HashMap::<_, f64>::new();
    for tap in &taps {
        *row_limits.entry(tap.row).or_default() += ROW_ERROR_LIMIT * tap.gain * tap.peak;
    }
    let fits = |cut, rate: Option<u32>| {
        let mut errors = HashMap::<_, f64>::new();
        for tap in &taps {
            let end = cut * (tap.rate / grid) as usize;
            let error = rate.map_or_else(
                || tap.samples[..end].iter().map(|x| x.abs()).sum::<f64>(),
                |rate| ir_lead_error(tap.samples, end, tap.rate, rate),
            );
            let row = errors.entry(tap.row).or_default();
            *row += tap.gain * error;
            if *row > row_limits[&tap.row] {
                return false;
            }
        }
        true
    };
    // Native prefix error grows monotonically as more taps are removed.
    let mut low = 0;
    let mut high = candidate;
    while low < high {
        let cut = low + (high - low).div_ceil(2);
        if fits(cut, None) {
            low = cut
        } else {
            high = cut - 1
        }
    }
    // The resampler can reach across the native cutoff. Back off when
    // necessary and keep a cut that passes at every graph rate.
    let fits_graph = |cut| ALLOWED_RATES.iter().all(|&rate| fits(cut, Some(rate)));
    if low > 0 && !fits_graph(low) {
        let mut ceiling = low;
        low = 0;
        while low + 1 < ceiling {
            let cut = low + (ceiling - low) / 2;
            if fits_graph(cut) {
                low = cut;
            } else {
                ceiling = cut;
            }
        }
    }
    Ok(CalibrationIrLead {
        frames: u32::try_from(low).map_err(|e| e.to_string())?,
        rate: grid,
    })
}

/// The loaded calibration as it plays now, with warnings about the rates:
/// the graph rate against the design rate (the IRs are resampled), and
/// devices whose DACs run at different rates (the DACs' own delay depends
/// on their rate; the latency compensation does not cover it).
pub fn status(
    cfg: &EngineConfig,
    graph_rate: u32,
    master_rate: u32,
    outputs: &OutputsStatus,
) -> Option<CalibrationStatus> {
    let cal = cfg.calibration.as_ref()?;
    let mut devices = Vec::new();
    let count = |c: &ConvolutionConfig| c.matrix.as_ref().map_or(0, Vec::len) as u32;
    if let Some(m) = &cal.master {
        devices.push(CalibrationDeviceStatus {
            role: "master".into(),
            device: cfg.device.clone(),
            entries: count(m),
            gain_db: m.gain_db,
            manifest_gain_db: cal.master_manifest_gain_db.unwrap_or(m.gain_db),
            trim_ms: 0.0,
            installed: cfg.chain.convolution.iter().any(|c| c.calibration),
        });
    }
    for p in &cal.followers {
        let f = p
            .removed
            .is_none()
            .then(|| cfg.outputs.followers.iter().find(|f| f.device == p.device))
            .flatten();
        devices.push(CalibrationDeviceStatus {
            role: "follower".into(),
            device: p.device.clone(),
            entries: count(&p.item),
            gain_db: p.item.gain_db,
            manifest_gain_db: p.manifest_gain_db.unwrap_or(p.item.gain_db),
            trim_ms: f.map_or(p.trim_ms, |f| f.trim_ms),
            installed: f.is_some(),
        });
    }
    let mut warnings = Vec::new();
    if graph_rate != 0 && graph_rate != cal.design_rate_hz {
        warnings.push(format!(
            "the graph runs at {graph_rate} Hz; the calibration was designed at {} Hz: its \
             filters are resampled",
            cal.design_rate_hz
        ));
    }
    for p in cal.followers.iter().filter(|p| p.removed.is_none()) {
        // A parked part remains installed, but has no playback rate to compare.
        let Some((i, f)) = cfg
            .outputs
            .playing()
            .iter()
            .enumerate()
            .find(|(_, f)| f.device == p.device)
        else {
            continue;
        };
        let live = outputs.followers.iter().find(|s| {
            s.device == p.device
                && s.device_rate != 0
                && !matches!(s.state, FollowerState::Off | FollowerState::Lost)
        });
        match live {
            Some(s) if master_rate != 0 => {
                if s.device_rate != master_rate {
                    warnings.push(format!(
                        "{} runs at {} Hz, the main device at {master_rate} Hz: the DACs' own \
                         delays differ with the rate (not compensated); keep them at one rate \
                         or measure the offset",
                        p.device, s.device_rate
                    ));
                }
            }
            _ => {
                // Not playing: what the configs ask for.
                let own = follower_chain::chain(cfg, f, i);
                if own.is_ok_and(|c| c.upsampler.target != cfg.chain.upsampler.target) {
                    warnings.push(format!(
                        "{}'s own chain asks for another upsampling target than the main \
                         device: the DACs would run at different rates, and their own delays \
                         differ with the rate (not compensated)",
                        p.device
                    ));
                }
            }
        }
    }
    Some(CalibrationStatus {
        calibration_revision: None,
        label: cal.label.clone(),
        path: cal.path.display().to_string(),
        design_rate_hz: cal.design_rate_hz,
        removed_lead_ms: recorded(cal).map_or(0.0, |lead| lead.seconds() * 1000.0),
        enabled: cal.enabled,
        notes: cal.notes.clone(),
        devices,
        warnings,
    })
}
