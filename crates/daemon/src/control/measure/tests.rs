//! Tests for the measurement control half.

use super::check::{DeviceRoutes, check_request, output_pair_guard};
use super::ready::{ReadyGate, readiness};
use super::*;
use audivane_protocol::RateRatio;
use audivane_protocol::ipc::{
    EngineConfig, EngineState, FollowerConfig, FollowerState, MeasureChain, MeasurePlayRequest,
    MeasureRoute, OutputChannels, SinkChoice,
};
use std::time::{Duration, Instant};
fn wav(channels: usize, peak: f64) -> Wav {
    Wav {
        rate: 48_000,
        channels: vec![vec![peak; 100]; channels],
    }
}

fn req(routes: &[(&str, u32)]) -> MeasurePlayRequest {
    MeasurePlayRequest {
        file: "x.wav".into(),
        routes: routes
            .iter()
            .map(|(d, c)| MeasureRoute {
                device: d.to_string(),
                channel: *c,
            })
            .collect(),
        chain: MeasureChain::Bypass,
        mute_others: true,
        keepalive_db: Some(-100.0),
        lead_in_ms: 2000.0,
    }
}

fn cfg() -> EngineConfig {
    let mut c = EngineConfig {
        device: "hw:CARD=USB,DEV=0".into(),
        ..EngineConfig::default()
    };
    c.outputs
        .followers
        .push(FollowerConfig::new("hw:CARD=USB_1,DEV=0"));
    c
}

#[test]
fn bad_requests_are_refused() {
    let c = cfg();
    let err = |r: MeasurePlayRequest, w: Wav| {
        check_request(&r, &c, None, 2, false, &w)
            .unwrap_err()
            .message
    };
    assert!(err(req(&[("master", 0)]), wav(1, 0.95)).contains("peaks at -0.45 dBFS"));
    // Bypass leaves 3 dB; active 1 dB.
    let x = 10f64.powf(-2.5 / 20.0);
    assert!(err(req(&[("master", 0)]), wav(1, x)).contains("above -3 dBFS"));
    let mut r = req(&[("master", 0)]);
    r.chain = MeasureChain::Active;
    assert!(check_request(&r, &c, None, 2, false, &wav(1, x)).is_ok());
    assert!(err(req(&[("master", 2)]), wav(1, 0.5)).contains("channel 2"));
    assert!(err(req(&[("hw:CARD=X,DEV=0", 0)]), wav(1, 0.5)).contains("neither"));
    assert!(err(req(&[("master", 0), ("master", 0)]), wav(1, 0.5)).contains("twice"));
    assert!(err(req(&[("master", 0)]), wav(2, 0.5)).contains("2 channels"));
    assert!(err(req(&[]), wav(1, 0.5)).contains("empty"));
    let mut r = req(&[("master", 0)]);
    r.keepalive_db = Some(-20.0);
    assert!(err(r, wav(1, 0.5)).contains("keepalive_db"));
    let mut r = req(&[("master", 0)]);
    r.lead_in_ms = 100.0;
    assert!(err(r, wav(1, 0.5)).contains("lead_in_ms"));
    let mut c2 = cfg();
    c2.outputs.followers[0].enabled = false;
    assert!(
        check_request(
            &req(&[("hw:CARD=USB_1,DEV=0", 0)]),
            &c2,
            None,
            2,
            false,
            &wav(1, 0.5)
        )
        .unwrap_err()
        .message
        .contains("disabled")
    );
}

#[test]
fn a_parked_follower_cannot_be_measured_or_hold_up_the_main_output() {
    let mut c = cfg();
    c.outputs.max_followers = 0;
    let file = wav(1, 0.5);
    let r = req(&[(FOLLOWER, 0)]);
    let error = check_request(&r, &c, None, 2, false, &file).unwrap_err();
    assert_eq!(
        error.code,
        audivane_protocol::ipc::MeasureErrorCode::RouteInvalid
    );
    assert!(error.message.contains("parked"));
    assert!(check_request(&req(&[("master", 0)]), &c, None, 2, false, &file).is_ok());

    // The limit can change between request validation and arming.
    let status = audivane_protocol::ipc::OutputsStatus::from_config(&c.outputs);
    let gate = |follower| run_gate(1.0, |_| (status.clone(), routes_to(follower)));
    assert!(gate(true).unwrap_err().contains("parked"));
    assert!(gate(false).is_ok());
}

