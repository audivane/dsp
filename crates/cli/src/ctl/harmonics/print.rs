//! Harmonic readouts and status notes.

use super::*;

pub(crate) fn print_harmonics(h: Option<&HarmonicsConfig>) {
    let Some(h) = h.filter(|h| h.enabled) else {
        println!("harmonics: off");
        return;
    };
    let n = h.devices.len();
    let mut line = format!("harmonics: on, {n} device{}", if n == 1 { "" } else { "s" });
    if !h.dc_block {
        line.push_str(", no dc-block");
    }
    if let Ok(stage) = audivane_dsp_core::harmonics::Harmonics::try_new(h, 192_000.0, 1) {
        line.push_str(&format!(
            ", peak {:+.2} dB, {:+.2} dB small-signal",
            stage.peak_gain_db(),
            stage.small_signal_gain_db()
        ));
    }
    println!("{line}");
}

pub(crate) fn print_harmonics_readout(r: &audivane_protocol::ipc::HarmonicsReadout) {
    if let Some(reason) = &r.level_failure {
        println!("readouts at {} Hz: level unavailable ({reason})", r.rate_hz);
    } else {
        println!(
            "readouts at {} Hz: level vs Harmonics off {:+.2} dB (volume taken out)",
            r.rate_hz, r.level_vs_off_db
        );
    }
    if let Some(reason) = &r.small_signal_failure {
        println!("  small signal unavailable ({reason})");
    }
    if let Some(reason) = &r.aliasing.failure {
        println!("  aliasing unavailable ({reason})");
    }
    println!(
        "  peak gain {:+.2} dB (worst case at full scale; the output limiter handles what goes over)",
        r.peak_gain_db
    );
    if let Some(o) = &r.output_stage {
        let df = o
            .damping_factor
            .map_or_else(|| "unbounded".to_string(), |d| format!("{d:.1}"));
        println!(
            "  output stage: midband {:+.2} dB (not applied), damping factor {df}, {} poles, fit within {:.3} dB / {:.2} deg ({}), above band {:+.2} dB of its ceiling, peak share {:+.2} dB",
            o.reference_db,
            o.poles,
            o.fit_error_db,
            o.fit_error_deg,
            match o.phase_reference {
                audivane_protocol::ipc::OutputPhaseReference::Circuit => "circuit phase",
                audivane_protocol::ipc::OutputPhaseReference::MinimumPhase => "minimum phase",
            },
            o.above_band_db,
            o.peak_gain_db
        );
    }
    if let Some(d) = &r.drive_follow {
        println!("  {}", describe_drive_follow(d));
    }
    for b in &r.bias_limited {
        println!(
            "  layer {}: bias limited to {:+.3} of {:+.3} (the curve's high orders would raise the peak more than 1 dB)",
            b.layer + 1,
            b.reach,
            b.depth
        );
    }
    for p in &r.points {
        if let Some(reason) = &p.failure {
            println!(
                "  {:>4} dBFS {:>5} Hz: unavailable ({reason})",
                p.input_dbfs, p.freq_hz
            );
            continue;
        }
        println!(
            "  {:>4} dBFS {:>5} Hz: THD {} ({:.1} dB), GedLee Gm {:.4}",
            p.input_dbfs,
            p.freq_hz,
            fmt_percent(100.0 * 10f64.powf(p.thd_db / 20.0)),
            p.thd_db,
            p.gedlee_gm
        );
    }
}

/// "at -21.0 dB the layers run 9.0 dB harder (layer 1 held at drive 0.0 dB)".
pub(crate) fn describe_drive_follow(d: &audivane_protocol::ipc::HarmonicsDriveReadout) -> String {
    let applied = d.applied_db;
    let how = if applied.abs() < 0.05 {
        "as set".to_string()
    } else if applied > 0.0 {
        format!("{applied:.1} dB harder")
    } else {
        format!("{:.1} dB softer", -applied)
    };
    let held: Vec<String> = d
        .layers
        .iter()
        .filter(|l| l.held && !(d.at_limit && l.offset_db >= 0.0))
        .map(|l| match l.drive_db {
            Some(db) => format!("layer {} held at drive {db:.1} dB", l.layer + 1),
            None => format!("layer {} held at {:+.1} dB", l.layer + 1, l.offset_db),
        })
        .collect();
    let mut line = format!(
        "drive follows volume: at {:.1} dB the layers run {how}",
        d.volume_db
    );
    if d.at_limit {
        line.push_str(&format!(
            " (the volume asks {:.1} dB; at the stage's clipping edge louder does not drive it further)",
            d.offset_db
        ));
    }
    if !held.is_empty() {
        line.push_str(&format!(" ({})", held.join(", ")));
    }
    line
}

/// A frequency to 0.1 Hz (a derived one prints without a long tail).
pub(crate) fn round_hz(hz: f64) -> f64 {
    (hz * 10.0).round() / 10.0
}

pub(crate) fn fmt_percent(p: f64) -> String {
    if p >= 1.0 {
        format!("{p:.2} %")
    } else if p >= 0.01 {
        format!("{p:.3} %")
    } else {
        format!("{p:.1e} %")
    }
}

/// Warning line when the stage's measured aliasing at the DAC rate
/// `output_rate` (0 = unknown: no line) is above the threshold
/// ([`audivane_dsp_core::harmonics::aliasing`]), with the clean rate of
/// each tape layer below it. The stage applies it anyway.
pub(crate) fn harmonics_alias_note(h: &HarmonicsConfig, output_rate: u32) -> Option<String> {
    if output_rate == 0 {
        return None;
    }
    let rate = f64::from(output_rate);
    let readout = audivane_dsp_core::harmonics::wiring_readout(h, rate, None).ok()?;
    let a = readout.aliasing;
    if !a.warn {
        return None;
    }
    let mut lines = vec![format!(
        "warning: a 0 dBFS {:.1} kHz tone folds back {:.1} dBc of aliasing into the audio band at \
         {output_rate} Hz output (loudest {:.1} dBc at {:.0} Hz); upsample further to lower it",
        a.tone_hz / 1e3,
        a.level_db,
        a.worst_db,
        a.worst_hz
    )];
    for row in readout.below_clean_rate {
        if let Some(device) = h.devices.get(row.layer as usize) {
            lines.push(format!(
                "warning: device {} aliases strongly below {} Hz output",
                device.id,
                row.clean_rate_hz.round()
            ));
        }
    }
    Some(lines.join("\n"))
}

pub(crate) fn format_harmonic_signs(signs: &[HarmonicSign]) -> String {
    signs
        .iter()
        .map(|s| match s {
            HarmonicSign::Positive => '+',
            HarmonicSign::Negative => '-',
        })
        .collect()
}

/// `--signs`: one `+` or `-` per order from H2; the rest keep the default.
pub(crate) fn parse_harmonic_signs(text: &str) -> Result<[HarmonicSign; HARMONICS_ORDERS], String> {
    let mut signs = HARMONICS_DEFAULT_SIGNS;
    if text.is_empty() || text.chars().count() > HARMONICS_ORDERS {
        return Err(format!(
            "expected 1 to {HARMONICS_ORDERS} signs (`+` or `-`, from H2 up), got {text:?}"
        ));
    }
    for (slot, c) in signs.iter_mut().zip(text.chars()) {
        *slot = match c {
            '+' => HarmonicSign::Positive,
            '-' => HarmonicSign::Negative,
            other => return Err(format!("sign must be `+` or `-`, got {other:?}")),
        };
    }
    Ok(signs)
}
