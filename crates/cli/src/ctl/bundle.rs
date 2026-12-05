//! Room-calibration bundles.

use super::*;

#[derive(Subcommand, Debug)]
pub enum BundleCommand {
    /// Load the bundle manifest FILE (replacing the loaded one): checked
    /// whole, applied as one edit; on any error nothing changes.
    Load { file: String },
    /// Remove the loaded calibration (the followers' trims and patches put
    /// back).
    Unload,
    /// The loaded calibration.
    Show,
    /// A/B of calibrations on the master: side B is chain A with FILE's
    /// calibration in place of the loaded one (`--none`: without one).
    Ab {
        #[arg(required_unless_present = "none", conflicts_with = "none")]
        file: Option<String>,
        #[arg(long)]
        none: bool,
    },
    /// Switch the loaded calibration on or off without unloading it. Off,
    /// the main speakers play without it and its followers (a sub) are
    /// muted.
    Enable {
        #[arg(value_enum)]
        state: OnOff,
    },
    /// Set one calibration part's level (its gain, dB; `--reset`: the
    /// manifest's). `--device` names a follower part; left out, the master's.
    Gain {
        #[arg(long)]
        device: Option<String>,
        #[arg(
            required_unless_present = "reset",
            conflicts_with = "reset",
            allow_negative_numbers = true
        )]
        db: Option<f64>,
        #[arg(long)]
        reset: bool,
    },
}

pub(crate) fn bundle_dispatch(
    client: &mut Client,
    command: BundleCommand,
    json: bool,
) -> CtlResult<i32> {
    use audivane_protocol::ipc::CalibrationStatus;
    let abs = |f: &str| {
        std::fs::canonicalize(f)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| f.to_string())
    };
    let value = match command {
        BundleCommand::Load { file } => client.call(Call::BundleLoad { path: abs(&file) })?,
        BundleCommand::Unload => {
            let v = client.call(Call::BundleUnload)?;
            if json {
                println!("{}", serde_json::to_string(&v)?);
            } else {
                for n in v
                    .get("notes")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                {
                    eprintln!("note: {n}");
                }
                println!("room calibration removed");
            }
            return Ok(0);
        }
        BundleCommand::Show => client.call(Call::BundleShow)?,
        BundleCommand::Ab { file, none } => client.call(Call::BundleAb {
            path: if none { None } else { file.as_deref().map(abs) },
        })?,
        BundleCommand::Enable { state } => client.call(Call::BundleEnable {
            on: state == OnOff::On,
        })?,
        BundleCommand::Gain { device, db, reset } => client.call(Call::BundleGain {
            device,
            gain_db: if reset { None } else { db },
        })?,
    };
    if json {
        println!("{}", serde_json::to_string(&value)?);
        return Ok(0);
    }
    if let Some(notes) = value.get("notes").and_then(Value::as_array) {
        for n in notes.iter().filter_map(Value::as_str) {
            eprintln!("note: {n}");
        }
    }
    if value.get("current").is_some() {
        // `bundle ab`: the A/B status.
        let st: audivane_protocol::ipc::AbStatus = serde_json::from_value(value)?;
        println!(
            "A/B on: B is chain A with the other calibration (offset {:+.2} dB); \
                     `ab select b` switches",
            st.offset_db
        );
        return Ok(0);
    }
    match serde_json::from_value::<Option<CalibrationStatus>>(value)? {
        None => println!("no room calibration loaded"),
        Some(c) => {
            println!(
                "{} ({}, designed at {} Hz){}",
                c.label,
                c.path,
                c.design_rate_hz,
                if c.enabled {
                    ""
                } else {
                    ": off (the followers are muted)"
                }
            );
            if let Some(n) = &c.notes {
                println!("  notes: {n}");
            }
            for d in &c.devices {
                println!(
                    "  {:<8} {}: {} filter{}, {:+.1} dB{}{}{}",
                    d.role,
                    d.device,
                    d.entries,
                    if d.entries == 1 { "" } else { "s" },
                    d.gain_db,
                    if d.gain_db == d.manifest_gain_db {
                        String::new()
                    } else {
                        format!(" (bundle {:+.1} dB)", d.manifest_gain_db)
                    },
                    if d.role == "follower" {
                        format!(", trim {:+.3} ms", d.trim_ms)
                    } else {
                        String::new()
                    },
                    if d.installed {
                        ""
                    } else {
                        " (not installed: removed since)"
                    }
                );
            }
            for w in &c.warnings {
                println!("  warning: {w}");
            }
        }
    }
    Ok(0)
}
