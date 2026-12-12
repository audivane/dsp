//! `avdsp ctl` end-to-end tests: the real CLI binary against the real IPC
//! server and a mock engine.

mod common;

use audivane_protocol::ipc::EngineConfig;
use common::{Harness, ctl, ctl_json, ctl_ok};

fn get_config(socket: &std::path::Path) -> EngineConfig {
    serde_json::from_value(ctl_json(socket, &["config", "get"])).expect("config JSON")
}

#[test]
fn volume_cli_and_sink_slew_finish_before_a_paused_filter_build() {
    use audivane_io_core::sink_volume::SinkVolumeRequest;
    use audivane_protocol::ipc::{
        AbConfig, AbSide, Call, GuardMode, RpcError, SinkChoice, SinkVolumePolicy,
    };
    use audivane_protocol::{ChainConfig, EqProfile};
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::{Duration, Instant};

    // Resolve/build the CLI before starting any bounded waits.
    common::avdsp_bin();
    let harness = Harness::start_with("cli-volume-build", |cfg| {
        cfg.volume.volume_db = -30.0;
        cfg.volume.sink_volume = SinkVolumePolicy::Follow;
        cfg.volume.guard.mode = GuardMode::Limit;
        cfg.volume.guard.max_rise_db_per_s = 1000.0;
        cfg.ab = Some(AbConfig::chain(ChainConfig::neutral()));
    });
    let service = harness.daemon.service();
    let (started, building) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    let resume = Mutex::new(Some(resume));
    *harness.engine.on_build.lock().unwrap() = Some(Arc::new(move |cfg| {
        started.send(cfg.chain.eq.clone()).unwrap();
        if let Some(resume) = resume.lock().unwrap().take() {
            resume.recv_timeout(Duration::from_secs(15)).unwrap();
        }
        Ok(())
    }));

    let first = EqProfile {
        preamp_db: -3.0,
        ..Default::default()
    };
    let second = EqProfile {
        preamp_db: -6.0,
        ..Default::default()
    };
    let mut filter = harness.client();
    filter.send(Call::SetEq(Some(first.clone())));
    assert_eq!(
        building.recv_timeout(Duration::from_secs(5)).unwrap(),
        Some(first)
    );
    let mut later = harness.client();
    later.send(Call::SetEq(Some(second.clone())));
    assert!(building.recv_timeout(Duration::from_millis(100)).is_err());
    assert_eq!(get_config(&harness.socket).chain.eq, None);
    assert!(ctl_ok(&harness.socket, &["status"]).contains("volume:"));

    let mut control = harness.client();
    let first_level = control.ok(Call::SetVolumeGuarded {
        volume_db: None,
        balance_db: None,
        muted: None,
        if_instance: service.status().volume.unwrap().instance.unwrap(),
        if_revision: service.status().volume.unwrap().revision.unwrap(),
    });
    let reply = ctl_json(
        &harness.socket,
        &["volume", "-40", "--balance", "-4", "--mute"],
    );
    assert_eq!(reply["volume_db"], -40.0);
    assert_eq!(reply["muted"], true);
    let common::Reply::Error(error) = control.call(Call::SetVolumeGuarded {
        volume_db: Some(-12.0),
        balance_db: None,
        muted: None,
        if_instance: first_level["instance"].as_str().unwrap().to_owned(),
        if_revision: first_level["revision"].as_u64().unwrap(),
    }) else {
        panic!("accepted an obsolete guarded revision")
    };
    assert_eq!(error.code, RpcError::STALE_REVISION);
    assert_eq!(
        control.ok(Call::AbSelect {
            side: AbSide::B,
            crossfade_ms: 0.0
        })["current"],
        "b"
    );

    service.on_sink_volume(SinkVolumeRequest {
        sink: SinkChoice::Dsp,
        volume_db: Some(-35.0),
        balance_db: None,
        muted: None,
    });
    let deadline = Instant::now() + Duration::from_secs(2);
    while service.volume_tick() {
        assert!(Instant::now() < deadline, "sink slew stalled during build");
        std::thread::yield_now();
    }
    let during = get_config(&harness.socket);
    assert_eq!(
        (
            during.volume.volume_db,
            during.volume.balance_db,
            during.volume.muted
        ),
        (-35.0, -4.0, true)
    );
    let latest = service.status().volume.unwrap().revision;

    release.send(()).unwrap();
    for client in [&mut filter, &mut later] {
        let reply = serde_json::from_str(&client.read_line().unwrap()).unwrap();
        assert!(matches!(
            common::Reply::from_value(reply),
            common::Reply::Ok(_)
        ));
    }
    assert_eq!(
        building.recv_timeout(Duration::from_secs(2)).unwrap(),
        Some(second.clone())
    );
    let persisted = harness.wait_for_config(Duration::from_secs(5), |cfg| {
        cfg.chain.eq.as_ref() == Some(&second)
    });
    assert_eq!(persisted.volume, during.volume);
    assert_eq!(harness.engine.config_now().volume, during.volume);
    let status = service.status();
    assert_eq!(status.volume.unwrap().revision, latest);
    assert_eq!(status.ab.unwrap().current, Some(AbSide::B));
}