#[test]
fn output_expectations_cover_every_resolved_device() {
    let mut c = cfg();
    let follower = c.outputs.followers[0].device.clone();
    let routes = check_request(
        &req(&[("master", 0), (&follower, 1)]),
        &c,
        None,
        2,
        false,
        &wav(1, 0.5),
    )
    .unwrap();
    let pairs = [
        (c.device.clone(), OutputChannels::DEFAULT),
        (follower.clone(), OutputChannels([2, 3])),
    ];
    let err =
        output_pair_guard(pairs[..1].iter().cloned().collect(), &c.device, &routes).unwrap_err();
    assert_eq!(
        err.code,
        audivane_protocol::ipc::MeasureErrorCode::PreconditionFailed
    );
    assert!(err.message.contains(&follower));
    let guard = output_pair_guard(pairs.into(), &c.device, &routes).unwrap();
    assert!(
        guard
            .check_config(&c, Some(&c.device))
            .unwrap_err()
            .contains(&follower)
    );
    c.outputs.followers[0].output_channels = Some(OutputChannels([2, 3]));
    assert!(guard.check_config(&c, Some(&c.device)).is_ok());
    c.output_channels = Some(OutputChannels([1, 0]));
    assert!(
        guard
            .check_config(&c, Some(&c.device))
            .unwrap_err()
            .contains(&c.device)
    );
}

#[test]
fn confirmed_endpoint_id_is_distinct_from_the_configured_selector() {
    let mut c = cfg();
    c.device = "USB Audio".into();
    let endpoint = "{endpoint-a}";
    let req = req(&[(endpoint, 0)]);
    let routes = check_request(&req, &c, Some(endpoint), 2, true, &wav(1, 0.5)).unwrap();
    let guard = output_pair_guard(
        [(endpoint.to_owned(), OutputChannels::DEFAULT)].into(),
        endpoint,
        &routes,
    )
    .unwrap();
    assert!(guard.check_config(&c, Some("USB Audio")).is_ok());
    assert!(guard.check_config(&c, Some("another selector")).is_err());
    assert!(
        output_pair_guard(
            [("USB Audio".into(), OutputChannels::DEFAULT)].into(),
            endpoint,
            &routes,
        )
        .is_err()
    );
}

#[test]
fn a_stale_explicit_route_is_an_output_pair_precondition_when_guarded() {
    const STALE: &str = "{0.0.0.00000000}.{11111111-1111-1111-1111-111111111111}";
    const OPEN: &str = "{0.0.0.00000000}.{22222222-2222-2222-2222-222222222222}";
    let mut c = cfg();
    c.device = "Speakers (USB Audio)".into();
    let file = wav(1, 0.5);
    let stale = req(&[(STALE, 0)]);
    let error = check_request(&stale, &c, Some(OPEN), 2, true, &file).unwrap_err();
    assert_eq!(
        error.code,
        audivane_protocol::ipc::MeasureErrorCode::PreconditionFailed
    );
    assert!(error.message.contains(STALE) && error.message.contains(OPEN));
    let error = check_request(&stale, &c, Some(OPEN), 2, false, &file).unwrap_err();
    assert_eq!(
        error.code,
        audivane_protocol::ipc::MeasureErrorCode::RouteInvalid
    );
    assert!(check_request(&req(&[(OPEN, 0)]), &c, Some(OPEN), 2, true, &file).is_ok());
}

