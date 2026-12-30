//! Wire-format and back-compatibility tests.

use super::*;

#[test]
fn wire_format() {
    let r = Request {
        id: 2,
        call: Call::AbSelect {
            side: AbSide::B,
            crossfade_ms: 10.0,
        },
    };
    let s = serde_json::to_string(&r).unwrap();
    assert_eq!(
        s,
        r#"{"id":2,"method":"ab_select","params":{"side":"b","crossfade_ms":10.0}}"#
    );
    let back: Request = serde_json::from_str(&s).unwrap();
    assert_eq!(back, r);
    let blind: Request =
        serde_json::from_str(r#"{"id":3,"method":"ab_blind","params":{"enabled":true}}"#).unwrap();
    assert_eq!(blind.call, Call::AbBlind { enabled: true });
    let st: Request = serde_json::from_str(r#"{"id":1,"method":"status"}"#).unwrap();
    assert_eq!(st.call, Call::Status);
    let resp = Response {
        id: 1,
        result: Outcome::Error(RpcError {
            code: 1,
            message: "x".into(),
        }),
    };
    assert_eq!(
        serde_json::to_string(&resp).unwrap(),
        r#"{"id":1,"error":{"code":1,"message":"x"}}"#
    );
    let cfg: EngineConfig = serde_json::from_str(r#"{"device":"hw:Loopback,0,0"}"#).unwrap();
    assert_eq!(cfg.quantum, 1024);
    assert_eq!(cfg.alsa_periods, 3);
    let fresh = EngineConfig::default();
    assert_eq!((fresh.quantum, fresh.alsa_periods), (256, 3));
    assert_eq!(serde_json::to_value(fresh).unwrap()["alsa_periods"], 3);
    assert!(cfg.rate.follow_source);
    assert_eq!(cfg.rate.conflict, RateConflict::KeepCurrent);
}

#[test]
fn browser_lead_mode_wire_format() {
    let live: Request =
        serde_json::from_str(r#"{"id":1,"method":"set_lead_mode","params":{"mode":"live"}}"#)
            .unwrap();
    assert_eq!(live.call, Call::SetLeadMode(LeadMode::Live));
    let safe: Request =
        serde_json::from_str(r#"{"id":2,"method":"set_lead_mode","params":{"mode":"safe"}}"#)
            .unwrap();
    assert_eq!(safe.call, Call::SetLeadMode(LeadMode::Safe));
    let ahead: Request = serde_json::from_str(
        r#"{"id":3,"method":"set_lead_mode","params":{"mode":"render_ahead","ms":5000}}"#,
    )
    .unwrap();
    assert_eq!(
        ahead.call,
        Call::SetLeadMode(LeadMode::RenderAhead { ms: 5000 })
    );
    assert_eq!(
        serde_json::to_string(&Call::SetLeadMode(LeadMode::Safe)).unwrap(),
        r#"{"method":"set_lead_mode","params":{"mode":"safe"}}"#
    );
    let action = Call::SetLeadMode(LeadMode::Live);
    assert_eq!(
        serde_json::to_string(&action).unwrap(),
        r#"{"method":"set_lead_mode","params":{"mode":"live"}}"#
    );
    assert_eq!(
        serde_json::to_string(&OverloadAction::RaiseLead).unwrap(),
        r#""raise_lead""#
    );
}

#[test]
fn calibration_enabled_is_left_out_when_on() {
    let cal: CalibrationConfig =
        serde_json::from_str(r#"{"path":"/x/bundle.json","label":"desk","design_rate_hz":48000}"#)
            .unwrap();
    assert!(cal.enabled);
    assert!(serde_json::to_value(&cal).unwrap().get("enabled").is_none());
    let mut off = cal.clone();
    off.enabled = false;
    let value = serde_json::to_value(&off).unwrap();
    assert_eq!(value["enabled"], false);
    assert_eq!(
        serde_json::from_value::<CalibrationConfig>(value).unwrap(),
        off
    );
    let call = Call::BundleEnable { on: false };
    assert_eq!(
        serde_json::to_string(&call).unwrap(),
        r#"{"method":"bundle_enable","params":{"on":false}}"#
    );
}

#[test]
fn volume_wire_format_and_back_compat() {
    let req = Request {
        id: 7,
        call: Call::SetVolume {
            volume_db: -12.5,
            balance_db: -1.5,
            muted: true,
        },
    };
    let encoded = serde_json::to_string(&req).unwrap();
    assert_eq!(
        encoded,
        r#"{"id":7,"method":"set_volume","params":{"volume_db":-12.5,"balance_db":-1.5,"muted":true}}"#
    );
    let decoded: Request = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded, req);

    // Old config JSON without `volume` field deserializes with defaults.
    let cfg: EngineConfig = serde_json::from_str(r#"{"device":"hw:0,0"}"#).unwrap();
    assert_eq!(cfg.volume, VolumeConfig::default());
    assert_eq!(cfg.volume.volume_db, 0.0);
    assert_eq!(cfg.volume.balance_db, 0.0);
    assert!(!cfg.volume.muted);

    // New fields default to today's behaviour.
    assert_eq!(cfg.volume.sink_volume, SinkVolumePolicy::Ignore);
    assert_eq!(cfg.volume.guard.mode, GuardMode::Off);
    assert_eq!(cfg.volume.max_volume_db, None);
    let full: VolumeConfig = serde_json::from_str(
        r#"{"volume_db":-20,"max_volume_db":-6,
                "sink_volume":"follow","guard":{"mode":"limit","stream_max_db":-12}}"#,
    )
    .unwrap();
    assert_eq!(full.sink_volume, SinkVolumePolicy::Follow);
    assert_eq!(full.guard.mode, GuardMode::Limit);
    assert_eq!(full.guard.max_rise_db_per_s, GUARD_DEFAULT_RISE_DB_PER_S);
    assert_eq!(full.guard.stream_max_db, Some(-12.0));

    // Partial VolumeConfig defaults omitted fields.
    let partial: VolumeConfig = serde_json::from_str(r#"{"volume_db":-6.0}"#).unwrap();
    assert_eq!(partial.volume_db, -6.0);
    assert_eq!(partial.balance_db, 0.0);
    assert!(!partial.muted);

    // Status without `volume` field deserializes cleanly with `None`.
    let status_json = r#"{
            "version":"0.1.0",
            "state":"ready",
            "device":"hw:0,0",
            "error":null,
            "format":null,
            "graph_rate":48000,
            "output_rate":48000,
            "ratio":1,
            "quantum":1024,
            "latency_ms":0.0,
            "xruns":0,
            "dsp_load":0.0,
            "dsp_enabled":true,
            "active_sink":null,
            "passthrough":{"intact":true,"broken_because":[]},
            "ab":null
        }"#;
    let status: Status = serde_json::from_str(status_json).unwrap();
    assert_eq!(status.volume, None);
}

#[test]
fn design_rpc_wire_formats() {
    let call: Request = serde_json::from_str(
        r#"{"id":1,"method":"resolve_design","params":{"preset":"recommended"}}"#,
    )
    .unwrap();
    assert_eq!(
        call.call,
        Call::ResolveDesign {
            preset: "recommended".into()
        }
    );
    let call: Request = serde_json::from_str(
            r#"{"id":2,"method":"check_design","params":{"design":{"kind":"interpolator","method":"cosine"}}}"#,
        )
        .unwrap();
    let Call::CheckDesign {
        design,
        target,
        source_rate,
    } = call.call
    else {
        panic!("{call:?}")
    };
    assert_eq!((target, source_rate), (None, None));
    assert_eq!(design.design.kind_name(), "interpolator");
    let call: Request = serde_json::from_str(
            r#"{"id":3,"method":"check_design","params":{"design":{"kind":"interpolator","method":"cosine"},"target":{"ratio":4},"source_rate":48000}}"#,
        )
        .unwrap();
    assert!(matches!(
        call.call,
        Call::CheckDesign {
            target: Some(crate::RateTarget::Ratio(4)),
            source_rate: Some(48_000),
            ..
        }
    ));
    let check = DesignCheck {
        errors: vec![crate::design::FieldError {
            path: "design.window.beta".into(),
            message: "must be between 0 and 40 (got 41)".into(),
        }],
        plans: vec![RatePlan {
            source_rate: 44_100,
            ratio: crate::RateRatio::integer(8),
            plan: crate::design::DesignPlan {
                bridge: None,
                grid_up: 8,
                grid_down: 1,
                grid_taps: 0,
                grid_taps_exact: true,
                workspace_bytes: 0,
                resident_bytes: 0,
                cpu_load: None,
                bounded_peak_db: None,
                tunable: None,
            },
        }],
        notes: vec![],
        advice: None,
    };
    let value = serde_json::to_value(&check).unwrap();
    assert_eq!(value["errors"][0]["path"], "design.window.beta");
    assert_eq!(value["plans"][0]["ratio"]["up"], 8);
    assert!(value["plans"][0]["plan"].get("cpu_load").is_none());
    assert!(value["plans"][0]["plan"].get("tunable").is_none());
    assert_eq!(serde_json::from_value::<DesignCheck>(value).unwrap(), check);
}

/// The tunable cascade wire fields: a stage selection on
/// `upsampler_response` and the measured report on a design plan.
#[test]
fn tunable_wire_fields_round_trip() {
    use crate::design::{TunableReport, TunableStageReport};
    let call: Request = serde_json::from_str(
        r#"{"id":4,"method":"upsampler_response","params":{"source_rate":48000,"stage":2}}"#,
    )
    .unwrap();
    assert!(matches!(
        call.call,
        Call::UpsamplerResponse {
            stage: Some(2),
            source_rate: Some(48_000),
            ..
        }
    ));
    let whole = serde_json::to_value(Call::UpsamplerResponse {
        config: None,
        source_rate: None,
        window: None,
        stage: None,
    })
    .unwrap();
    assert!(whole["params"].get("stage").is_none(), "{whole}");
    let report = TunableReport {
        requested_db: Some(120.0),
        requested_stage: Some(1),
        image_db: 120.75,
        image_hz: 24_035.0,
        image_stage: 0,
        pass_hz: 19_200.0,
        pass_dev_db: 0.001,
        pass_stage: 2,
        bounded_peak_db: 18.58,
        delay_frames: 5405,
        span_frames: 193_555,
        image_warning: Some("the images reach -26.7 dB".into()),
        notes: vec!["a pin".into()],
        stages: vec![TunableStageReport {
            input_rate: 48_000,
            order: 32,
            taps: None,
            passband_end: 0.9,
            pass_dev_db: 0.001,
            stop_edge: 0.98,
            stop_db: 141.0,
            bounded_peak_db: 3.2,
        }],
    };
    let plan = crate::design::DesignPlan {
        bridge: None,
        grid_up: 16,
        grid_down: 1,
        grid_taps: 0,
        grid_taps_exact: true,
        workspace_bytes: 0,
        resident_bytes: 0,
        cpu_load: Some(0.1),
        bounded_peak_db: Some(18.58),
        tunable: Some(report),
    };
    let value = serde_json::to_value(&plan).unwrap();
    assert_eq!(value["tunable"]["image_stage"], 0);
    assert!(value["tunable"]["stages"][0].get("taps").is_none());
    assert_eq!(
        serde_json::from_value::<crate::design::DesignPlan>(value).unwrap(),
        plan
    );
    // Absent from older replies.
    let mut value = serde_json::to_value(&plan).unwrap();
    value.as_object_mut().unwrap().remove("tunable");
    assert_eq!(
        serde_json::from_value::<crate::design::DesignPlan>(value)
            .unwrap()
            .tunable,
        None
    );
}

#[test]
fn output_eq_wire_format_distinguishes_absent_profile_and_partial_patch() {
    use serde_json::json;

    assert_eq!(
        serde_json::to_value(Call::GetOutputEq).unwrap(),
        json!({"method": "get_output_eq"})
    );
    let mut edit = json!({"method":"set_output_eq", "params":{
        "output_id":"slot", "revision":"instance-5", "mode":"off"
    }});
    let call = serde_json::from_value::<Call>(edit.clone()).unwrap();
    assert_eq!(serde_json::to_value(call).unwrap(), edit);
    edit["params"]["mode"] = json!("own");
    edit["params"]["profile"] = json!({"preamp_db": -4.0});
    assert!(serde_json::from_value::<Call>(edit.clone()).is_err());
    edit["params"]["profile"] = json!(EqProfile::default());
    let call = serde_json::from_value::<Call>(edit.clone()).unwrap();
    assert_eq!(serde_json::to_value(call).unwrap(), edit);
    let entry = OutputEqEntry {
        output_id: "slot".to_string(),
        device: "hw:CARD=USB,DEV=0".to_string(),
        mode: OutputEqMode::Off,
        profile: None,
    };
    assert_eq!(json!(entry).get("profile"), Some(&serde_json::Value::Null));
}

#[test]
fn follower_limit_wire_format() {
    use serde_json::json;

    assert_eq!(
        json!(Call::GetFollowerLimit),
        json!({"method": "get_follower_limit"})
    );
    let set = |n| json!({"method":"set_max_followers","params":{"max_followers":n}});
    for n in [0, u32::MAX] {
        let call = Call::SetMaxFollowers { max_followers: n };
        assert_eq!(json!(call), set(json!(n)));
        assert_eq!(serde_json::from_value::<Call>(set(json!(n))).unwrap(), call);
    }
    for n in [
        json!(-1),
        json!(1.5),
        json!(4294967296_u64),
        json!("3"),
        json!(null),
    ] {
        assert!(serde_json::from_value::<Call>(set(n)).is_err());
    }
    let mut reply = FollowerLimit {
        max_followers: 5,
        suggested_max_followers: None,
    };
    assert_eq!(json!(reply), json!({"max_followers": 5}));
    reply.suggested_max_followers = Some(0);
    assert_eq!(
        json!(reply),
        json!({"max_followers": 5, "suggested_max_followers": 0})
    );
}

#[test]
fn follower_limit_counts_muted_slots_and_keeps_parked_devices_closed() {
    use serde_json::json;

    let mut cfg: OutputsConfig = serde_json::from_value(json!({})).unwrap();
    assert_eq!(cfg, OutputsConfig::default());
    assert_eq!(json!(cfg)["max_followers"], 3);
    cfg.followers = (1..=4)
        .map(|i| FollowerConfig::new(format!("hw:{i},0")))
        .collect();
    cfg.playing_mut()[0].enabled = false;
    assert_eq!(cfg.playing().len(), 3);
    let status = OutputsStatus::from_config(&cfg);
    assert_eq!(status.followers[0].state, FollowerState::Off);
    let parked = &status.followers[3];
    assert_eq!(json!(parked.state), "parked");
    assert!(!parked.enabled);
    assert_eq!(parked.device_rate, 0);
    assert_eq!(parked.level_db, None);
    cfg.max_followers = 0;
    cfg.park_excess();
    assert!(cfg.playing().is_empty());
    assert_eq!(json!(cfg)["max_followers"], 0);
    cfg.max_followers = u32::MAX;
    assert_eq!(cfg.playing().len(), 4);
    assert!(cfg.playing().iter().all(|f| !f.enabled));
}

#[test]
fn uploads_wire_format() {
    let remove = Call::UploadsRemove {
        path: "/data/files/ir/a.wav".into(),
        ignore_presets: false,
    };
    assert_eq!(
        serde_json::to_string(&remove).unwrap(),
        r#"{"method":"uploads_remove","params":{"path":"/data/files/ir/a.wav"}}"#
    );
    let remove = Call::UploadsRemove {
        path: "/a.wav".into(),
        ignore_presets: true,
    };
    assert_eq!(
        serde_json::to_string(&remove).unwrap(),
        r#"{"method":"uploads_remove","params":{"path":"/a.wav","ignore_presets":true}}"#
    );
    let list = UploadsList {
        folder: "/data/files".into(),
        entries: vec![UploadEntry {
            kind: UploadKind::Ir,
            name: "a.wav".into(),
            path: "/data/files/ir/a.wav".into(),
            bytes: 4,
            files: 1,
            label: None,
            uses: vec![UploadUse {
                kind: UploadUseKind::Convolution,
                detail: None,
            }],
        }],
    };
    let value = serde_json::to_value(&list).unwrap();
    assert_eq!(value["folder"], "/data/files");
    assert_eq!(value["entries"][0]["kind"], "ir");
    assert_eq!(value["entries"][0]["uses"][0]["kind"], "convolution");
    assert!(value["entries"][0].get("label").is_none());
    let back: UploadsList = serde_json::from_value(value).unwrap();
    assert_eq!(back, list);
    assert_eq!(UPLOAD_KINDS, ["ir", "binaural", "room"]);
}

#[test]
fn expert_import_and_machine_check_are_optional_on_the_wire() {
    use serde_json::{from_value, json, to_value};

    let mut config: EngineConfig = from_value(json!({"device": "default"})).unwrap();
    assert!(!config.custom_circuit_expert);
    assert!(
        to_value(&config)
            .unwrap()
            .get("custom_circuit_expert")
            .is_none()
    );
    config.custom_circuit_expert = true;
    assert_eq!(to_value(&config).unwrap()["custom_circuit_expert"], true);

    let mut call = json!({"method": "harmonics_custom_import", "params": {"text": ".end"}});
    assert_eq!(
        to_value(from_value::<Call>(call.clone()).unwrap()).unwrap(),
        call
    );
    call["params"]["expert"] = json!("bounded");
    assert_eq!(
        to_value(from_value::<Call>(call.clone()).unwrap()).unwrap(),
        call
    );

    let mut reply = json!({
        "limits": CustomCircuitSize::default(), "diagnostics": [], "gate": {"state": "not_run"}
    });
    let legacy: CustomCircuitDraft = from_value(reply.clone()).unwrap();
    assert!(!legacy.bounded_available);
    assert!(legacy.machine_check.is_none());
    assert_eq!(to_value(legacy).unwrap(), reply);
    reply["bounded_available"] = json!(true);
    reply["machine_check"] = json!({
        "normal_p99": 0.5, "stress_p99": 0.75, "worst": 1.1, "misses": 1,
        "late": 2, "blocks": 128, "warning": true, "extended": true
    });
    let draft: CustomCircuitDraft = from_value(reply.clone()).unwrap();
    let check: crate::CustomMachineCheck = draft.machine_check.unwrap();
    assert_eq!(check.blocks, 128);
    assert_eq!(to_value(draft).unwrap(), reply);
}

#[test]
fn harmonics_output_compensation_round_trips_and_defaults_to_unity() {
    let mut config = HarmonicsConfig::blank();
    let value = serde_json::to_value(&config).unwrap();
    assert!(value.get("post_gain_db").is_none());
    assert_eq!(
        serde_json::from_value::<HarmonicsConfig>(value).unwrap(),
        config
    );
    for db in [-24.0, -3.37, 24.0] {
        config.post_gain_db = db;
        config.validate().unwrap();
        let json = serde_json::to_string(&config).unwrap();
        assert_eq!(
            serde_json::from_str::<HarmonicsConfig>(&json).unwrap(),
            config
        );
    }
    for db in [-24.01, 24.01, f64::INFINITY, f64::NAN] {
        config.post_gain_db = db;
        assert!(config.validate().unwrap_err().contains("post_gain_db"));
    }
}

#[test]
fn legacy_harmonics_calls_still_request_full_readouts() {
    let call: Call =
        serde_json::from_str(r#"{"method":"harmonics_readout","params":{"sweep":true}}"#).unwrap();
    assert!(matches!(
        call,
        Call::HarmonicsReadout {
            clip_only: false,
            sweep: true,
            ..
        }
    ));
    assert!(
        serde_json::to_value(call).unwrap()["params"]
            .get("clip_only")
            .is_none()
    );
}

#[test]
fn legacy_dc_block_is_dropped_only_at_chain_roots() {
    use serde_json::json;
    let patch = json!({"dc_block": null, "harmonics": {"dc_block": false}, "eq": null});
    let cfg: EngineConfig = serde_json::from_value(json!({
        "device": "hw:0,0",
        "chain": {"dc_block": {"enabled": true}, "harmonics": {
            "devices": [], "edges": [], "dc_block": false
        }},
        "ab": {"b": {"patch": patch}},
        "outputs": {"followers": [
            {"device": "hw:1,0", "chain_patch": patch},
            {"device": "hw:2,0", "chain_patch": {"dc_block": null}}
        ]}
    }))
    .unwrap();
    let saved = serde_json::to_value(cfg).unwrap();
    assert!(saved["chain"].get("dc_block").is_none());
    assert_eq!(saved["chain"]["harmonics"]["dc_block"], false);
    let expected = json!({"harmonics": {"dc_block": false}, "eq": null});
    assert_eq!(saved["ab"]["b"]["patch"], expected);
    assert_eq!(saved["outputs"]["followers"][0]["chain_patch"], expected);
    assert!(
        saved["outputs"]["followers"][1]
            .get("chain_patch")
            .is_none()
    );
}

#[test]
fn stems_start_with_six_and_retain_saved_four() {
    let mut cfg = EngineConfig::default();
    assert_eq!(cfg.stems.layout, StemsLayout::Six);
    assert!(!cfg.stems.enabled);
    let fresh = serde_json::to_value(&cfg).unwrap();
    assert!(fresh.get("stems").is_none());
    let restored: EngineConfig = serde_json::from_value(fresh).unwrap();
    assert_eq!(restored.stems.layout, StemsLayout::Six);

    cfg.stems.layout = StemsLayout::Four;
    let mut saved = serde_json::to_value(cfg).unwrap();
    assert_eq!(saved["stems"]["layout"], "four");
    let restored: EngineConfig = serde_json::from_value(saved.clone()).unwrap();
    assert_eq!(restored.stems.layout, StemsLayout::Four);

    saved["stems"].as_object_mut().unwrap().remove("layout");
    let legacy: EngineConfig = serde_json::from_value(saved).unwrap();
    assert_eq!(legacy.stems.layout, StemsLayout::Four);
}
