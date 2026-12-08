//! `avdsp ctl` end-to-end tests: the real CLI binary against the real IPC
//! server and a mock engine.

mod common;

use audivane_protocol::ipc::EngineConfig;
use common::{Harness, ctl, ctl_json, ctl_ok};

fn get_config(socket: &std::path::Path) -> EngineConfig {
    serde_json::from_value(ctl_json(socket, &["config", "get"])).expect("config JSON")
}

#[test]
fn volume_commands_and_status() {
    use audivane_protocol::ipc::VolumeStatus;

    let harness = Harness::start("cli-volume");

    // Query default volume (both human and JSON).
    let stdout = ctl_ok(&harness.socket, &["volume"]);
    assert!(stdout.contains("0.0 dB"), "{stdout}");
    assert!(stdout.contains("center"), "{stdout}");
    assert!(stdout.contains("[software]"), "{stdout}");

    let v: VolumeStatus = serde_json::from_value(ctl_json(&harness.socket, &["volume"])).unwrap();
    assert_eq!(v.volume_db, 0.0);
    assert_eq!(v.balance_db, 0.0);
    assert!(!v.muted);
    assert!(!v.hardware_muted);

    // Partial updates with negative values and flags merge cleanly with stored config.
    let stdout = ctl_ok(
        &harness.socket,
        &["volume", "-12.5", "--balance", "-3.5", "--mute"],
    );
    assert!(stdout.contains("-12.5 dB"), "{stdout}");
    assert!(stdout.contains("-3.5 dB"), "{stdout}");
    assert!(stdout.contains("MUTED"), "{stdout}");
    let cfg = get_config(&harness.socket);
    assert_eq!(cfg.volume.volume_db, -12.5);
    assert_eq!(cfg.volume.balance_db, -3.5);
    assert!(cfg.volume.muted);

    // `--unmute` only clears mute, keeping attenuation and balance.
    let v: VolumeStatus =
        serde_json::from_value(ctl_json(&harness.socket, &["volume", "--unmute"])).unwrap();
    assert_eq!(v.volume_db, -12.5);
    assert_eq!(v.balance_db, -3.5);
    assert!(!v.muted);

    // `avdsp ctl status` renders the volume line and respects hardware mixer metadata.
    let status_txt = ctl_ok(&harness.socket, &["status"]);
    assert!(status_txt.contains("volume:"), "{status_txt}");
    assert!(status_txt.contains("-12.5 dB"), "{status_txt}");

    harness.engine.set_snapshot(|s| {
        s.volume = Some(VolumeStatus {
            volume_db: -6.0,
            balance_db: 2.0,
            muted: false,
            hardware_muted: true,
            ..VolumeStatus::from_config(&Default::default())
        });
    });
    let shown = ctl_ok(&harness.socket, &["status"]);
    assert!(shown.contains("the DAC's own mute is on"), "{shown}");
    assert!(shown.contains("L -2.0 dB"), "{shown}");

    // Out-of-range volume returns daemon validation error (exit 1).
    let bad = ctl(&harness.socket, &["volume", "1.5"]);
    assert_eq!(bad.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&bad.stderr).contains("volume"),
        "{}",
        String::from_utf8_lossy(&bad.stderr)
    );
}

