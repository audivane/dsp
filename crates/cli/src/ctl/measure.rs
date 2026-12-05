//! Measurement playback.

use super::*;

#[derive(Subcommand, Debug)]
pub enum MeasureCommand {
    /// Play FILE and wait until it has left the DACs; prints where and when
    /// it played (`--json`: the final `measure_status`). Exit code 1 when it
    /// ended early.
    Play(MeasurePlayArgs),
    /// Stop the running measurement (the file fades out, the mute lifts).
    Stop,
    /// The running (or last) measurement.
    Status,
}

#[derive(Args, Debug)]
pub struct MeasurePlayArgs {
    /// A WAV file on the daemon's machine: mono (played on every route) or
    /// one channel per route, in order.
    pub file: String,
    /// `DEVICE:CHANNEL` (repeatable): `master` or the main device's name,
    /// or a follower's device; channels from 0.
    #[arg(long = "route", value_name = "DEV:CH", required = true)]
    pub routes: Vec<String>,
    /// Play at the chain's input, through every stage (default: after the
    /// chain, its stages skipped).
    #[arg(long)]
    pub active: bool,
    /// Keepalive noise under the file, dBFS RMS (default -100).
    #[arg(
        long,
        value_name = "DB",
        allow_negative_numbers = true,
        conflicts_with = "no_keepalive"
    )]
    pub keepalive_db: Option<f64>,
    /// No keepalive noise.
    #[arg(long)]
    pub no_keepalive: bool,
    /// The keepalive alone before the file, ms (default 2000).
    #[arg(long, value_name = "MS")]
    pub lead_in_ms: Option<f64>,
    /// Let other streams play (on the channels the file does not use).
    #[arg(long)]
    pub no_mute: bool,
}

/// `DEV:CH`: the channel after the last colon (device names hold colons).
pub(crate) fn parse_measure_route(s: &str) -> Result<audivane_protocol::ipc::MeasureRoute, String> {
    let (dev, ch) = s
        .rsplit_once(':')
        .ok_or_else(|| format!("--route {s}: expected DEVICE:CHANNEL"))?;
    let channel = ch
        .trim()
        .parse::<u32>()
        .map_err(|_| format!("--route {s}: {ch:?} is not a channel number"))?;
    if dev.trim().is_empty() {
        return Err(format!("--route {s}: no device"));
    }
    Ok(audivane_protocol::ipc::MeasureRoute {
        device: dev.trim().to_string(),
        channel,
    })
}

pub(crate) fn print_measure_status(s: &audivane_protocol::ipc::MeasureStatus) {
    use audivane_protocol::ipc::MeasureChain;
    let chain = match s.chain {
        Some(MeasureChain::Active) => "active",
        Some(MeasureChain::Bypass) => "bypass",
        None => "-",
    };
    println!(
        "measure #{}: {:?}{}",
        s.run,
        s.state,
        s.error
            .as_ref()
            .map(|e| format!(": {e}"))
            .unwrap_or_default()
    );
    if s.run == 0 {
        return;
    }
    println!(
        "  file {} ({} frames, {:.2} s at {} Hz), {chain}, graph {} Hz, played {:.2} s",
        s.file.as_deref().unwrap_or("-"),
        s.file_frames,
        s.duration_s,
        s.file_rate_hz,
        s.graph_rate_hz,
        s.progress_s
    );
    if let Some(f) = s.source_frame {
        println!(
            "  starts at source frame {f}, after a {:.0} ms lead-in",
            s.lead_in_ms
        );
    }
    for d in &s.devices {
        let chans: Vec<String> = d.channels.iter().map(u32::to_string).collect();
        println!(
            "  {} ({}) ch {}: {} Hz (injected at {} Hz{}), latency {:.1} frames = {:.1} us (chain {:.1} + queue {:.1}), start frame {}, start time {}",
            d.device,
            d.role,
            chans.join(","),
            d.rate_hz,
            d.injection_rate_hz,
            if d.resampled { ", resampled" } else { "" },
            d.latency_frames,
            d.latency_us,
            d.chain_latency_frames,
            d.queue_frames,
            d.start_frame.map_or("-".into(), |v| v.to_string()),
            d.start_time_ns.map_or("-".into(), |v| format!("{v} ns")),
        );
        if d.clamped_samples > 0 || d.drained {
            println!(
                "    {}{}",
                if d.drained { "drained" } else { "not drained" },
                if d.clamped_samples > 0 {
                    format!(", {} samples clamped at -1 dBFS", d.clamped_samples)
                } else {
                    String::new()
                }
            );
        }
        if let Some(c) = &d.continuity {
            println!(
                "    continuity: {} readings, largest residual {:.1} frames = {:.0} us, largest step {:.1} frames = {:.0} us at {:.3} s",
                c.readings,
                c.max_residual_frames,
                c.max_residual_us,
                c.jump_frames,
                c.jump_us,
                c.jump_at_s
            );
        }
    }
    for n in &s.notes {
        println!("  note: {n}");
    }
}

pub(crate) fn measure_dispatch(
    client: &mut Client,
    command: MeasureCommand,
    json: bool,
) -> CtlResult<i32> {
    use audivane_protocol::ipc::{MeasureChain, MeasurePlayRequest, MeasureState, MeasureStatus};
    let status = match command {
        MeasureCommand::Stop => {
            serde_json::from_value::<MeasureStatus>(client.call(Call::MeasureStop)?)?
        }
        MeasureCommand::Status => {
            serde_json::from_value::<MeasureStatus>(client.call(Call::MeasureStatus)?)?
        }
        MeasureCommand::Play(a) => {
            let routes = a
                .routes
                .iter()
                .map(|r| parse_measure_route(r))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| CtlError::Other(anyhow::anyhow!(e)))?;
            let file = std::fs::canonicalize(&a.file)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or(a.file.clone());
            let req = MeasurePlayRequest {
                file,
                routes,
                chain: if a.active {
                    MeasureChain::Active
                } else {
                    MeasureChain::Bypass
                },
                mute_others: !a.no_mute,
                keepalive_db: if a.no_keepalive {
                    None
                } else {
                    Some(a.keepalive_db.unwrap_or(-100.0))
                },
                lead_in_ms: a.lead_in_ms.unwrap_or(2000.0),
            };
            let started: MeasureStatus =
                serde_json::from_value(client.call(Call::MeasurePlay(req))?)?;
            let mut last = started.state;
            if !json {
                eprintln!("measure #{}: {:?}", started.run, last);
            }
            loop {
                std::thread::sleep(std::time::Duration::from_millis(100));
                let s: MeasureStatus = serde_json::from_value(client.call(Call::MeasureStatus)?)?;
                if s.run != started.run {
                    break s;
                }
                if s.state != last && !json {
                    eprintln!("measure #{}: {:?}", s.run, s.state);
                }
                last = s.state;
                if !matches!(
                    s.state,
                    MeasureState::Preparing
                        | MeasureState::LeadIn
                        | MeasureState::Playing
                        | MeasureState::Tail
                ) {
                    break s;
                }
            }
        }
    };
    if json {
        println!("{}", serde_json::to_string(&status)?);
    } else {
        print_measure_status(&status);
    }
    if matches!(status.state, MeasureState::Error | MeasureState::Stopped) {
        return Ok(1);
    }
    Ok(0)
}
