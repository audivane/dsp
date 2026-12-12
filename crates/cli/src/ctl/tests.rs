//! ctl argument and rendering tests.

use super::*;

#[derive(clap::Parser, Debug)]
struct TestCli {
    #[command(subcommand)]
    command: CtlCommand,
}

#[test]
fn flux_link_parses_and_describes_the_fields_it_runs_with() {
    assert_eq!(
        parse_flux_link("se").unwrap().0,
        Some(audivane_protocol::FLUX_SINGLE_ENDED_POWER_RATIO)
    );
    assert_eq!(parse_flux_link("PP").unwrap().0, Some(6.0));
    assert_eq!(parse_flux_link("3.5").unwrap().0, Some(3.5));
    assert_eq!(parse_flux_link("off").unwrap().0, None);
    assert!(parse_flux_link("0.5").is_err());
    assert!(parse_flux_link("big").is_err());
    let cli =
        <TestCli as clap::Parser>::try_parse_from(["avdsp", "harmonics", "flux-link", "2", "pp"])
            .unwrap();
    assert!(matches!(
        cli.command,
        CtlCommand::Harmonics {
            command: HarmonicsCommand::FluxLink { index: 2, ratio: FluxLinkArg(Some(r)) }
        } if r == 6.0
    ));
    let l = HarmonicsLayer::Flux(FluxLayer {
        calibration_thd: false,
        calibration_level_db: 0.0,
        transformer: None,
        enabled: true,
        preset: None,
        corner_hz: 100.0,
        max_boost_db: 20.0,
        target_h3_db: -50.0,
        calibration_hz: 40.0,
        follow_output: Some(FluxOutputLink {
            enabled: true,
            power_ratio: 2.5,
            headroom_db: 0.0,
        }),
    });
    let stage = OutputStage {
        low_hz: Some(16.0),
        ..default_custom_output_stage()
    };
    let d = describe_layer(&l, Some(&stage));
    assert!(
        d.contains("corner 160 Hz")
            && d.contains("H3 -40.0 dBc at 40 Hz")
            && d.contains("core size 2.5"),
        "{d}"
    );
    let d = describe_layer(&l, None);
    assert!(
        d.contains("corner 100 Hz") && d.contains("no transformer"),
        "{d}"
    );
    // A transformer core turns at the stage's corner, on THD at full power.
    let HarmonicsLayer::Flux(mut f) = l else {
        unreachable!()
    };
    f.transformer = Some(audivane_protocol::TransformerCore::default());
    let d = describe_layer(&HarmonicsLayer::Flux(f), Some(&stage));
    assert!(
        d.contains("transformer core (grain_oriented_steel")
            && d.contains("corner 16 Hz")
            && d.contains("THD -40.0 dBc at 40 Hz"),
        "{d}"
    );
}

#[test]
fn describe_drive_follow_reads_an_analysis_readout() {
    let d = audivane_protocol::ipc::HarmonicsDriveReadout {
        volume_db: -21.0,
        offset_db: 9.0,
        applied_db: 6.0,
        at_limit: false,
        layers: vec![audivane_protocol::ipc::HarmonicsDriveLayer {
            layer: 0,
            offset_db: 6.0,
            drive_db: Some(0.0),
            held: true,
        }],
    };
    assert_eq!(
        describe_drive_follow(&d),
        "drive follows volume: at -21.0 dB the layers run 6.0 dB harder (layer 1 held at drive 0.0 dB)"
    );
}