#[test]
fn scoped_measurement_cli_revokes_only_the_named_run() {
    let harness = Harness::start("cli-measure");
    let socket = &harness.socket;
    assert_eq!(ctl_json(socket, &["status"])["measure_run"], true);
    let reserve = [
        "measure",
        "reserve",
        "--client",
        "roomcal",
        "--nonce",
        "retry-key",
    ];
    let first = ctl_json(socket, &reserve);
    let retry = ctl_json(socket, &reserve);
    assert_eq!(retry["run_id"], first["run_id"]);
    assert!(retry["expires_in_ms"].as_u64() <= first["expires_in_ms"].as_u64());
    let id = first["run_id"].as_str().unwrap();
    assert_eq!(first["result"], "reserved");
    assert_eq!(first["expires_in_ms"], 15_000);
    let status = ctl_json(socket, &["measure", "status", "--id", id]);
    assert_eq!(status["status"]["client"], "roomcal");
    assert_eq!(status["status"]["state"], "reserved");

    for invalid in [
        vec!["--nonce", "retry-key"],
        vec!["--client", "roomcal"],
        vec!["--id", id, "--nonce", "retry-key", "--client", "roomcal"],
    ] {
        let mut args = vec!["measure", "stop"];
        args.extend(invalid);
        assert_eq!(ctl(socket, &args).status.code(), Some(2));
    }
    let unmatched = ctl(
        socket,
        &[
            "measure",
            "stop",
            "--nonce",
            "retry-key",
            "--client",
            "other",
            "--json",
        ],
    );
    assert_eq!(unmatched.status.code(), Some(1));
    let unmatched: serde_json::Value = serde_json::from_slice(&unmatched.stdout).unwrap();
    assert_eq!(unmatched["code"], "unknown_id");
    let stopped = ctl_json(
        socket,
        &[
            "measure",
            "stop",
            "--nonce",
            "retry-key",
            "--client",
            "roomcal",
        ],
    );
    assert_eq!(stopped["result"], "cancelled_before_start");
    assert_eq!(stopped["status"]["run_id"], id);
    assert_eq!(stopped["status"]["output_ended"], true);
    let second = ctl_json(socket, &["measure", "reserve"]);
    let new = second["run_id"].as_str().unwrap();

    let delayed = ctl(
        socket,
        &[
            "measure",
            "play",
            "/does-not-exist.wav",
            "--id",
            id,
            "--route",
            "master:0",
            "--ceiling-dbfs",
            "-10",
            "--json",
        ],
    );
    assert_eq!(delayed.status.code(), Some(1));
    let delayed: serde_json::Value = serde_json::from_slice(&delayed.stdout).unwrap();
    assert_eq!(delayed["result"], "error");
    assert_eq!(delayed["code"], "cancelled");
    assert_eq!(
        ctl_json(socket, &["measure", "stop", "--id", id])["result"],
        "already_ended"
    );
    assert_eq!(
        ctl_json(socket, &["measure", "status", "--id", new])["status"]["state"],
        "reserved"
    );

    let mismatch = ctl(
        socket,
        &[
            "measure",
            "play",
            "/does-not-exist.wav",
            "--id",
            new,
            "--route",
            "master:0",
            "--expect-main-device",
            "hw:CARD=USB,DEV=0",
            "--json",
        ],
    );
    assert_eq!(mismatch.status.code(), Some(1));
    let mismatch: serde_json::Value = serde_json::from_slice(&mismatch.stdout).unwrap();
    assert_eq!(mismatch["code"], "precondition_failed");
    assert_eq!(mismatch["reason"], "main_device");
    assert_eq!(mismatch["status"]["reason"], "main_device");
    assert_eq!(mismatch["status"]["run_id"], new);
    assert_eq!(mismatch["status"]["output_ended"], true);

    let reservation = ctl_json(socket, &["measure", "reserve"]);
    let id = reservation["run_id"].as_str().unwrap();
    let mismatch = ctl(
        socket,
        &[
            "measure",
            "play",
            "/does-not-exist.wav",
            "--id",
            id,
            "--route",
            "master:0",
            "--active",
            "--expect-calibration-revision",
            "foreign-0",
            "--json",
        ],
    );
    assert_eq!(mismatch.status.code(), Some(1));
    let mismatch: serde_json::Value = serde_json::from_slice(&mismatch.stdout).unwrap();
    assert_eq!(mismatch["code"], "precondition_failed");
    assert_eq!(mismatch["reason"], "calibration");
    assert_eq!(mismatch["status"]["reason"], "calibration");
}

#[test]
fn invalid_measurement_ceilings_cannot_claim_a_reservation() {
    let harness = Harness::start("measure-invalid-ceiling");
    let reservation = ctl_json(&harness.socket, &["measure", "reserve"]);
    let id = reservation["run_id"].as_str().unwrap();
    for value in ["NaN", "inf", "-inf", "1e999", "-1e999", "bogus", "0"] {
        let output = ctl(
            &harness.socket,
            &[
                "measure",
                "play",
                "/does-not-exist.wav",
                "--id",
                id,
                "--route",
                "master:0",
                "--ceiling-dbfs",
                value,
                "--json",
            ],
        );
        assert_eq!(output.status.code(), Some(1), "{value}: {output:?}");
        let reply: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(reply["code"], "invalid_params", "{value}: {reply}");
        let status = ctl_json(&harness.socket, &["measure", "status", "--id", id]);
        assert_eq!(status["status"]["state"], "reserved", "{value}: {status}");
    }
}

#[test]
fn blocking_scoped_play_wraps_terminal_errors_as_run_status() {
    use audivane_protocol::ipc::{MeasureErrorCode, MeasureResult, MeasureState, MeasureStatus};
    use serde_json::{Value, json};
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    use std::time::{Duration, Instant};

    // Resolve or build the CLI before starting the socket's deadline.
    common::avdsp_bin();
    let temp = common::TempDir::new("scoped-play-status");
    let socket = temp.join("daemon.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    std::thread::scope(|scope| {
        let server = scope.spawn(|| {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(Instant::now() < deadline, "CLI did not connect");
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(e) => panic!("accept: {e}"),
                }
            };
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            for (op, state) in [
                ("play", MeasureState::Preparing),
                ("status", MeasureState::Error),
            ] {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).unwrap() > 0, "missing {op}");
                let request: Value = serde_json::from_str(&line).unwrap();
                assert_eq!(request["method"], "measure_run");
                assert_eq!(request["params"]["op"], op);
                assert_eq!(request["params"]["run_id"], "fixture-1");
                let terminal = state == MeasureState::Error;
                let status = MeasureStatus {
                    run: 1,
                    run_id: Some("fixture-1".into()),
                    instance: Some("fixture".into()),
                    state,
                    result: terminal.then_some(MeasureResult::Error),
                    error_code: terminal.then_some(MeasureErrorCode::OverCeiling),
                    ..MeasureStatus::default()
                };
                writeln!(
                    stream,
                    "{}",
                    json!({
                        "id": request["id"],
                        "ok": { "instance": "fixture", "result": "status", "status": status }
                    })
                )
                .unwrap();
            }
        });
        let output = ctl(
            &socket,
            &[
                "measure",
                "play",
                "sweep.wav",
                "--route",
                "master:0",
                "--id",
                "fixture-1",
                "--json",
            ],
        );
        server.join().unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(reply["instance"], "fixture");
        assert_eq!(reply["result"], "status");
        assert_eq!(reply["status"]["result"], "error");
        assert_eq!(reply["status"]["error_code"], "over_ceiling");
    });
}