#[test]
fn cli_levels_survive_a_paused_preset_load() {
    use audivane_protocol::EqProfile;
    use audivane_protocol::ipc::Call;
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::Duration;

    common::avdsp_bin();
    let eq = Some(EqProfile {
        preamp_db: -6.0,
        ..Default::default()
    });
    let harness = Harness::start_with("cli-preset-build", |cfg| {
        cfg.volume.volume_db = -30.0;
        cfg.chain.eq = eq.clone();
    });
    let mut loader = harness.client();
    let save = |name: &str| Call::SavePreset {
        name: name.into(),
        overwrite: false,
        part: None,
        parts: None,
    };
    loader.ok(save("Quiet"));
    loader.ok(Call::SetEq(None));
    loader.ok(save("Flat"));
    // Rule out matching the original Quiet save in the final disk check.
    let timeout = Duration::from_secs(5);
    harness.wait_for_config(timeout, |cfg| cfg.active_preset.as_deref() == Some("Flat"));

    let (started, building) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    let resume = Mutex::new(resume);
    *harness.engine.on_build.lock().unwrap() = Some(Arc::new(move |cfg| {
        started.send(cfg.chain.eq.clone()).unwrap();
        resume
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(15))
            .unwrap();
        Ok(())
    }));
    loader.send(Call::LoadPreset {
        name: "Quiet".into(),
        part: None,
    });
    assert_eq!(building.recv_timeout(timeout).unwrap(), eq);

    ctl_json(
        &harness.socket,
        &["volume", "-40", "--balance", "-4", "--mute"],
    );
    let during = get_config(&harness.socket);
    assert_eq!(during.active_preset.as_deref(), Some("Flat"));
    assert!(during.chain.eq.is_none());
    let levels = during.volume;
    assert_eq!(
        (levels.volume_db, levels.balance_db, levels.muted),
        (-40.0, -4.0, true)
    );

    release.send(()).unwrap();
    let reply = serde_json::from_str(&loader.read_line().unwrap()).unwrap();
    assert!(matches!(
        common::Reply::from_value(reply),
        common::Reply::Ok(_)
    ));
    let engine = harness.engine.config_now();
    assert_eq!(engine.chain.eq, eq);
    assert_eq!(engine.volume, levels);
    let persisted =
        harness.wait_for_config(timeout, |cfg| cfg.active_preset.as_deref() == Some("Quiet"));
    assert_eq!(persisted.chain.eq, eq);
    assert_eq!(persisted.volume, levels);
}