#[test]
fn harmonics_output_cli_parses() {
    use clap::Parser;
    let parse = |args: &[&str]| TestCli::try_parse_from(args).unwrap().command;

    assert!(matches!(
        parse(&["ctl", "harmonics", "outputs"]),
        CtlCommand::Harmonics {
            command: HarmonicsCommand::Outputs
        }
    ));
    assert!(matches!(
        parse(&["ctl", "harmonics", "loads"]),
        CtlCommand::Harmonics {
            command: HarmonicsCommand::Loads
        }
    ));
    assert!(matches!(
        parse(&["ctl", "harmonics", "output", "show"]),
        CtlCommand::Harmonics {
            command: HarmonicsCommand::Output {
                command: HarmonicsOutputCommand::Show
            }
        }
    ));
    assert!(matches!(
        parse(&["ctl", "harmonics", "output", "off"]),
        CtlCommand::Harmonics {
            command: HarmonicsCommand::Output {
                command: HarmonicsOutputCommand::Off
            }
        }
    ));
    assert!(matches!(
        parse(&["ctl", "harmonics", "output", "on"]),
        CtlCommand::Harmonics {
            command: HarmonicsCommand::Output {
                command: HarmonicsOutputCommand::On
            }
        }
    ));
    assert!(matches!(
        parse(&["ctl", "harmonics", "output", "preset", "set_triode"]),
        CtlCommand::Harmonics {
            command: HarmonicsCommand::Output {
                command: HarmonicsOutputCommand::Preset { id }
            }
        } if id == "set_triode"
    ));
    assert!(matches!(
        parse(&["ctl", "harmonics", "output", "source", "3.5"]),
        CtlCommand::Harmonics {
            command: HarmonicsCommand::Output {
                command: HarmonicsOutputCommand::Source { ohm }
            }
        } if (ohm - 3.5).abs() < 1e-12
    ));
    assert!(matches!(
        parse(&["ctl", "harmonics", "output", "nominal", "8"]),
        CtlCommand::Harmonics {
            command: HarmonicsCommand::Output {
                command: HarmonicsOutputCommand::Nominal { ohm }
            }
        } if (ohm - 8.0).abs() < 1e-12
    ));
    assert!(matches!(
        parse(&["ctl", "harmonics", "output", "low", "15"]),
        CtlCommand::Harmonics {
            command: HarmonicsCommand::Output {
                command: HarmonicsOutputCommand::Low { hz: OptHz(Some(f)) }
            }
        } if (f - 15.0).abs() < 1e-12
    ));
    assert!(matches!(
        parse(&["ctl", "harmonics", "output", "low", "none"]),
        CtlCommand::Harmonics {
            command: HarmonicsCommand::Output {
                command: HarmonicsOutputCommand::Low { hz: OptHz(None) }
            }
        }
    ));
    assert!(matches!(
        parse(&["ctl", "harmonics", "output", "high", "40000", "0.7"]),
        CtlCommand::Harmonics {
            command: HarmonicsCommand::Output {
                command: HarmonicsOutputCommand::High {
                    hz: OptHz(Some(f)),
                    q: Some(q),
                }
            }
        } if (f - 40_000.0).abs() < 1e-12 && (q - 0.7).abs() < 1e-12
    ));
    assert!(matches!(
        parse(&["ctl", "harmonics", "output", "high", "none"]),
        CtlCommand::Harmonics {
            command: HarmonicsCommand::Output {
                command: HarmonicsOutputCommand::High {
                    hz: OptHz(None),
                    q: None,
                }
            }
        }
    ));
    assert!(matches!(
        parse(&["ctl", "harmonics", "output", "load", "ported_2way_8"]),
        CtlCommand::Harmonics {
            command: HarmonicsCommand::Output {
                command: HarmonicsOutputCommand::Load { target, file: None, name: None }
            }
        } if target == "ported_2way_8"
    ));
    assert!(matches!(
        parse(&[
            "ctl",
            "harmonics",
            "output",
            "load",
            "import",
            "speaker.zma",
            "--name",
            "My speakers",
        ]),
        CtlCommand::Harmonics {
            command: HarmonicsCommand::Output {
                command: HarmonicsOutputCommand::Load {
                    target,
                    file: Some(path),
                    name: Some(name),
                }
            }
        } if target == "import" && path == Path::new("speaker.zma") && name == "My speakers"
    ));
}

