//! Parse speaker and headphone impedance curves exported as plain text:
//! REW impedance exports, ZMA files (LspCAD, VituixCAD, etc.) and CSV.
//!
//! Each data row holds 2 or 3 numbers: frequency in Hz, magnitude in ohms,
//! and an optional phase in degrees. Columns may be separated by whitespace,
//! tabs, commas or semicolons (with semicolons, a comma is treated as a
//! decimal point). Blank lines, comment lines (`*`, `#`, `;`, `//`) and
//! leading header text are skipped.

use crate::output_stage::{
    IMPEDANCE_MAX_HZ, IMPEDANCE_MAX_OHM, IMPEDANCE_MIN_HZ, IMPEDANCE_MIN_OHM, ImpedanceCurve,
    ImpedancePoint,
};

/// Target maximum number of points kept after thinning a dense export.
pub const IMPEDANCE_IMPORT_MAX_POINTS: usize = 500;

/// Result of parsing an impedance text file.
#[derive(Clone, Debug, PartialEq)]
pub struct ParsedImpedance {
    pub curve: ImpedanceCurve,
    /// Data rows parsed from the text before duplicate merging and thinning.
    pub raw_points: usize,
    /// Input rows whose phase exceeded +-90 degrees and was clamped.
    pub clamped_phase_points: usize,
    /// True when the curve was resampled to [`IMPEDANCE_IMPORT_MAX_POINTS`]
    /// log-spaced points.
    pub thinned: bool,
}

/// Parse an impedance text file into a validated [`ImpedanceCurve`].
///
/// Errors explain what failed and include the 1-based line number when a
/// specific line is at fault.
pub fn parse_impedance_text(
    text: &str,
    name: impl Into<String>,
) -> Result<ParsedImpedance, String> {
    let mut rows: Vec<ImpedancePoint> = Vec::new();
    let mut has_phase: Option<bool> = None;
    let mut clamped_phase_points: usize = 0;

    for (idx, raw_line) in text.lines().enumerate() {
        let line_no = idx + 1;
        let line = if idx == 0 {
            raw_line.strip_prefix('\u{feff}').unwrap_or(raw_line)
        } else {
            raw_line
        }
        .trim();

        if line.is_empty() || is_comment(line) {
            continue;
        }

        let (fields, decimal_comma) = split_fields(line);
        if fields.is_empty() {
            continue;
        }

        // Before the first data row, skip header lines whose leading field is
        // text rather than a number (e.g. "Freq(Hz), Impedance(Ohm), Phase").
        if rows.is_empty() && parse_number(fields[0], decimal_comma).is_err() {
            continue;
        }

        if fields.len() != 2 && fields.len() != 3 {
            return Err(format!(
                "line {line_no}: expected 2 or 3 numbers (hz, ohm[, deg]), got {}",
                fields.len()
            ));
        }

        let hz = parse_number(fields[0], decimal_comma)
            .map_err(|e| format!("line {line_no}: invalid frequency {:?} ({e})", fields[0]))?;
        if !(IMPEDANCE_MIN_HZ..=IMPEDANCE_MAX_HZ).contains(&hz) {
            return Err(format!(
                "line {line_no}: frequency must be between {IMPEDANCE_MIN_HZ} and {IMPEDANCE_MAX_HZ} Hz (got {hz})"
            ));
        }

        let ohm = parse_number(fields[1], decimal_comma)
            .map_err(|e| format!("line {line_no}: invalid impedance {:?} ({e})", fields[1]))?;
        if !(IMPEDANCE_MIN_OHM..=IMPEDANCE_MAX_OHM).contains(&ohm) {
            return Err(format!(
                "line {line_no}: impedance must be between {IMPEDANCE_MIN_OHM} and {IMPEDANCE_MAX_OHM} ohms (got {ohm})"
            ));
        }

        let row_has_phase = fields.len() == 3;
        match has_phase {
            None => has_phase = Some(row_has_phase),
            Some(expected) if expected != row_has_phase => {
                return Err(if expected {
                    format!("line {line_no}: missing phase column (earlier rows included phase)")
                } else {
                    format!("line {line_no}: unexpected phase column (earlier rows had no phase)")
                });
            }
            Some(_) => {}
        }

        let deg = if row_has_phase {
            let raw_deg = parse_number(fields[2], decimal_comma)
                .map_err(|e| format!("line {line_no}: invalid phase {:?} ({e})", fields[2]))?;
            if raw_deg.abs() > 90.0 {
                clamped_phase_points += 1;
            }
            Some(raw_deg.clamp(-90.0, 90.0))
        } else {
            None
        };

        rows.push(ImpedancePoint { hz, ohm, deg });
    }

    if rows.is_empty() {
        return Err("no impedance data rows found".into());
    }

    let raw_points = rows.len();
    let merged = sort_and_merge(rows);
    let thinned = merged.len() > IMPEDANCE_IMPORT_MAX_POINTS;
    let points = if thinned {
        thin_log_spaced(&merged, IMPEDANCE_IMPORT_MAX_POINTS)
    } else {
        merged
    };

    let curve = ImpedanceCurve {
        name: name.into(),
        points,
    };
    curve.validate()?;

    Ok(ParsedImpedance {
        curve,
        raw_points,
        clamped_phase_points,
        thinned,
    })
}

