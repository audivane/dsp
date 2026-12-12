//! Follower devices.

use super::*;
use audivane_protocol::ipc::{FollowerLimit, OutputEqMode, OutputEqState};

#[derive(Args, Debug)]
#[command(args_conflicts_with_subcommands = true)]
pub struct FollowerArgs {
    #[command(subcommand)]
    pub command: Option<FollowerCommand>,
    /// A listed follower's device, to edit.
    #[arg(value_name = "DEVICE")]
    pub device: Option<String>,
    #[command(flatten)]
    pub set: FollowerSetArgs,
}

#[derive(Subcommand, Debug)]
pub enum FollowerCommand {
    /// Show or set the maximum extra outputs (default 3, 0 for main only).
    ///
    /// The first N saved followers count, including muted devices. The rest
    /// close and stay muted when they return. More devices use CPU and memory
    /// and can cause dropouts. Any suggested lower limit is advisory.
    Limit {
        #[arg(value_name = "N")]
        max_followers: Option<u32>,
    },
    /// Inspect or change a follower's EQ by output ID. Run `eq list` for IDs and revision.
    Eq {
        #[command(subcommand)]
        command: FollowerEqCommand,
    },
    /// Add a follower on DEVICE (e.g. hw:CARD=USB,DEV=0). New manual
    /// followers start muted at the main level and follow it by default.
    /// Enable with `follower DEVICE --enabled on` after checking the level.
    Add {
        device: String,
        #[command(flatten)]
        set: FollowerSetArgs,
    },
    /// Remove the follower on DEVICE.
    Remove { device: String },
}

#[derive(Args, Debug, Default)]
pub struct FollowerSetArgs {
    /// Its delay behind the main output, ms (-50..=50).
    #[arg(long, value_name = "MS", allow_hyphen_values = true)]
    pub trim_ms: Option<f64>,
    /// Its own digital volume, dB (-120..=0); following the main volume,
    /// the level it plays at now.
    #[arg(long, value_name = "DB", allow_hyphen_values = true)]
    pub volume_db: Option<f64>,
    /// Follow the main volume (on): its changes, balance and mute move this
    /// device too, keeping its level relative to the main one. Off gives it
    /// independent volume. New manual followers default to on.
    #[arg(long, value_enum)]
    pub follow_volume: Option<OnOff>,
    /// Heard (on) or muted in sync (off, the default for new manual followers).
    #[arg(long, value_enum)]
    pub enabled: Option<OnOff>,
    /// The device channels (from 0) its left and right play on, e.g. `2,3`
    /// (`0,1`: the first two).
    #[arg(long, value_name = "L,R", value_parser = parse_output_channels)]
    pub output_channels: Option<OutputChannels>,
    /// Its own chain: a JSON merge patch over chain A (inline JSON, or a
    /// file holding it), e.g. '{"convolution":[{"ir_path":"/abs/sub.wav"}]}'.
    /// Replaces the whole patch, including any own EQ. `{}` clears it.
    #[arg(long, value_name = "JSON|FILE", conflicts_with = "no_chain_patch")]
    pub chain_patch: Option<String>,
    /// Play chain A again (clear its own chain).
    #[arg(long)]
    pub no_chain_patch: bool,
    /// Its device period, ms (5..=50, as the nearest power of two of
    /// frames; 0: the default, about 5 ms). Shorter needs less of the main
    /// output's alignment. It reopens the device.
    #[arg(long, value_name = "MS")]
    pub period_ms: Option<f64>,
}

/// A `--chain-patch` value: inline JSON, else a file holding it.
pub(crate) fn chain_patch_arg(arg: &str) -> CtlResult<serde_json::Value> {
    let text = if arg.trim_start().starts_with('{') {
        arg.to_string()
    } else {
        std::fs::read_to_string(arg).with_context(|| format!("reading the chain patch {arg}"))?
    };
    let v: serde_json::Value =
        serde_json::from_str(&text).context("the chain patch is not valid JSON")?;
    if !v.is_object() {
        bail!("the chain patch must be a JSON object (a merge patch on chain A)");
    }
    Ok(v)
}

