//! Measurement playback.

use super::*;
use audivane_protocol::ipc::{
    MeasureChain, MeasureExpect, MeasurePlayRequest, MeasureResult, MeasureRunOutcome,
    MeasureRunReply, MeasureRunRequest, MeasureState, MeasureStatus, MeasureStopTarget, RpcError,
};
use std::collections::BTreeMap;

#[derive(Subcommand, Debug)]
pub enum MeasureCommand {
    /// Play FILE and wait until it has left the DACs; prints where and when
    /// it played (`--json`: the final `measure_status`). Exit code 1 when it
    /// ended early.
    Play(MeasurePlayArgs),
    /// Reserve the playback slot and print its ID. The reservation expires.
    Reserve {
        #[arg(long)]
        client: Option<String>,
        /// Replay key for this reservation. Use the same value when retrying.
        #[arg(long)]
        nonce: Option<String>,
    },
    /// Stop by ID, revoke by nonce and client, or stop the current run with no selector.
    Stop {
        #[arg(long)]
        id: Option<String>,
        /// Revoke the live reservation with this key.
        #[arg(long, requires = "client", conflicts_with = "id")]
        nonce: Option<String>,
        /// The client label supplied when reserving the nonce.
        #[arg(long, requires = "nonce")]
        client: Option<String>,
    },
    /// Inspect a measurement (omit --id for the running or last one).
    Status {
        #[arg(long)]
        id: Option<String>,
    },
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
    /// The ID from `measure reserve`.
    #[arg(long)]
    pub id: Option<String>,
    /// Maximum PCM output peak in dBFS, including the keepalive.
    #[arg(long, requires = "id", allow_hyphen_values = true, value_name = "DBFS")]
    pub ceiling_dbfs: Option<String>,
    /// The device that must still be the main output when the job arms.
    #[arg(long, requires = "id")]
    pub expect_main_device: Option<String>,
    /// The calibration revision that must be playing when the job arms.
    #[arg(long, requires_all = ["id", "active"])]
    pub expect_calibration_revision: Option<String>,
    /// Confirmed zero-based physical left and right channels for each routed device.
    #[arg(
        long = "expect-output-pair",
        requires = "id",
        value_name = "DEVICE:LEFT:RIGHT"
    )]
    pub expect_output_pairs: Vec<String>,
}

