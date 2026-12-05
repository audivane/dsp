//! Follower devices.

use super::*;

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
    /// Add a follower on DEVICE (e.g. hw:CARD=USB,DEV=0).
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
    /// device too, keeping its level to the main one; off (the default for
    /// a device added by hand), its volume is its own.
    #[arg(long, value_enum)]
    pub follow_volume: Option<OnOff>,
    /// Heard (on) or muted in sync (off).
    #[arg(long, value_enum)]
    pub enabled: Option<OnOff>,
    /// The device channels (from 0) its left and right play on, e.g. `2,3`
    /// (`0,1`: the first two).
    #[arg(long, value_name = "L,R", value_parser = parse_output_channels)]
    pub output_channels: Option<OutputChannels>,
    /// Its own chain: a JSON merge patch over chain A (inline JSON, or a
    /// file holding it), e.g. '{"convolution":[{"ir_path":"/abs/sub.wav"}]}'.
    /// It follows chain A outside what it names; `{}` clears it.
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

pub(crate) fn follower_dispatch(
    client: &mut Client,
    args: FollowerArgs,
    json: bool,
) -> CtlResult<i32> {
    let call = |device: String, remove: bool, set: FollowerSetArgs| -> CtlResult<Call> {
        let chain_patch = match (&set.chain_patch, set.no_chain_patch) {
            (Some(p), _) => Some(chain_patch_arg(p)?),
            (None, true) => Some(serde_json::json!({})),
            (None, false) => None,
        };
        Ok(Call::SetFollower {
            device,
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
    let call = match (args.command, args.device) {
        (Some(FollowerCommand::Add { device, set }), _) => call(device, false, set)?,
        (Some(FollowerCommand::Remove { device }), _) => {
            call(device, true, FollowerSetArgs::default())?
        }
        (None, Some(device)) => {
            // Editing never adds: a typo must not open another DAC.
            let st: Status = serde_json::from_value(client.call(Call::Status)?)?;
            if !st.outputs.followers.iter().any(|f| f.device == device) {
                bail!("{device} is not a follower (add it with `follower add {device}`)");
            }
            call(device, false, args.set)?
        }
        (None, None) => bail!("give a follower's DEVICE, or `add` / `remove`"),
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