#[test]
fn live_levels_and_side_survive_paused_ab_and_config_builds() {
    use audivane_dsp_daemon::control::config::ConfigStore;
    use audivane_protocol::EqProfile;
    use audivane_protocol::ipc::{AbConfig, AbSide, Call};
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::Duration;

    common::avdsp_bin();
    let timeout = Duration::from_secs(5);
    for edit_b in [true, false] {
        let harness = Harness::start_with("cli-ab-config-build", |cfg| {
            cfg.volume.volume_db = -30.0;
            cfg.ab = Some(AbConfig::chain(cfg.chain.clone()));
        });
        let mut editor = harness.client();
        let mut control = harness.client();
        let before = get_config(&harness.socket);
        let mut changed = before.chain.clone();
        changed.eq = Some(EqProfile {
            preamp_db: -6.0,
            ..Default::default()
        });
        let mut expected = before.clone();
        let call = if edit_b {
            expected.ab = Some(AbConfig::chain(changed));
            Call::SetAb(expected.ab.clone())
        } else {
            expected.chain = changed;
            Call::SetConfig(expected.clone())
        };

        let (started, building) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        let resume = Mutex::new(resume);
        *harness.engine.on_build.lock().unwrap() = Some(Arc::new(move |_| {
            started.send(()).unwrap();
            resume
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(15))
                .unwrap();
            Ok(())
        }));
        editor.send(call);
        building.recv_timeout(timeout).unwrap();

        control.ok(Call::SetVolume {
            volume_db: -40.0,
            balance_db: -4.0,
            muted: true,
        });
        assert_eq!(
            control.ok(Call::AbSelect {
                side: AbSide::B,
                crossfade_ms: 0.0,
            })["current"],
            "b"
        );
        let during = get_config(&harness.socket);
        assert_eq!(during.chain, before.chain);
        assert_eq!(during.ab, before.ab);
        let levels = during.volume;
        assert_eq!(
            (levels.volume_db, levels.balance_db, levels.muted),
            (-40.0, -4.0, true)
        );

        release.send(()).unwrap();
        let reply = serde_json::from_str(&editor.read_line().unwrap()).unwrap();
        let common::Reply::Ok(result) = common::Reply::from_value(reply) else {
            panic!("build rejected after live controls changed")
        };
        if edit_b {
            assert_eq!(result["current"], "b");
        }
        let accepted = harness.engine.config_now();
        assert_eq!(accepted.chain, expected.chain);
        assert_eq!(accepted.ab, expected.ab);
        assert_eq!(accepted.volume, levels);
        assert_eq!(control.ok(Call::Status)["ab"]["current"], "b");

        harness.wait_for_config(timeout, |cfg| {
            cfg.chain == expected.chain && cfg.ab == expected.ab
        });
        let loaded = ConfigStore::new(&harness.config_path).load().config;
        assert_eq!(loaded.chain, expected.chain);
        assert_eq!(loaded.ab, expected.ab);
        assert_eq!(loaded.volume, levels);

        // Without a published pair, the service must remember the live selection too.
        harness.engine.snapshot.lock().unwrap().ab = None;
        ctl_json(&harness.socket, &["volume", "--unmute"]);
        let status = control.ok(Call::Status);
        assert_eq!(status["volume"]["muted"], false);
        assert_eq!(status["ab"]["current"], "b");
    }
}

#[test]
fn a_newer_ab_offset_wins_over_an_older_pending_filter_edit() {
    use audivane_protocol::ipc::{AbConfig, Call, LevelMatch, RpcError};
    use audivane_protocol::{ChainConfig, EqProfile};
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::Duration;

    let ab = AbConfig::chain(ChainConfig::neutral());
    let harness = Harness::start_with("older-filter-build", |cfg| cfg.ab = Some(ab.clone()));
    let (started, building) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    let resume = Mutex::new(resume);
    *harness.engine.on_build.lock().unwrap() = Some(Arc::new(move |_| {
        started.send(()).unwrap();
        resume
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(10))
            .unwrap();
        Ok(())
    }));
    let mut filter = harness.client();
    filter.send(Call::SetEq(Some(EqProfile {
        preamp_db: -6.0,
        ..Default::default()
    })));
    building.recv_timeout(Duration::from_secs(5)).unwrap();

    let level = LevelMatch::Manual { offset_db: -2.0 };
    harness
        .client()
        .ok(Call::SetAb(Some(AbConfig { level, ..ab })));
    release.send(()).unwrap();
    let reply = serde_json::from_str(&filter.read_line().unwrap()).unwrap();
    let common::Reply::Error(error) = common::Reply::from_value(reply) else {
        panic!("accepted a stale filter build")
    };
    assert_eq!(error.code, RpcError::STALE_REVISION);
    let cfg = harness.wait_for_config(Duration::from_secs(5), |cfg| {
        cfg.ab.as_ref().is_some_and(|ab| ab.level == level)
    });
    assert!(cfg.chain.eq.is_none());
    assert_eq!(harness.engine.config_now().ab.unwrap().level, level);
}