fn parse_output_pairs(entries: &[String]) -> Result<BTreeMap<String, OutputChannels>, String> {
    let mut pairs = BTreeMap::new();
    for entry in entries {
        let parse = || {
            let (device_and_left, right) = entry.rsplit_once(':')?;
            let (device, left) = device_and_left.rsplit_once(':')?;
            let device = device.trim();
            if device.is_empty() || device == "master" {
                return None;
            }
            Some((
                device,
                OutputChannels([left.parse().ok()?, right.parse().ok()?]),
            ))
        };
        let Some((device, pair)) = parse() else {
            return Err(format!(
                "--expect-output-pair {entry}: expected a resolved DEVICE:LEFT:RIGHT"
            ));
        };
        if let Some(error) = pair.error() {
            return Err(format!("--expect-output-pair {entry}: {error}"));
        }
        if pairs.insert(device.to_owned(), pair).is_some() {
            return Err(format!(
                "--expect-output-pair: device {device} is listed twice"
            ));
        }
    }
    Ok(pairs)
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
                    format!(
                        ", {} samples clamped at {} dBFS",
                        d.clamped_samples,
                        s.ceiling_dbfs.unwrap_or(-1.0)
                    )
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
    let scoped_play = matches!(&command, MeasureCommand::Play(a) if a.id.is_some());
    let status = match command {
        MeasureCommand::Reserve {
            client: label,
            nonce,
        } => {
            let reply = scoped(
                client,
                MeasureRunRequest::Reserve {
                    client: label,
                    nonce,
                },
            );
            return print_outcome(reply, json);
        }
        MeasureCommand::Stop {
            id,
            nonce,
            client: label,
        } => match (id, nonce, label) {
            (Some(run_id), None, None) => {
                let target = MeasureStopTarget::Run { run_id };
                return print_outcome(scoped(client, MeasureRunRequest::Stop(target)), json);
            }
            (None, Some(nonce), Some(client_label)) => {
                let target = MeasureStopTarget::Reservation {
                    nonce,
                    client: client_label,
                };
                return print_outcome(scoped(client, MeasureRunRequest::Stop(target)), json);
            }
            (None, None, None) => {
                serde_json::from_value::<MeasureStatus>(client.call(Call::MeasureStop)?)?
            }
            _ => {
                return wire_error(
                    json,
                    "invalid_params",
                    "choose --id or --nonce with --client",
                );
            }
        },
        MeasureCommand::Status { id: Some(run_id) } => {
            let reply = scoped(client, MeasureRunRequest::Status { run_id });
            return print_outcome(reply, json);
        }
        MeasureCommand::Status { id: None } => {
            serde_json::from_value::<MeasureStatus>(client.call(Call::MeasureStatus)?)?
        }
        MeasureCommand::Play(a) => {
            let ceiling_dbfs = match a.ceiling_dbfs.as_deref().map(str::parse::<f64>) {
                None => None,
                Some(Ok(db)) if db.is_finite() && db <= -1.0 => Some(db),
                _ => {
                    return wire_error(
                        json,
                        "invalid_params",
                        "ceiling_dbfs must be finite and at most -1 dBFS",
                    );
                }
            };
            let routes = match a
                .routes
                .iter()
                .map(|r| parse_measure_route(r))
                .collect::<Result<Vec<_>, _>>()
            {
                Ok(routes) => routes,
                Err(message) if scoped_play => return wire_error(json, "route_invalid", &message),
                Err(message) => return Err(CtlError::Other(anyhow::anyhow!(message))),
            };
            let output_pairs = match parse_output_pairs(&a.expect_output_pairs) {
                Ok(pairs) if pairs.is_empty() => None,
                Ok(pairs) => Some(pairs),
                Err(message) => return wire_error(json, "invalid_params", &message),
            };
            if output_pairs.is_some() {
                let status = match client.call(Call::Status) {
                    Ok(status) => status,
                    Err(error) => return print_outcome(Err(error), json),
                };
                if status["measure_output_pairs"].as_bool() != Some(true) {
                    return wire_error(
                        json,
                        "unsupported",
                        "update Audivane DSP to enforce confirmed measurement output pairs",
                    );
                }
            }
            let file = std::fs::canonicalize(&a.file)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or(a.file);
            let play = MeasurePlayRequest {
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
            let start = if let Some(run_id) = a.id {
                let expect = MeasureExpect {
                    main_device: a.expect_main_device,
                    calibration_revision: a.expect_calibration_revision,
                    output_pairs,
                };
                let reply = scoped(
                    client,
                    MeasureRunRequest::Play {
                        run_id,
                        play,
                        ceiling_dbfs,
                        expect: (expect != MeasureExpect::default()).then_some(expect),
                    },
                );
                match reply {
                    Ok(MeasureRunReply {
                        outcome: MeasureRunOutcome::Status { status },
                        ..
                    }) => status,
                    other => return print_outcome(other, json),
                }
            } else {
                serde_json::from_value(client.call(Call::MeasurePlay(play))?)?
            };
            let mut last = start.state;
            if !json {
                eprintln!("measure #{}: {:?}", start.run, last);
            }
            loop {
                std::thread::sleep(Duration::from_millis(100));
                let status: MeasureStatus = if let Some(run_id) = &start.run_id {
                    let reply = scoped(
                        client,
                        MeasureRunRequest::Status {
                            run_id: run_id.clone(),
                        },
                    );
                    match reply {
                        Ok(MeasureRunReply {
                            outcome: MeasureRunOutcome::Status { status },
                            ..
                        }) => status,
                        other => return print_outcome(other, json),
                    }
                } else {
                    serde_json::from_value(client.call(Call::MeasureStatus)?)?
                };
                if status.output_ended == Some(false) && status.result.is_none() {
                    return print_outcome(
                        Ok(MeasureRunReply {
                            instance: status.instance.clone().unwrap_or_default(),
                            outcome: MeasureRunOutcome::Error {
                                code: audivane_protocol::ipc::MeasureErrorCode::StopUnconfirmed,
                                message: "could not confirm that the measurement output stopped"
                                    .into(),
                                reason: None,
                                status: Some(status),
                            },
                        }),
                        json,
                    );
                }
                if status.run != start.run {
                    return wire_error(
                        json,
                        "unknown_id",
                        "another measurement replaced this run's status",
                    );
                }
                if status.state != last && !json {
                    eprintln!("measure #{}: {:?}", status.run, status.state);
                }
                last = status.state;
                if !matches!(
                    last,
                    MeasureState::Preparing
                        | MeasureState::LeadIn
                        | MeasureState::Playing
                        | MeasureState::Tail
                ) {
                    break status;
                }
            }
        }
    };
    let early = matches!(
        status.state,
        MeasureState::Error | MeasureState::Stopped | MeasureState::Cancelled
    );
    if scoped_play {
        print_outcome(
            Ok(MeasureRunReply {
                instance: status.instance.clone().unwrap_or_default(),
                outcome: MeasureRunOutcome::Status { status },
            }),
            json,
        )?;
    } else if json {
        println!("{}", serde_json::to_string(&status)?);
    } else {
        print_measure_status(&status);
    }
    Ok(i32::from(early))
}

fn scoped(client: &mut Client, request: MeasureRunRequest) -> CtlResult<MeasureRunReply> {
    Ok(serde_json::from_value(
        client.call(Call::MeasureRun(request))?,
    )?)
}

fn print_outcome(reply: CtlResult<MeasureRunReply>, json: bool) -> CtlResult<i32> {
    let reply = match reply {
        Ok(reply) => reply,
        Err(CtlError::Rpc(error)) if error.code == RpcError::INVALID_REQUEST => {
            return wire_error(
                json,
                "unsupported",
                "update Audivane DSP for reservation-based measurement",
            );
        }
        Err(CtlError::Rpc(error)) => return wire_error(json, "rpc_error", &error.message),
        Err(CtlError::Other(error)) => {
            return wire_error(json, "transport_error", &error.to_string());
        }
    };
    if json {
        println!("{}", serde_json::to_string(&reply)?);
    }
    let failed = match reply.outcome {
        MeasureRunOutcome::Reserved {
            run_id,
            expires_in_ms,
        } => {
            if !json {
                println!("{run_id} (expires in {expires_in_ms} ms)");
            }
            false
        }
        MeasureRunOutcome::Status { status } => {
            if !json {
                print_measure_status(&status);
            }
            status.result == Some(MeasureResult::Error)
        }
        MeasureRunOutcome::Stopped { status }
        | MeasureRunOutcome::AlreadyEnded { status }
        | MeasureRunOutcome::CancelledBeforeStart { status } => {
            if !json {
                print_measure_status(&status);
            }
            false
        }
        MeasureRunOutcome::Error { message, .. } => {
            if !json {
                eprintln!("{message}");
            }
            true
        }
    };
    Ok(i32::from(failed))
}

fn wire_error(json: bool, code: &str, message: &str) -> CtlResult<i32> {
    if json {
        println!(
            "{}",
            serde_json::json!({ "result": "error", "code": code, "message": message })
        );
    } else {
        eprintln!("{message}");
    }
    Ok(1)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use clap::Parser;
    use serde_json::json;

    #[derive(Parser)]
    struct Args {
        #[command(subcommand)]
        command: MeasureCommand,
    }

    #[test]
    fn output_pairs_require_daemon_support_before_play_is_sent() {
        for supported in [false, true] {
            let (socket, daemon) = UnixStream::pair().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut client = Client {
                reader: BufReader::new(socket.try_clone().unwrap()),
                stream: socket,
                next_id: 1,
            };
            let server = std::thread::spawn(move || {
                daemon
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut daemon = BufReader::new(daemon);
                let mut line = String::new();
                daemon.read_line(&mut line).unwrap();
                let request: Value = serde_json::from_str(&line).unwrap();
                assert_eq!(request["method"], "status");
                let mut status = json!({"measure_run": true});
                if supported {
                    status["measure_output_pairs"] = json!(true);
                }
                writeln!(
                    daemon.get_mut(),
                    "{}",
                    json!({"id": request["id"], "ok": status}),
                )
                .unwrap();
                line.clear();
                let n = daemon.read_line(&mut line).unwrap();
                if supported {
                    let request: Value = serde_json::from_str(&line).unwrap();
                    assert_eq!(request["method"], "measure_run");
                    assert_eq!(
                        request["params"]["expect"]["output_pairs"],
                        json!({"hw:CARD=USB,DEV=0": [2, 3], "hw:CARD=USB_1,DEV=0": [4, 5]})
                    );
                    writeln!(
                        daemon.get_mut(),
                        "{}",
                        json!({"id": request["id"], "ok": {
                            "instance": "test", "result": "error",
                            "code": "precondition_failed", "reason": "output_pair",
                            "message": "test refusal"
                        }}),
                    )
                    .unwrap();
                } else {
                    assert_eq!(n, 0, "play was sent to an older daemon");
                }
            });
            let args = Args::parse_from([
                "measure",
                "play",
                "stim.wav",
                "--id",
                "opaque",
                "--route",
                "master:0",
                "--route",
                "hw:CARD=USB_1,DEV=0:0",
                "--expect-output-pair",
                "hw:CARD=USB,DEV=0:2:3",
                "--expect-output-pair",
                "hw:CARD=USB_1,DEV=0:4:5",
            ]);
            assert_eq!(
                measure_dispatch(&mut client, args.command, true).ok(),
                Some(1)
            );
            drop(client);
            server.join().unwrap();
        }
    }
}
