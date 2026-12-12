//! Master volume, balance and mute.

use super::*;

#[derive(Args, Debug)]
pub struct VolumeArgs {
    /// Master attenuation in dB (-120..=0). Omit with no flags to query.
    #[arg(allow_hyphen_values = true)]
    pub db: Option<f64>,
    /// Left/right balance in dB (-24..=24; negative attenuates right, positive attenuates left).
    #[arg(long, value_name = "DB", allow_hyphen_values = true)]
    pub balance: Option<f64>,
    /// Mute playback.
    #[arg(long, conflicts_with = "unmute")]
    pub mute: bool,
    /// Unmute playback.
    #[arg(long, conflicts_with = "mute")]
    pub unmute: bool,
    /// Hard ceiling for the volume in dB, or `none`.
    #[arg(long, value_name = "DB|none", allow_hyphen_values = true, value_parser = parse_opt_db)]
    pub ceiling: Option<OptDb>,
    /// What the PipeWire sink volume does: follow (drives the engine volume)
    /// or ignore (PipeWire scales the samples itself).
    #[arg(long, value_parser = parse_sink_volume)]
    pub sink_volume: Option<audivane_protocol::ipc::SinkVolumePolicy>,
    /// Guard against apps or the desktop raising the volume: off, lock or limit.
    #[arg(long, value_parser = parse_guard_mode)]
    pub guard: Option<audivane_protocol::ipc::GuardMode>,
    /// `limit`: fastest rise in dB per second (0 = only the caps).
    #[arg(long, value_name = "DB_PER_S")]
    pub rise: Option<f64>,
    /// `limit`: loudest an app stream may be set to in dB, or `none`.
    #[arg(long, value_name = "DB|none", allow_hyphen_values = true, value_parser = parse_opt_db)]
    pub stream_max: Option<OptDb>,
}

pub(crate) fn format_volume(v: &audivane_protocol::ipc::VolumeStatus) -> String {
    let vol_db = if v.volume_db == 0.0 { 0.0 } else { v.volume_db };
    let bal_db = if v.balance_db == 0.0 {
        0.0
    } else {
        v.balance_db
    };
    let mode = "software";
    let mute = if v.muted { ", MUTED" } else { "" };
    let mut extra = Vec::new();
    if v.hardware_muted {
        extra.push("the DAC's own mute is on (turn it on in the system mixer)".into());
    }
    if let Some(c) = v.ceiling_db {
        extra.push(format!("ceiling {c:.1} dB"));
    }
    if v.sink_volume != audivane_protocol::ipc::SinkVolumePolicy::Ignore {
        extra.push(format!(
            "sink volume {}",
            wire_name(serde_json::to_value(v.sink_volume))
        ));
    }
    if v.guard != audivane_protocol::ipc::GuardMode::Off {
        extra.push(format!(
            "guard {}",
            wire_name(serde_json::to_value(v.guard))
        ));
    }
    if v.blocked > 0 {
        extra.push(format!("{} blocked", v.blocked));
    }
    let extra = if extra.is_empty() {
        String::new()
    } else {
        format!(" ({})", extra.join(", "))
    };
    let bal = if bal_db.abs() < 1e-6 {
        "center".to_string()
    } else if bal_db < 0.0 {
        format!("{bal_db:+.1} dB (R {bal_db:.1} dB)")
    } else {
        format!("{bal_db:+.1} dB (L -{bal_db:.1} dB)")
    };
    format!("{vol_db:.1} dB, balance {bal}{mute} [{mode}]{extra}")
}

pub(crate) fn print_volume(v: &audivane_protocol::ipc::VolumeStatus) {
    println!("volume: {}", format_volume(v));
}

pub(crate) fn apply_volume_settings(
    v: &mut audivane_protocol::ipc::VolumeConfig,
    args: &VolumeArgs,
) {
    if let Some(OptDb(db)) = args.ceiling {
        v.max_volume_db = db;
    }
    if let Some(policy) = args.sink_volume {
        v.sink_volume = policy;
    }
    if let Some(mode) = args.guard {
        v.guard.mode = mode;
    }
    if let Some(rise) = args.rise {
        v.guard.max_rise_db_per_s = rise;
    }
    if let Some(OptDb(db)) = args.stream_max {
        v.guard.stream_max_db = db;
    }
}