#[test]
fn harmonics_output_dispatch_keeps_load_and_imports_file() {
    use clap::Parser;
    use std::sync::{Arc, Mutex};

    let state = Arc::new(Mutex::new(EngineConfig::default()));
    let (client_sock, server_sock) = UnixStream::pair().unwrap();
    let server_state = Arc::clone(&state);
    let server = std::thread::spawn(move || {
        let mut reader = BufReader::new(server_sock.try_clone().unwrap());
        let mut writer = server_sock;
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap_or(0) > 0 {
            let req: audivane_protocol::ipc::Request = serde_json::from_str(line.trim()).unwrap();
            let ok = {
                let mut cfg = server_state.lock().unwrap();
                match req.call {
                    Call::GetConfig => serde_json::to_value(&*cfg).unwrap(),
                    Call::SetHarmonics(h) => {
                        cfg.chain.harmonics = h;
                        Value::Null
                    }
                    other => panic!("unexpected call {other:?}"),
                }
            };
            let resp = serde_json::json!({ "id": req.id, "ok": ok });
            writeln!(writer, "{resp}").unwrap();
            writer.flush().unwrap();
            line.clear();
        }
    });

    let mut client = Client {
        reader: BufReader::new(client_sock.try_clone().unwrap()),
        stream: client_sock,
        next_id: 1,
    };
    let mut run = |args: &[&str]| {
        let cmd = TestCli::try_parse_from(args).unwrap().command;
        match dispatch(&mut client, cmd, false) {
            Ok(_) => {}
            Err(CtlError::Rpc(r)) => panic!("rpc error: {} ({})", r.message, r.code),
            Err(CtlError::Other(e)) => panic!("ctl error: {e:#}"),
        }
    };

    // Select a non-default load, then apply an output preset: load stays.
    run(&["ctl", "harmonics", "output", "load", "electrostatic"]);
    run(&["ctl", "harmonics", "output", "preset", "set_triode"]);
    {
        let cfg = state.lock().unwrap();
        let os =
            super::harmonics::fitted_output_stage(cfg.chain.harmonics.as_ref().unwrap()).unwrap();
        assert_eq!(os.preset.as_deref(), Some("set_triode"));
        assert_eq!(
            os.load,
            Some(LoadRef::Archetype {
                id: "electrostatic".into()
            })
        );
    }

    run(&["ctl", "harmonics", "system", "pp_triode_amp"]);
    {
        let cfg = state.lock().unwrap();
        let stored = &audivane_protocol::harmonics_system("pp_triode_amp")
            .unwrap()
            .config;
        assert_eq!(cfg.chain.harmonics.as_ref(), Some(stored));
    }
    run(&["ctl", "harmonics", "off"]);
    run(&["ctl", "harmonics", "output", "preset", "set_triode"]);

    // Edit parameters, toggle off/on, and clear low/high.
    run(&["ctl", "harmonics", "output", "source", "2.5"]);
    run(&["ctl", "harmonics", "output", "nominal", "6"]);
    run(&["ctl", "harmonics", "output", "low", "none"]);
    run(&["ctl", "harmonics", "output", "high", "none"]);
    run(&["ctl", "harmonics", "output", "off"]);
    {
        let cfg = state.lock().unwrap();
        assert!(
            super::harmonics::fitted_output_stage(cfg.chain.harmonics.as_ref().unwrap()).is_none()
        );
    }
    run(&["ctl", "harmonics", "output", "on"]);
    {
        let cfg = state.lock().unwrap();
        let os =
            super::harmonics::fitted_output_stage(cfg.chain.harmonics.as_ref().unwrap()).unwrap();
        assert!(os.enabled);
        assert_eq!(os.preset.as_deref(), Some("set_triode"));
    }

    // Import an impedance file from the worktree's target directory.
    let zma_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/cli-test");
    std::fs::create_dir_all(&zma_dir).unwrap();
    let zma_path = zma_dir.join("sample.zma");
    std::fs::write(
        &zma_path,
        "* REW sample\n20 12.0 15.0\n1000 8.0 0.0\n20000 18.0 30.0\n",
    )
    .unwrap();
    let zma_str = zma_path.to_str().unwrap().to_string();
    run(&[
        "ctl",
        "harmonics",
        "output",
        "load",
        "import",
        &zma_str,
        "--name",
        "Sample Box",
    ]);
    let _ = std::fs::remove_file(&zma_path);
    {
        let cfg = state.lock().unwrap();
        let os =
            super::harmonics::fitted_output_stage(cfg.chain.harmonics.as_ref().unwrap()).unwrap();
        match os.load.as_ref() {
            Some(LoadRef::Curve(c)) => {
                assert_eq!(c.name, "Sample Box");
                assert_eq!(c.points.len(), 3);
            }
            other => panic!("expected imported curve, got {other:?}"),
        }
    }

    // A headphone stage keeps an imported curve, drops a speaker load
    // (it then drives its own headphone default) and keeps a headphone.
    let load_now = |state: &Mutex<EngineConfig>| -> Option<LoadRef> {
        let cfg = state.lock().unwrap();
        let h = cfg.chain.harmonics.as_ref().unwrap();
        super::harmonics::fitted_output_stage(h).unwrap().load
    };
    run(&["ctl", "harmonics", "output", "preset", "otl_headphone"]);
    assert!(matches!(load_now(&state), Some(LoadRef::Curve(_))));
    run(&["ctl", "harmonics", "output", "load", "fullrange_8"]);
    run(&["ctl", "harmonics", "output", "preset", "otl_headphone"]);
    assert_eq!(
        load_now(&state),
        Some(LoadRef::Archetype {
            id: "headphone_dynamic_300".into()
        })
    );
    run(&["ctl", "harmonics", "output", "load", "headphone_planar"]);
    run(&["ctl", "harmonics", "output", "preset", "headphone_jack"]);
    assert_eq!(
        load_now(&state),
        Some(LoadRef::Archetype {
            id: "headphone_planar".into()
        })
    );

    drop(client);
    server.join().unwrap();
}