pub(crate) fn format_follower(f: &FollowerStatus) -> String {
    let state = match f.state {
        FollowerState::Parked => "parked",
        FollowerState::Off => "off",
        FollowerState::Opening => "opening",
        FollowerState::Locking => "locking",
        FollowerState::Locked => "locked",
        FollowerState::Muted => "muted",
        FollowerState::Unaligned => "unaligned",
        FollowerState::Lost => "lost",
    };
    let mut s = format!("{} {state}", f.device);
    if f.state == FollowerState::Unaligned || f.offset_ms > 0.0 {
        s += &format!(
            " ({:.0} ms late; a smaller period on it helps)",
            f.offset_ms
        );
    }
    if !f.enabled {
        s += ", disabled";
    }
    if !f.own_chain.is_empty() {
        s += &format!(", own chain: {} differs", f.own_chain.join(", "));
    }
    let level = f.level_db.unwrap_or(f.volume_db);
    s += &format!(
        ", trim {:+.2} ms, volume {level:.1} dB{}",
        f.trim_ms,
        if f.follow_volume {
            ", follows the main volume"
        } else {
            ""
        }
    );
    if f.output_channels.is_some() || f.device_channels > 2 {
        let pair = f.output_channels.unwrap_or(OutputChannels::DEFAULT);
        s += &format!(", left/right on {pair}");
        if f.device_channels > 0 {
            s += &format!(" of {}", f.device_channels);
        }
    }
    if f.device_rate > 0 {
        s += &format!(
            ", {:+.2} ppm, error {:.2} frames, {} Hz × {} ({:.1} ms), latency {:.1} ms, skips {}, xruns {}",
            f.ppm,
            f.phase_error_frames,
            f.device_rate,
            f.period,
            f64::from(f.period) * 1e3 / f64::from(f.device_rate),
            f.latency_ms,
            f.skips,
            f.xruns
        );
    }
    if let Some(n) = f.need_ms {
        s += &format!(", needs {n:.1} ms of alignment");
    }
    if let Some(e) = &f.error {
        s += &format!(", error: {e}");
    }
    s
}

pub(super) fn follower_limit_call(limit: Option<u32>) -> Call {
    match limit {
        None => Call::GetFollowerLimit,
        Some(max_followers) => Call::SetMaxFollowers { max_followers },
    }
}

pub(super) fn format_follower_limit(limit: &FollowerLimit) -> String {
    let mut text = format!("Maximum extra outputs: {}", limit.max_followers);
    if let Some(n) = limit.suggested_max_followers {
        text += &format!(
            "\nEstimated CPU use exceeds the budget. Consider a limit of {n} (approximate)."
        );
    }
    text
}

pub(crate) fn follower_dispatch(
    client: &mut Client,
    args: FollowerArgs,
    json: bool,
) -> CtlResult<i32> {
    let call = |device: String,
                if_output_id: Option<String>,
                remove: bool,
                set: FollowerSetArgs|
     -> CtlResult<Call> {
        let chain_patch = match (&set.chain_patch, set.no_chain_patch) {
            (Some(p), _) => Some(chain_patch_arg(p)?),
            (None, true) => Some(serde_json::json!({})),
            (None, false) => None,
        };
        Ok(Call::SetFollower {
            device,
            if_output_id,
            remove,
            enabled: set.enabled.map(|e| e == OnOff::On),
            trim_ms: set.trim_ms,
            volume_db: set.volume_db,
            output_channels: set.output_channels,
            follow_volume: set.follow_volume.map(|e| e == OnOff::On),
            chain_patch,
            period_ms: set.period_ms,
        })
    };
    // Guard the gap between looking up a listed device and editing it.
    // Daemons predating output IDs only support the unguarded call.
    let mut current_id = |device: &str| -> CtlResult<Option<String>> {
        let cfg: EngineConfig = serde_json::from_value(client.call(Call::GetConfig)?)?;
        let Some(f) = cfg
            .outputs
            .followers
            .into_iter()
            .find(|f| f.device == device)
        else {
            bail!("{device} is not a follower (add it with `follower add {device}`)");
        };
        Ok((!f.output_id.is_empty()).then_some(f.output_id))
    };
    let call = match (args.command, args.device) {
        (Some(FollowerCommand::Limit { max_followers }), _) => {
            let reply = client.call(follower_limit_call(max_followers))?;
            if json {
                print_json(&reply)?;
            } else {
                let limit: FollowerLimit = serde_json::from_value(reply)?;
                println!("{}", format_follower_limit(&limit));
            }
            return Ok(0);
        }
        (Some(FollowerCommand::Eq { command }), _) => return follower_eq(client, command, json),
        (Some(FollowerCommand::Add { device, set }), _) => call(device, None, false, set)?,
        (Some(FollowerCommand::Remove { device }), _) => {
            let id = current_id(&device)?;
            call(device, id, true, FollowerSetArgs::default())?
        }
        (None, Some(device)) => {
            let id = current_id(&device)?;
            call(device, id, false, args.set)?
        }
        (None, None) => bail!("give a follower's DEVICE, or `add` / `remove` / `limit` / `eq`"),
    };
    let (device, removed) = match &call {
        Call::SetFollower { device, remove, .. } => (device.clone(), *remove),
        _ => (String::new(), true),
    };
    let outputs: OutputsStatus = serde_json::from_value(client.call(call)?)?;
    if json {
        print_json(&serde_json::to_value(&outputs)?)?;
    } else {
        print_outputs(&outputs);
        if !removed {
            // Its own chain's convolution warnings (clip risk,
            // subsonic energy), as `conv` prints chain A's.
            let st: Status = serde_json::from_value(client.call(Call::Status)?)?;
            for m in follower_warnings(&st.conv_warnings, &device) {
                println!("warning: {m}");
            }
        }
    }
    Ok(0)
}