fn is_comment(trimmed: &str) -> bool {
    trimmed.starts_with('*')
        || trimmed.starts_with('#')
        || trimmed.starts_with(';')
        || trimmed.starts_with("//")
}

fn strip_quotes(s: &str) -> &str {
    let t = s.trim();
    t.strip_prefix('"')
        .and_then(|inner| inner.strip_suffix('"'))
        .map(str::trim)
        .unwrap_or(t)
}

/// Split one trimmed data line into fields and report whether commas inside
/// fields represent decimal points (true for semicolon-delimited lines).
fn split_fields(line: &str) -> (Vec<&str>, bool) {
    if line.contains(';') {
        let fields = line.split(';').map(strip_quotes).collect();
        (fields, true)
    } else if line.contains(',') {
        let fields = line.split(',').map(strip_quotes).collect();
        (fields, false)
    } else {
        let fields = line.split_whitespace().map(strip_quotes).collect();
        (fields, false)
    }
}

fn parse_number(token: &str, decimal_comma: bool) -> Result<f64, &'static str> {
    if token.is_empty() {
        return Err("empty value");
    }
    let val = if decimal_comma && token.contains(',') {
        let normalized = token.replace(',', ".");
        normalized.parse::<f64>().map_err(|_| "not a number")?
    } else {
        token.parse::<f64>().map_err(|_| "not a number")?
    };
    if !val.is_finite() {
        return Err("not finite");
    }
    Ok(val)
}

/// Sort points by frequency and merge duplicates (geometric mean of magnitude,
/// arithmetic mean of phase).
fn sort_and_merge(mut rows: Vec<ImpedancePoint>) -> Vec<ImpedancePoint> {
    rows.sort_by(|a, b| a.hz.total_cmp(&b.hz));

    let mut out: Vec<ImpedancePoint> = Vec::with_capacity(rows.len());
    let mut i = 0;
    while i < rows.len() {
        let f0 = rows[i].hz;
        let mut ln_z_sum = rows[i].ohm.ln();
        let mut deg_sum = rows[i].deg.unwrap_or(0.0);
        let has_deg = rows[i].deg.is_some();
        let mut count = 1usize;

        while i + count < rows.len() {
            let next_hz = rows[i + count].hz;
            if (next_hz - f0).abs() <= f0 * 1e-12 {
                ln_z_sum += rows[i + count].ohm.ln();
                if has_deg {
                    deg_sum += rows[i + count].deg.unwrap_or(0.0);
                }
                count += 1;
            } else {
                break;
            }
        }

        let n = count as f64;
        out.push(ImpedancePoint {
            hz: f0,
            ohm: (ln_z_sum / n).exp(),
            deg: has_deg.then(|| (deg_sum / n).clamp(-90.0, 90.0)),
        });
        i += count;
    }
    out
}

