//! Formatting helpers shared by several commands.

use super::*;

pub(crate) fn print_json(value: &Value) -> CtlResult<()> {
    // `config get` is the common case and is much nicer pretty-printed.
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

/// The wire (snake_case) name of a protocol enum, from its JSON value.
pub(crate) fn wire_name(value: serde_json::Result<serde_json::Value>) -> String {
    value
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

/// The `notes` of a mutation's reply, one per line.
pub(crate) fn print_notes(reply: &Value) {
    for note in reply
        .get("notes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        println!("  note: {note}");
    }
}

pub(crate) fn truncate(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_string();
    }
    let mut out: String = text.chars().take(width.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Optional `"notes"` array some replies carry (e.g. `ab set` when chain B was
/// realigned with chain A).
pub(crate) fn reply_notes(value: &Value) -> Vec<String> {
    value
        .get("notes")
        .and_then(Value::as_array)
        .map(|notes| {
            notes
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn format_speed(speed: f64) -> String {
    let s = format!("{speed:.4}");
    let trimmed = s.trim_end_matches('0').trim_end_matches('.');
    trimmed.to_string()
}

pub(crate) fn khz(rate: u32) -> String {
    let k = f64::from(rate) / 1000.0;
    if (k - k.round()).abs() < 1e-9 {
        format!("{k:.0} kHz")
    } else {
        format!("{} kHz", format!("{k:.3}").trim_end_matches('0'))
    }
}