#[test]
fn a_filter_edit_sent_to_the_full_path_after_its_build_keeps_newer_levels() {
    use audivane_protocol::ipc::{AbConfig, Call, LevelMatch, RpcError};
    use audivane_protocol::{ChainConfig, EqProfile};
    use std::sync::atomic::Ordering;
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::Duration;

    common::avdsp_bin();
    let ab = AbConfig::chain(ChainConfig::neutral());
    let harness = Harness::start_with("declined-filter-build", |cfg| {
        cfg.volume.volume_db = -30.0;
        cfg.ab = Some(ab.clone());
    });
    let service = harness.daemon.service();
    harness.engine.build_declines.store(true, Ordering::Relaxed);
    let (started, building) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    let resume = Mutex::new(resume);
    *harness.engine.on_build.lock().unwrap() = Some(Arc::new(move |_| {
        started.send(()).unwrap();
        resume
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(10))
            .unwrap();
        Ok(())
    }));
    let read_reply = |client: &mut common::TestClient| {
        common::Reply::from_value(serde_json::from_str(&client.read_line().unwrap()).unwrap())
    };

    // (a) A level change during the paused build survives the full path.
    let first = EqProfile {
        preamp_db: -3.0,
        ..Default::default()
    };
    let mut filter = harness.client();
    filter.send(Call::SetEq(Some(first.clone())));
    building.recv_timeout(Duration::from_secs(5)).unwrap();
    ctl_json(
        &harness.socket,
        &["volume", "-40", "--balance", "-4", "--mute"],
    );
    let during = get_config(&harness.socket).volume;
    assert_eq!(
        (during.volume_db, during.balance_db, during.muted),
        (-40.0, -4.0, true)
    );
    let latest = service.status().volume.unwrap().revision;
    release.send(()).unwrap();
    assert!(matches!(read_reply(&mut filter), common::Reply::Ok(_)));
    let persisted = harness.wait_for_config(Duration::from_secs(5), |cfg| {
        cfg.chain.eq.as_ref() == Some(&first)
    });
    assert_eq!(persisted.volume, during);
    let engine = harness.engine.config_now();
    assert_eq!(engine.chain.eq.as_ref(), Some(&first));
    assert_eq!(engine.volume, during);
    let service_cfg = get_config(&harness.socket);
    assert_eq!(service_cfg.chain.eq.as_ref(), Some(&first));
    assert_eq!(service_cfg.volume, during);
    assert_eq!(service.status().volume.unwrap().revision, latest);

    // (b) A structural change during the paused build wins: the declined
    // edit goes stale instead of applying its older config.
    filter.send(Call::SetEq(Some(EqProfile {
        preamp_db: -6.0,
        ..Default::default()
    })));
    building.recv_timeout(Duration::from_secs(5)).unwrap();
    let level = LevelMatch::Manual { offset_db: -2.0 };
    harness
        .client()
        .ok(Call::SetAb(Some(AbConfig { level, ..ab })));
    release.send(()).unwrap();
    let common::Reply::Error(error) = read_reply(&mut filter) else {
        panic!("a declined build applied over a newer config")
    };
    assert_eq!(error.code, RpcError::STALE_REVISION);
    let cfg = harness.wait_for_config(Duration::from_secs(5), |cfg| {
        cfg.ab.as_ref().is_some_and(|ab| ab.level == level)
    });
    assert_eq!(cfg.chain.eq.as_ref(), Some(&first));
    let engine = harness.engine.config_now();
    assert_eq!(engine.chain.eq.as_ref(), Some(&first));
    assert_eq!(engine.ab.unwrap().level, level);
    assert_eq!(get_config(&harness.socket).chain.eq.as_ref(), Some(&first));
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