pub(crate) fn volume_dispatch(client: &mut Client, args: VolumeArgs, json: bool) -> CtlResult<i32> {
    if args.edits_settings() {
        let mut cfg: EngineConfig = serde_json::from_value(client.call(Call::GetConfig)?)?;
        apply_volume_settings(&mut cfg.volume, &args);
        client.call(Call::SetConfig(cfg))?;
    }
    if !args.edits_level() {
        let status: audivane_protocol::ipc::Status =
            serde_json::from_value(client.call(Call::Status)?)?;
        let volume = match status.volume {
            Some(v) => v,
            None => {
                let current: EngineConfig = serde_json::from_value(client.call(Call::GetConfig)?)?;
                audivane_protocol::ipc::VolumeStatus::from_config(&current.volume)
            }
        };
        if json {
            print_json(&serde_json::to_value(volume)?)?;
        } else {
            print_volume(&volume);
        }
    } else {
        let current: EngineConfig = serde_json::from_value(client.call(Call::GetConfig)?)?;
        let volume_db = args.db.unwrap_or(current.volume.volume_db);
        let balance_db = args.balance.unwrap_or(current.volume.balance_db);
        let muted = if args.mute {
            true
        } else if args.unmute {
            false
        } else {
            current.volume.muted
        };
        let value = client.call(Call::SetVolume {
            volume_db,
            balance_db,
            muted,
        })?;
        if json {
            print_json(&value)?;
        } else {
            let status: audivane_protocol::ipc::VolumeStatus = serde_json::from_value(value)?;
            print_volume(&status);
        }
    }
    Ok(0)
}

/// `avdsp ctl hw-volume [DB] [--device D]`: show the DACs' hardware
/// levels, or set one (the master's by default).
pub(crate) fn hw_volume(
    client: &mut Client,
    db: Option<f64>,
    device: Option<String>,
    json: bool,
) -> CtlResult<i32> {
    let value = match db {
        Some(level_db) => {
            let device = match device {
                Some(d) => d,
                None => {
                    let cfg: EngineConfig = serde_json::from_value(client.call(Call::GetConfig)?)?;
                    cfg.device
                }
            };
            let rows: Vec<audivane_protocol::ipc::HardwareVolume> =
                serde_json::from_value(client.call(Call::GetHardwareVolume)?)?;
            let Some(row) = rows.into_iter().find(|r| r.outputs.contains(&device)) else {
                bail!("{device:?} is not one of Audivane's outputs.");
            };
            let Some(card_token) = row.card_token else {
                bail!(
                    "{}",
                    row.reason
                        .as_deref()
                        .unwrap_or("The DAC has no mixer token.")
                );
            };
            let v = client.call(Call::SetHardwareVolume {
                device,
                card_token,
                level_db,
            })?;
            serde_json::Value::Array(vec![v])
        }
        None => client.call(Call::GetHardwareVolume)?,
    };
    if json {
        print_json(&value)?;
        return Ok(0);
    }
    let all: Vec<audivane_protocol::ipc::HardwareVolume> = serde_json::from_value(value)?;
    for v in &all {
        println!("{}", format_hw_volume(v));
    }
    Ok(0)
}

pub(crate) fn format_hw_volume(v: &audivane_protocol::ipc::HardwareVolume) -> String {
    let on = v.outputs.join(", ");
    match (v.level_db, v.min_db, v.max_db) {
        (Some(level), Some(min), Some(max)) if v.available => format!(
            "{on}: {level:.2} dB ({}, {min:.1} to {max:.1} dB)",
            v.control.as_deref().unwrap_or("mixer"),
        ),
        _ => format!(
            "{on}: unavailable ({})",
            v.reason.as_deref().unwrap_or("no reason given")
        ),
    }
}