#[derive(Subcommand, Debug)]
pub enum FollowerEqCommand {
    /// List IDs, devices, modes, effective EQs and the current revision.
    List,
    /// Inspect the effective EQ and mode of one follower.
    Show { output_id: String },
    /// Follow chain A's EQ again, removing any override.
    Inherit(EqTarget),
    /// Disable EQ on this follower even when chain A has EQ.
    Off(EqTarget),
    /// Make an independent copy of the effective EQ or supply a full profile.
    Own {
        #[command(flatten)]
        target: EqTarget,
        /// Inline EqProfile JSON or a JSON file. Required if there is no effective EQ.
        #[arg(long, value_name = "JSON|FILE")]
        profile: Option<String>,
    },
}

#[derive(Args, Debug)]
pub struct EqTarget {
    /// Daemon-issued follower ID from `eq list`.
    output_id: String,
    /// Revision printed by `eq list` or `eq show`. Inspect again after a conflict.
    #[arg(long)]
    revision: String,
}

fn read_eq_json(arg: &str) -> CtlResult<EqProfile> {
    let text = if arg.trim_start().starts_with('{') {
        arg.to_owned()
    } else {
        std::fs::read_to_string(arg).with_context(|| format!("reading EQ profile {arg}"))?
    };
    // EqProfile defaults every field. Reject state envelopes and unrelated JSON
    // that would otherwise silently become a flat profile.
    let value: Value = serde_json::from_str(&text).context("invalid EQ profile JSON")?;
    if ![
        "bands",
        "preamp_db",
        "left",
        "right",
        "tilt",
        "tilt_high",
        "tone",
        "linked_enabled",
    ]
    .iter()
    .any(|key| value.get(*key).is_some())
    {
        bail!("expected an EqProfile object, e.g. {{\"version\":2,\"bands\":[]}}");
    }
    Ok(serde_json::from_value(value).context("invalid EQ profile")?)
}

fn follower_eq(client: &mut Client, command: FollowerEqCommand, json: bool) -> CtlResult<i32> {
    let selected = matches!(command, FollowerEqCommand::Show { .. });
    let state = run_follower_eq(command, |call| client.call(call))?;
    if json {
        print_json(&serde_json::to_value(state)?)?;
    } else {
        println!("revision: {}", state.revision);
        for entry in state.followers {
            let mode = wire_name(serde_json::to_value(entry.mode));
            println!("{}  {}  {mode}", entry.output_id, entry.device);
            if selected {
                print_eq(entry.profile.as_ref());
            } else {
                println!("  {}", summarize_eq(entry.profile.as_ref()));
            }
        }
    }
    Ok(0)
}

pub(super) fn run_follower_eq(
    command: FollowerEqCommand,
    mut call: impl FnMut(Call) -> CtlResult<Value>,
) -> CtlResult<OutputEqState> {
    use FollowerEqCommand::*;
    let mut inspect = |id: &str| -> CtlResult<OutputEqState> {
        let mut state: OutputEqState = serde_json::from_value(call(Call::GetOutputEq)?)?;
        state.followers.retain(|entry| entry.output_id == id);
        if state.followers.is_empty() {
            bail!("unknown follower output ID {id}");
        }
        Ok(state)
    };
    let (target, mode, profile) = match command {
        List => return Ok(serde_json::from_value(call(Call::GetOutputEq)?)?),
        Show { output_id } => return inspect(&output_id),
        Inherit(target) => (target, OutputEqMode::Inherit, None),
        Off(target) => (target, OutputEqMode::Off, None),
        Own { target, profile } => {
            let profile = match profile {
                Some(arg) => read_eq_json(&arg)?,
                None => inspect(&target.output_id)?
                    .followers
                    .into_iter()
                    .next()
                    .and_then(|entry| entry.profile)
                    .context("no effective EQ to copy; supply --profile")?,
            };
            (target, OutputEqMode::Own, Some(profile))
        }
    };
    // Always pass the revision the user inspected, even after reading the
    // effective profile. The daemon checks it under its mutation lock.
    let updated = call(Call::SetOutputEq {
        output_id: target.output_id,
        revision: target.revision,
        mode,
        profile,
    })?;
    Ok(serde_json::from_value(updated)?)
}