/// Resample a sorted, strictly increasing curve onto `target` log-spaced
/// frequencies by interpolating `ln|Z|` and phase linearly in `ln(f)`.
fn thin_log_spaced(points: &[ImpedancePoint], target: usize) -> Vec<ImpedancePoint> {
    let n = points.len();
    debug_assert!(n > target && target >= 2);

    let f_min = points[0].hz;
    let f_max = points[n - 1].hz;
    let ln_min = f_min.ln();
    let ln_max = f_max.ln();

    let mut out = Vec::with_capacity(target);
    let mut cursor = 0usize;

    for i in 0..target {
        if i == 0 {
            out.push(points[0]);
            continue;
        }
        if i + 1 == target {
            out.push(points[n - 1]);
            continue;
        }
        let frac = i as f64 / (target - 1) as f64;
        let ln_f = ln_min + (ln_max - ln_min) * frac;
        let f = ln_f.exp();

        while cursor + 2 < n && points[cursor + 1].hz < f {
            cursor += 1;
        }
        let p0 = points[cursor];
        let p1 = points[cursor + 1];
        let denom = p1.hz.ln() - p0.hz.ln();
        let t = if denom > 0.0 {
            ((ln_f - p0.hz.ln()) / denom).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let ohm = (p0.ohm.ln() * (1.0 - t) + p1.ohm.ln() * t).exp();
        let deg = match (p0.deg, p1.deg) {
            (Some(d0), Some(d1)) => Some((d0 * (1.0 - t) + d1 * t).clamp(-90.0, 90.0)),
            _ => None,
        };
        out.push(ImpedancePoint { hz: f, ohm, deg });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rew_export() {
        let text = "\
* Impedance data saved by REW V5.30
* Source: Speaker L
* Dated: 2026-11-27
*
* Freq(Hz) Impedance(Ohms) Phase(degrees)
20.000\t12.400\t35.200
100.000\t24.800\t-12.500
1000.000\t7.900\t8.100
20000.000\t18.200\t42.000
";
        let parsed = parse_impedance_text(text, "Speaker L").unwrap();
        assert_eq!(parsed.curve.name, "Speaker L");
        assert_eq!(parsed.raw_points, 4);
        assert_eq!(parsed.clamped_phase_points, 0);
        assert!(!parsed.thinned);
        assert_eq!(parsed.curve.points.len(), 4);
        assert_eq!(parsed.curve.points[0].hz, 20.0);
        assert_eq!(parsed.curve.points[0].ohm, 12.4);
        assert_eq!(parsed.curve.points[0].deg, Some(35.2));
    }

    #[test]
    fn parses_zma_whitespace_and_comments() {
        let text = "\
// VituixCAD ZMA export
# 8-ohm woofer
; comment line starting with semicolon
Freq [Hz]   |Z| [Ohm]   Phase [deg]
  10.0     8.10     5.0
  50.0    28.50     0.0
 500.0     6.80    10.2
25000.0   22.40    55.0
";
        let parsed = parse_impedance_text(text, "Woofer").unwrap();
        assert_eq!(parsed.curve.points.len(), 4);
        assert_eq!(parsed.curve.points[3].hz, 25_000.0);
        assert_eq!(parsed.curve.points[3].deg, Some(55.0));
    }

    #[test]
    fn parses_csv_two_columns_no_phase() {
        let text = "\u{feff}Frequency (Hz),Magnitude (Ohm)\r\n\
20, 8.5\r\n\
1000, 7.2\r\n\
20000, 14.1\r\n";
        let parsed = parse_impedance_text(text, "CSV 2-col").unwrap();
        assert_eq!(parsed.curve.points.len(), 3);
        assert!(parsed.curve.points.iter().all(|p| p.deg.is_none()));
        assert_eq!(parsed.curve.points[1].ohm, 7.2);
    }

    #[test]
    fn parses_semicolon_european_decimal_comma() {
        let text = "\
Frequenz;Impedanz;Phase
15,5; 9,25; 20,5
100,0; 22,50; -15,25
20000,0; 16,75; 48,0
";
        let parsed = parse_impedance_text(text, "EU CSV").unwrap();
        assert_eq!(parsed.curve.points.len(), 3);
        assert!((parsed.curve.points[0].hz - 15.5).abs() < 1e-12);
        assert!((parsed.curve.points[0].ohm - 9.25).abs() < 1e-12);
        assert_eq!(parsed.curve.points[0].deg, Some(20.5));
        assert_eq!(parsed.curve.points[1].deg, Some(-15.25));
    }

    #[test]
    fn sorts_merges_duplicates_and_clamps_phase() {
        let text = "\
20000, 16.0, 95.5
20, 8.0, -93.0
1000, 4.0, 10.0
1000, 16.0, 30.0
";
        let parsed = parse_impedance_text(text, "Unsorted").unwrap();
        assert_eq!(parsed.raw_points, 4);
        assert_eq!(parsed.clamped_phase_points, 2);
        assert_eq!(parsed.curve.points.len(), 3);
        assert_eq!(parsed.curve.points[0].hz, 20.0);
        assert_eq!(parsed.curve.points[0].deg, Some(-90.0));
        // Geometric mean of 4 and 16 is 8; arithmetic mean of 10 and 30 is 20.
        assert_eq!(parsed.curve.points[1].hz, 1000.0);
        assert!((parsed.curve.points[1].ohm - 8.0).abs() < 1e-12);
        assert!((parsed.curve.points[1].deg.unwrap() - 20.0).abs() < 1e-12);
        assert_eq!(parsed.curve.points[2].hz, 20_000.0);
        assert_eq!(parsed.curve.points[2].deg, Some(90.0));
    }

    #[test]
    fn thins_dense_export_with_log_interpolation() {
        // Power law Z(f) = 4 * (f / 20)^0.25 => ln|Z| is linear in ln(f),
        // and phase = 20 * log10(f / 20) is also linear in ln(f).
        // Thinning must reproduce both to floating-point precision.
        let mut text = String::from("* Dense export\n");
        let n = 2_400;
        let f_lo = 10.0_f64;
        let f_hi = 40_000.0_f64;
        for i in 0..n {
            let t = i as f64 / (n - 1) as f64;
            let f = f_lo * (f_hi / f_lo).powf(t);
            let z = 4.0 * (f / 20.0).powf(0.25);
            let deg = 20.0 * (f / 20.0).log10();
            text.push_str(&format!("{f:.6} {z:.6} {deg:.6}\n"));
        }
        let parsed = parse_impedance_text(&text, "Dense").unwrap();
        assert_eq!(parsed.raw_points, n);
        assert!(parsed.thinned);
        assert_eq!(parsed.curve.points.len(), IMPEDANCE_IMPORT_MAX_POINTS);
        assert!((parsed.curve.points[0].hz - f_lo).abs() < 1e-5);
        assert!((parsed.curve.points.last().unwrap().hz - f_hi).abs() < 1e-4);

        for p in &parsed.curve.points {
            let expected_z = 4.0 * (p.hz / 20.0).powf(0.25);
            let expected_deg = 20.0 * (p.hz / 20.0).log10();
            assert!(
                (p.ohm - expected_z).abs() / expected_z < 1e-5,
                "at {} Hz: got {}, expected {}",
                p.hz,
                p.ohm,
                expected_z
            );
            assert!(
                (p.deg.unwrap() - expected_deg).abs() < 1e-4,
                "at {} Hz: got {:?}, expected {}",
                p.hz,
                p.deg,
                expected_deg
            );
        }
    }

    #[test]
    fn errors_report_line_numbers_and_reasons() {
        // Bad number on line 3.
        let err =
            parse_impedance_text("Freq, Ohm\n20, 8\n100, oops\n20000, 10\n", "x").unwrap_err();
        assert!(err.contains("line 3"), "{err}");
        assert!(err.contains("impedance"), "{err}");

        // Wrong column count on line 2.
        let err =
            parse_impedance_text("20, 8, 10\n100, 8, 10, 99\n20000, 8, 10\n", "x").unwrap_err();
        assert!(err.contains("line 2"), "{err}");
        assert!(err.contains("2 or 3"), "{err}");

        // Mixed phase presence on line 3.
        let err = parse_impedance_text("20 8 10\n1000 8 5\n20000 8\n", "x").unwrap_err();
        assert!(err.contains("line 3"), "{err}");
        assert!(err.contains("phase"), "{err}");

        // Frequency out of range on line 2.
        let err = parse_impedance_text("20 8\n0.2 8\n20000 8\n", "x").unwrap_err();
        assert!(err.contains("line 2"), "{err}");
        assert!(err.contains("frequency"), "{err}");

        // Does not cover 20..20000 Hz.
        let err = parse_impedance_text("50 8\n1000 8\n10000 8\n", "x").unwrap_err();
        assert!(err.contains("20 Hz to 20000 Hz"), "{err}");

        // Empty / comments only.
        let err = parse_impedance_text("* only comments\n\n# nothing\n", "x").unwrap_err();
        assert!(err.contains("no impedance data"), "{err}");
    }
}
