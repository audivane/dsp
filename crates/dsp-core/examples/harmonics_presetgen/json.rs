use super::ORDERS;
use super::clip_fit::{BLOCK_SHIFTS, BLOCK_SPAN, ClipFit, SideFit};
use super::presets::Preset;
use super::projection::signed_db;
use std::fmt::Write as _;

// ---------------------------------------------------------------------- JSON

pub(super) fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c < ' ' => write!(out, "\\u{:04x}", c as u32).unwrap(),
            c => out.push(c),
        }
    }
    out
}

/// Fixed-point JSON number; `-0.0` is normalised so the output has no `-0.000`.
pub(super) fn num(v: f64, decimals: usize) -> String {
    let v = if v == 0.0 { 0.0 } else { v };
    if v.is_finite() {
        format!("{:.*}", decimals, v)
    } else {
        "null".to_string()
    }
}

fn harmonics_json(h: &[f64; ORDERS + 1]) -> String {
    let mut out = String::from("{");
    for (k, &hk) in h.iter().enumerate().skip(2) {
        if k > 2 {
            out.push_str(", ");
        }
        write!(out, "\"h{k}\": {}", num(signed_db(hk), 3)).unwrap();
    }
    out.push('}');
    out
}

fn side_json(s: &SideFit) -> String {
    format!(
        "{{\"headroom\": {}, \"knee\": {}, \"conduct\": {}, \"onset\": {}, \"conduct_from\": {}, \"fit_rms\": {}, \"fit_max\": {}}}",
        num(s.headroom, 4),
        num(s.knee, 3),
        num(s.conduct, 4),
        num(s.onset, 4),
        num(s.from, 4),
        num(s.rms, 5),
        num(s.max, 5)
    )
}

fn clip_json(c: &ClipFit) -> String {
    let mut out = format!(
        "{{\"device\": \"{}\", \"positive\": {}, \"negative\": {}",
        c.device,
        side_json(&c.pos),
        side_json(&c.neg)
    );
    if let Some((charge, recover)) = c.blocking {
        write!(
            out,
            ", \"blocking\": {{\"charge_ms\": {}, \"recover_ms\": {}",
            num(charge, 3),
            num(recover, 3)
        )
        .unwrap();
        if let Some(sc) = &c.curves {
            let list =
                |v: &[f64], d: usize| v.iter().map(|x| num(*x, d)).collect::<Vec<_>>().join(", ");
            write!(
                out,
                ", \"curves\": {{\"shifts\": [{}], \"span\": {}, \"deltas\": [{}], \"load_follow\": {}, \"load_ms\": {}}}",
                list(&BLOCK_SHIFTS, 3),
                num(BLOCK_SPAN, 3),
                sc.deltas.iter().map(|t| format!("[{}]", list(t, 5))).collect::<Vec<_>>().join(", "),
                num(sc.load_follow, 4),
                num(sc.load_ms, 3)
            )
            .unwrap();
        }
        out.push('}');
    }
    if let Some(r) = c.recovery_ms {
        write!(out, ", \"recovery_ms\": {}", num(r, 3)).unwrap();
    }
    out.push_str(", \"checks\": [");
    for (i, (u, dev, fit)) in c.checks.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        write!(
            out,
            "{{\"u\": {}, \"device\": {}, \"fitted\": {}}}",
            num(*u, 2),
            num(*dev, 4),
            num(*fit, 4)
        )
        .unwrap();
    }
    out.push_str("]}");
    out
}

fn operating_point_json(op: &[(&str, f64)]) -> String {
    let mut out = String::from("{");
    for (i, (key, value)) in op.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        write!(out, "\"{key}\": {}", num(*value, 3)).unwrap();
    }
    out.push('}');
    out
}

pub(super) fn emit_json(presets: &[Preset]) -> String {
    let mut out = String::new();
    writeln!(out, "{{").unwrap();
    writeln!(out, "  \"schema\": \"audivane-harmonics-presetgen/1\",").unwrap();
    writeln!(
        out,
        "  \"reference\": {{\"level_dbfs\": 0.000, \"frequency_hz\": 1000.000}},"
    )
    .unwrap();
    writeln!(out, "  \"conventions\": {{").unwrap();
    writeln!(
        out,
        "    \"harmonic_levels\": \"signed dBc at 0 dBFS relative to the fundamental: \
         amplitude = -sign(x) * 10^(-|x|/20); negative = same polarity, positive = \
         inverted; -120 = floored at the engine's minimum\","
    )
    .unwrap();
    writeln!(
        out,
        "    \"fundamental_db\": \"dB relative to the full-scale fundamental; it can sit \
         above the input dBFS at low levels because the table is normalised at 0 dBFS\","
    )
    .unwrap();
    writeln!(
        out,
        "    \"levels_at_dbfs\": \"model levels from the same table; not a re-fit at each \
         input level\","
    )
    .unwrap();
    writeln!(
        out,
        "    \"model\": \"parallel Chebyshev terms T2..T9 with the linear path calibrated \
         so a full-scale sine has unit fundamental (wave-2 layer; static, \
         frequency-independent)\""
    )
    .unwrap();
    writeln!(out, "  }},").unwrap();
    writeln!(out, "  \"presets\": [").unwrap();
    for (i, preset) in presets.iter().enumerate() {
        writeln!(out, "    {{").unwrap();
        writeln!(out, "      \"name\": \"{}\",", json_escape(preset.name)).unwrap();
        writeln!(out, "      \"device\": \"{}\",", json_escape(preset.device)).unwrap();
        writeln!(
            out,
            "      \"operating_point\": {},",
            operating_point_json(&preset.operating_point)
        )
        .unwrap();
        writeln!(out, "      \"harmonics\": {},", harmonics_json(&preset.h)).unwrap();
        writeln!(out, "      \"levels_at_dbfs\": [").unwrap();
        for (j, check) in preset.checks.iter().enumerate() {
            write!(
                out,
                "        {{\"input_dbfs\": {}, \"fundamental_db\": {}, \"harmonics\": {}}}",
                num(check.input_dbfs, 1),
                num(check.fundamental_db, 3),
                harmonics_json(&check.h)
            )
            .unwrap();
            writeln!(
                out,
                "{}",
                if j + 1 < preset.checks.len() { "," } else { "" }
            )
            .unwrap();
        }
        writeln!(out, "      ],").unwrap();
        if let Some(c) = &preset.clip {
            writeln!(out, "      \"clip\": {},", clip_json(c)).unwrap();
        }
        writeln!(out, "      \"source\": \"{}\"", json_escape(&preset.source)).unwrap();
        writeln!(
            out,
            "    }}{}",
            if i + 1 < presets.len() { "," } else { "" }
        )
        .unwrap();
    }
    writeln!(out, "  ]").unwrap();
    writeln!(out, "}}").unwrap();
    out
}