#[test]
fn a_binaural_files_path_is_stored_absolute() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../brir/tests/fixtures/simple_free_field_hrir.sofa"
    );
    let stored = stored_path(PathBuf::from(path));
    assert!(stored.is_absolute(), "{}", stored.display());
    assert!(stored.is_file(), "{}", stored.display());
    // A path that does not resolve is kept as given.
    let missing = PathBuf::from("/nonexistent/audivane-test.sofa");
    assert_eq!(stored_path(missing.clone()), missing);
}

#[test]
fn follower_limit_distinguishes_get_from_zero_and_accepts_the_wire_range() {
    use clap::Parser;
    let parse = |args: &[&str]| -> Result<Call, clap::Error> {
        let cli = TestCli::try_parse_from(
            ["avdsp", "follower", "limit"]
                .into_iter()
                .chain(args.iter().copied()),
        )?;
        let CtlCommand::Follower(FollowerArgs {
            command: Some(FollowerCommand::Limit { max_followers }),
            ..
        }) = cli.command
        else {
            panic!("expected a follower limit command")
        };
        Ok(follower::follower_limit_call(max_followers))
    };
    assert!(matches!(parse(&[]), Ok(Call::GetFollowerLimit)));
    assert!(matches!(
        parse(&["0"]),
        Ok(Call::SetMaxFollowers { max_followers: 0 })
    ));
    assert!(matches!(
        parse(&["4294967295"]),
        Ok(Call::SetMaxFollowers {
            max_followers: u32::MAX
        })
    ));
    assert!(parse(&["4294967296"]).is_err());
    assert!(parse(&["-1"]).is_err());
}

#[test]
fn follower_limit_shows_zero_advice_and_parked_devices() {
    use audivane_protocol::ipc::{FollowerConfig, FollowerLimit, OutputsConfig};
    let mut limit = FollowerLimit {
        max_followers: 4,
        suggested_max_followers: None,
    };
    assert_eq!(
        follower::format_follower_limit(&limit),
        "Maximum extra outputs: 4"
    );
    limit.suggested_max_followers = Some(0);
    assert!(follower::format_follower_limit(&limit).contains("limit of 0"));

    let mut cfg = OutputsConfig {
        max_followers: 0,
        followers: vec![FollowerConfig::new("hw:CARD=USB,DEV=0")],
        ..Default::default()
    };
    cfg.park_excess();
    let status = OutputsStatus::from_config(&cfg);
    assert!(format_follower(&status.followers[0]).contains("parked, disabled"));
}