#[test]
fn follower_limit_cli_parks_and_returns_followers_muted() {
    use serde_json::Value;

    // Resolve or build the CLI first. The names match no real card and the
    // mock engine opens no device, so nothing touches hardware.
    common::avdsp_bin();
    let harness = Harness::start_with("cli-follower-limit", |cfg| {
        cfg.rate.default_rate = 48_000;
        cfg.rate.allowed_rates = vec![48_000];
    });
    let socket = harness.socket.as_path();
    let devices: Vec<String> = (1..=4)
        .map(|n| format!("hw:CARD=AvItFake{n},DEV=0"))
        .collect();
    let dev = |n: usize| devices[n - 1].as_str();
    let fail = |args: &[&str], code: i32, expect: &str| {
        let out = ctl(socket, args);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(code), "{args:?}: {stderr}");
        assert!(stderr.contains(expect), "{args:?}: {stderr}");
    };
    // The JSON reply and the human text must agree on the limit and on any
    // advisory suggestion, which depends on this machine's core count.
    let limit = |args: &[&str], expected: u64| {
        let mut full = vec!["follower", "limit"];
        full.extend_from_slice(args);
        let text = ctl_ok(socket, &full);
        let reply = ctl_json(socket, &["follower", "limit"]);
        assert_eq!(reply["max_followers"], expected, "{reply}");
        assert_eq!(
            text.lines().next(),
            Some(format!("Maximum extra outputs: {expected}").as_str()),
            "{text}"
        );
        match reply.get("suggested_max_followers") {
            None => assert_eq!(text.lines().count(), 1, "{text}"),
            Some(n) => {
                assert!(n.as_u64().is_some_and(|n| n < expected), "{reply}");
                assert!(text.contains(&format!("limit of {n} ")), "{text}");
            }
        }
    };
    let slots = || -> Vec<(String, bool)> {
        let outputs = ctl_json(socket, &["outputs"]);
        let config = get_config(socket).outputs;
        let rows = outputs["followers"].as_array().unwrap();
        assert_eq!(rows.len(), config.followers.len(), "{outputs}");
        rows.iter()
            .zip(&config.followers)
            .enumerate()
            .map(|(i, (row, saved))| {
                assert_eq!(row["device"], saved.device.as_str());
                let parked = i >= config.max_followers as usize;
                // Both the wire state and the saved flag must say muted.
                if parked {
                    assert_eq!(row["device_rate"], 0, "{row}");
                    assert!(!saved.enabled, "{saved:?}");
                }
                assert_eq!(row["enabled"], saved.enabled && !parked, "{row}");
                (row["state"].as_str().unwrap().to_owned(), saved.enabled)
            })
            .collect()
    };
    let states = |expected: &[(&str, bool)]| {
        let got = slots();
        let got: Vec<(&str, bool)> = got.iter().map(|(s, e)| (s.as_str(), *e)).collect();
        assert_eq!(got, expected);
    };

    // No argument reads the wire default; `0` and `4` are explicit sets.
    limit(&[], 3);
    limit(&["4"], 4);
    for n in 1..=4 {
        let reply = ctl_json(socket, &["follower", "add", dev(n)]);
        assert_eq!(reply["followers"].as_array().unwrap().len(), n, "{reply}");
        assert_eq!(reply["followers"][n - 1]["state"], "off", "{reply}");
        assert_eq!(reply["followers"][n - 1]["enabled"], false, "{reply}");
    }
    let mut names = ["follower", "add", "hw:CARD=AvItFake5,DEV=0"];
    fail(&names, 1, "limit reached (4)");
    for n in 1..=4 {
        ctl_json(socket, &["follower", dev(n), "--enabled", "on"]);
    }
    ctl_json(
        socket,
        &[
            "follower",
            dev(4),
            "--follow-volume",
            "off",
            "--volume-db",
            "-24",
            "--trim-ms",
            "2.5",
        ],
    );
    states(&[("off", true); 4]);
    let saved = get_config(socket).outputs.followers;
    let mut ids: Vec<&str> = saved.iter().map(|f| f.output_id.as_str()).collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), 4, "{saved:?}");
    assert!(ids.iter().all(|id| !id.is_empty()), "{saved:?}");

    // Lowering parks the tail in place: closed, disabled, profile intact.
    limit(&["2"], 2);
    states(&[
        ("off", true),
        ("off", true),
        ("parked", false),
        ("parked", false),
    ]);
    let human = ctl_ok(socket, &["outputs"]);
    assert!(human.contains("followers:  4 saved, 2 parked"), "{human}");
    assert!(
        human.contains(&format!("follower:   {} parked, disabled", dev(4))),
        "{human}"
    );
    assert!(
        human.contains(&format!("follower:   {} off, trim", dev(1))),
        "{human}"
    );
    fail(&["follower", dev(4), "--enabled", "on"], 1, "is parked");
    fail(&["follower", "limit", "-1"], 2, "");
    limit(&[], 2);

    // Zero parks every slot and is not mistaken for "no argument".
    limit(&["0"], 0);
    states(&[("parked", false); 4]);
    let status = ctl_ok(socket, &["status"]);
    assert!(status.contains("followers:  4 saved, 4 parked"), "{status}");
    names[2] = "hw:CARD=AvItFake6,DEV=0";
    fail(&names, 1, "limit reached (0)");
    limit(&[], 0);
    assert_eq!(harness.engine.config_now().outputs.max_followers, 0);

    // Raising the limit returns every slot muted with its identity and
    // profile, and a returned slot can then be enabled on its own.
    limit(&["4"], 4);
    states(&[("off", false); 4]);
    let returned = get_config(socket).outputs.followers;
    for (now, before) in returned.iter().zip(&saved) {
        let mut before = before.clone();
        before.enabled = false;
        assert_eq!(now, &before);
    }
    let human = ctl_ok(socket, &["status"]);
    assert!(!human.contains("parked"), "{human}");
    assert!(
        human.contains(&format!(
            "follower:   {} off, disabled, trim +2.50 ms, volume -24.0 dB\n",
            dev(4)
        )),
        "{human}"
    );
    let reply: Value = ctl_json(socket, &["follower", dev(4), "--enabled", "on"]);
    assert_eq!(reply["followers"][3]["enabled"], true, "{reply}");
    states(&[
        ("off", false),
        ("off", false),
        ("off", false),
        ("off", true),
    ]);
    assert_eq!(
        harness.engine.config_now().outputs,
        get_config(socket).outputs
    );
}