#[test]
fn wav_files_read_exactly() {
    let dir = std::env::temp_dir().join(format!("audivane-measure-wav-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join("a.wav");
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: 44_100,
        bits_per_sample: 24,
        sample_format: hound::SampleFormat::Int,
    };
    let mut w = hound::WavWriter::create(&p, spec).unwrap();
    for s in [1i32, -2, 8_388_607, -8_388_608] {
        w.write_sample(s).unwrap();
    }
    w.finalize().unwrap();
    let x = read_wav(p.to_str().unwrap()).unwrap();
    assert_eq!(x.rate, 44_100);
    assert_eq!(
        x.channels[0],
        vec![1.0 / 8_388_608.0, 8_388_607.0 / 8_388_608.0]
    );
    assert_eq!(x.channels[1], vec![-2.0 / 8_388_608.0, -1.0]);
    // Exact at the left-justified word.
    assert_eq!((x.channels[0][0] * 2_147_483_648.0) as i32, 1 << 8);
    // A float file with a NaN is refused.
    let q = dir.join("nan.wav");
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: 48_000,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut w = hound::WavWriter::create(&q, spec).unwrap();
    for s in [0.1f32, f32::NAN, 0.2] {
        w.write_sample(s).unwrap();
    }
    w.finalize().unwrap();
    let e = read_wav(q.to_str().unwrap()).unwrap_err();
    assert!(e.contains("sample 1") && e.contains("finite"), "{e}");
    let _ = std::fs::remove_dir_all(&dir);
}

fn snap() -> crate::api::EngineSnapshot {
    crate::api::EngineSnapshot {
        state: EngineState::Playing,
        device: "hw:CARD=USB,DEV=0".into(),
        error: None,
        format: None,
        graph_rate: 48_000,
        output_rate: 48_000,
        ratio: RateRatio::ONE,
        quantum: 1024,
        latency_ms: 5.0,
        filter_latency_ms: 0.0,
        alsa_buffer: None,
        fractional_bridges: [None; 2],
        conv_latency_ms: 0.0,
        xruns: 0,
        dsp_load: 0.0,
        dsp_active: true,
        active_sink: Some(SinkChoice::Dsp),
        ab: None,
        load_calibration: [None, None],
        load_calibration_held_generation: None,
        volume: None,
        dsp_node: None,
        direct_node: None,
        frames_out: 0,
        chain_generation: 0,
        chain_swap_seq: 0,
        gaps: Default::default(),
        device_caps: None,
        effective_rates: Vec::new(),
        direct_rates: Vec::new(),
        playable_rates: Vec::new(),
        effective_default_rate: None,
        dither_bits: None,
        dither_bits_b: None,
        bypass_resampler: None,
        rt_load_max: 0.0,
        varispeed: None,
        waiting_for_device: false,
    }
}

/// The outputs with the one follower of `cfg()` in `state`.
fn outputs(state: FollowerState) -> audivane_protocol::ipc::OutputsStatus {
    let mut o = audivane_protocol::ipc::OutputsStatus::from_config(&cfg().outputs);
    o.followers[0].state = state;
    o.followers[0].device_rate = 48_000;
    o
}

const FOLLOWER: &str = "hw:CARD=USB_1,DEV=0";

fn routes_to(follower: bool) -> DeviceRoutes {
    if follower {
        vec![(Some(FOLLOWER.to_string()), vec![(0, 0)])]
    } else {
        vec![(None, vec![(0, 0)])]
    }
}

/// Run the gate every 50 ms for `secs` on what `at` says at each time:
/// the time it armed (or the error).
fn run_gate(
    secs: f64,
    mut at: impl FnMut(f64) -> (audivane_protocol::ipc::OutputsStatus, DeviceRoutes),
) -> Result<f64, String> {
    let t0 = Instant::now();
    let mut gate = ReadyGate::new(t0);
    let mut t = 0.0;
    while t <= secs {
        let (o, routes) = at(t);
        let r = readiness(&snap(), &o, &routes, MeasureChain::Active)?;
        if gate.step(t0 + Duration::from_secs_f64(t), r)?.is_some() {
            return Ok(t);
        }
        t += 0.05;
    }
    Err("still waiting".into())
}

/// A rate (or ratio) that keeps changing ends the wait at the 30 s
/// deadline instead of preparing for ever; so does a routed follower
/// whose 10 s keep restarting with alignment moves.
#[test]
fn the_deadline_holds_on_every_waiting_path() {
    let t0 = Instant::now();
    let mut gate = ReadyGate::new(t0);
    let mut t = 0.0;
    let err = loop {
        let mut s = snap();
        s.graph_rate = if (t * 10.0) as u64 % 6 < 3 {
            48_000
        } else {
            44_100
        };
        let o = outputs(FollowerState::Locked);
        let r = readiness(&s, &o, &routes_to(false), MeasureChain::Active).unwrap();
        match gate.step(t0 + Duration::from_secs_f64(t), r) {
            Ok(None) => {}
            Ok(Some(_)) => panic!("armed on a moving rate at {t}"),
            Err(e) => break (t, e),
        }
        t += 0.05;
        assert!(t < 40.0, "still preparing");
    };
    assert!((30.0..30.2).contains(&err.0), "{err:?}");
    assert!(err.1.contains("not steady"), "{}", err.1);
    let e = run_gate(60.0, |t| {
        let mut o = outputs(FollowerState::Locking);
        o.alignment_ms = (t / 8.0).floor();
        (o, routes_to(true))
    })
    .unwrap_err();
    assert!(e.contains("within 30 s") && e.contains("locking"), "{e}");
}