fn parse_follower_eq(args: &[&str]) -> Result<FollowerEqCommand, clap::Error> {
    use clap::Parser;
    let cli = TestCli::try_parse_from(
        ["avdsp", "follower", "eq"]
            .into_iter()
            .chain(args.iter().copied()),
    )?;
    let CtlCommand::Follower(FollowerArgs {
        command: Some(FollowerCommand::Eq { command }),
        ..
    }) = cli.command
    else {
        panic!("expected a follower EQ command")
    };
    Ok(command)
}

#[test]
fn follower_eq_copies_only_the_selected_profile_and_never_retries_a_conflict() {
    use audivane_protocol::ipc::{OutputEqMode, RpcError};
    let state = serde_json::json!({"revision":"new", "followers":[
        {"output_id":"one","device":"a","mode":"off","profile":null},
        {"output_id":"two","device":"b","mode":"custom","profile":{"version":2,"preamp_db":-4.0}}
    ]});
    for (args, count) in [(&["list"][..], 2), (&["show", "two"][..], 1)] {
        let Ok(result) = follower::run_follower_eq(parse_follower_eq(args).unwrap(), |call| {
            assert!(matches!(call, Call::GetOutputEq));
            Ok(state.clone())
        }) else {
            panic!("expected follower EQ state")
        };
        assert_eq!(result.followers.len(), count);
        assert_eq!(result.revision, "new");
    }
    for id in ["one", "missing"] {
        let command = parse_follower_eq(&["own", id, "--revision", "new"]).unwrap();
        assert!(
            follower::run_follower_eq(command, |call| {
                assert!(matches!(call, Call::GetOutputEq));
                Ok(state.clone())
            })
            .is_err()
        );
    }
    let mut calls = 0;
    let command = parse_follower_eq(&["own", "two", "--revision", "old"]).unwrap();
    let result = follower::run_follower_eq(command, |call| {
        calls += 1;
        match (calls, call) {
            (1, Call::GetOutputEq) => Ok(state.clone()),
            (
                2,
                Call::SetOutputEq {
                    output_id,
                    revision,
                    mode: OutputEqMode::Own,
                    profile: Some(eq),
                },
            ) => {
                assert_eq!(output_id, "two");
                assert_eq!(revision, "old");
                assert_eq!(eq.preamp_db, -4.0);
                Err(CtlError::Rpc(RpcError {
                    code: RpcError::STALE_REVISION,
                    message: "stale".into(),
                }))
            }
            _ => panic!("unexpected call"),
        }
    });
    assert!(matches!(result, Err(CtlError::Rpc(_))));
    assert_eq!(calls, 2);
}

#[test]
fn follower_eq_explicit_edits_require_revision_and_only_own_takes_a_profile() {
    assert!(parse_follower_eq(&["off", "one"]).is_err());
    assert!(parse_follower_eq(&["custom", "one", "--revision", "rev"]).is_err());
    assert!(
        parse_follower_eq(&["inherit", "one", "--revision", "rev", "--profile", "{}"]).is_err()
    );
    for action in ["off", "inherit", "own"] {
        let mut args = vec![action, "one", "--revision", "rev"];
        if action == "own" {
            args.extend(["--profile", r#"{"version":2,"preamp_db":-3}"#]);
        }
        let result = follower::run_follower_eq(parse_follower_eq(&args).unwrap(), |call| {
            let Call::SetOutputEq {
                output_id,
                revision,
                mode,
                profile,
            } = call
            else {
                panic!("expected a direct guarded edit")
            };
            assert_eq!(output_id, "one");
            assert_eq!(revision, "rev");
            assert_eq!(serde_json::to_value(mode).unwrap(), action);
            assert_eq!(
                profile.map(|eq| eq.preamp_db),
                (action == "own").then_some(-3.0)
            );
            Ok(serde_json::json!({"revision":"next","followers":[]}))
        });
        assert!(matches!(result, Ok(state) if state.revision == "next"));
    }
}
