use super::{CoupledFit, Fault, Value, fixture, impulse, json, load, no_alloc, two_way};
use audivane_dsp_core::chain::{Chain, ChainError, ChainSpec, workers::LanePool};
use audivane_dsp_core::convolution::matrix::ConvIrs;
use audivane_dsp_core::coupled_fit::MAX_LIVE_ROOM_TAPS;
use audivane_dsp_core::level::gain::StereoGainRamp;
use audivane_dsp_core::math::db::db_to_lin;
use audivane_dsp_core::upsampling::resample::ManualConfig;
use audivane_protocol::{
    ChainConfig, CrossfeedConfig, CrossfeedMode, DitherKind, OutputConfig, RateTarget,
    SpeakerConfig,
};
use std::time::Duration;

pub(super) fn spec() -> ChainSpec {
    ChainSpec {
        config: ChainConfig {
            speaker: Some(SpeakerConfig {
                enabled: true,
                path: "speaker.json".into(),
                drive_db: 0.,
                trim_db: 0.,
                woofer_db: 0.0,
                tweeter_db: 0.0,
                compensated: false,
            }),
            output: OutputConfig {
                bits: 32,
                dither: DitherKind::None,
            },
            ..ChainConfig::neutral()
        },
        sample_rate: 48_000,
        channels: 2,
        max_block: 512,
        irs: None,
    }
}

fn build(spec: ChainSpec, p: &Value) -> Result<Chain, ChainError> {
    Chain::try_new_with_speaker(spec, None, Some(load(p)))
}

#[test]
fn destination_requires_room_matching_metadata_and_no_second_calibration() {
    let mut p = fixture();
    assert!(!load(&p).has_destination());
    p["destination"] = json!("neutral-roomcal");
    assert!(CoupledFit::from_json(&serde_json::to_vec(&p).unwrap()).is_err());
    p = two_way();
    for malformed in [
        json!("other"),
        json!(null),
        json!(false),
        json!({"neutral-roomcal":null}),
    ] {
        p["destination"] = malformed;
        assert!(CoupledFit::from_json(&serde_json::to_vec(&p).unwrap()).is_err());
    }
    p["destination"] = json!("neutral-roomcal");
    assert!(load(&p).has_destination());
    let mut s = spec();
    assert!(build(s.clone(), &p).is_err());
    s.config.speaker.as_mut().unwrap().compensated = true;
    assert!(build(s.clone(), &fixture()).is_err());
    s.config.convolution = serde_json::from_value(json!([{"calibration":true}])).unwrap();
    s.irs = Some(ConvIrs::Channels(vec![vec![1.]]));
    assert!(matches!(build(s.clone(), &p), Err(ChainError::Speaker(_))));
    s.config.convolution[0].enabled = false;
    assert!(build(s, &p).is_ok());
}

#[test]
fn live_admission_checks_rate_channels_drive_and_room_work() {
    let p = fixture();
    assert!(Chain::try_new_with_speaker(spec(), None, None).is_err());
    for (rate, channels) in [(44100, 2), (96000, 2), (48000, 1), (48000, 4)] {
        assert!(
            build(
                ChainSpec {
                    sample_rate: rate,
                    channels,
                    ..spec()
                },
                &p
            )
            .is_err()
        );
    }
    let mut s = spec();
    s.config.crossfeed = Some(CrossfeedConfig {
        mode: CrossfeedMode::Binaural,
        ..Default::default()
    });
    assert!(matches!(build(s, &p), Err(ChainError::Speaker(_))));
    for (drive, trim) in [(0.1, 0.), (-37., 0.), (0., f64::NAN), (0., -61.)] {
        let mut s = spec();
        let cfg = s.config.speaker.as_mut().unwrap();
        cfg.drive_db = drive;
        cfg.trim_db = trim;
        assert!(build(s, &p).is_err());
    }
    let mut p = two_way();
    p["room"]["tweeter"][1] = json!(impulse(MAX_LIVE_ROOM_TAPS, 0));
    assert!(load(&p).validate_live().is_ok());
    p["room"]["tweeter"][1]
        .as_array_mut()
        .unwrap()
        .push(json!(0));
    let offline = load(&p);
    assert!(offline.validate_live().is_err());
    assert!(Chain::try_new_with_speaker(spec(), None, Some(offline)).is_err());
}

#[test]
fn live_drive_and_linked_ceiling_precede_crossfeed_and_worker_convolution() {
    let mut s = spec();
    let cfg = s.config.speaker.as_mut().unwrap();
    cfg.drive_db = -6.;
    cfg.trim_db = -12.;
    cfg.woofer_db = 3.;
    let mut p = fixture();
    p["room"] = json!({"woofer":[[16],[8]],"tweeter":[[1],[1]]});
    let mut chain = build(s.clone(), &p).unwrap();
    assert!(!chain.is_bit_transparent());
    let mut input = [0f32; 1024];
    // A finite pitch overshoot saturates at the fit peak before the room.
    // The linked ceiling then reduces both channels by the same factor.
    input[..4].copy_from_slice(&[3., -1., 0.25, 0.]);
    let mut tap = [0f32; 1024];
    let mut out = [0; 1024];
    let mut gain = StereoGainRamp::unity(48000);
    no_alloc::arm();
    chain.process_f32_with_gain_tapped(&input, &mut out, &mut gain, Some(&mut tap));
    let ops = no_alloc::disarm();
    assert_eq!(ops, 0);
    assert_eq!(chain.speaker_fault(), None);
    assert_eq!(chain.latency_out_frames(), 128);
    assert_eq!(chain.tail_out_frames(), 128 + 16383);
    assert_eq!(&tap[..256], &[0.; 256]);
    assert_eq!(tap[256], 1.);
    assert_eq!(tap[257], (-0.5 * db_to_lin(-6.)) as f32);
    assert_eq!(
        tap[258],
        (0.25 * 0.5 * db_to_lin(-6.) * 16. * db_to_lin(3.) * db_to_lin(-12.)) as f32
    );

    s.config.crossfeed = Some(CrossfeedConfig {
        mode: CrossfeedMode::None,
        width: 0.,
        ..Default::default()
    });
    s.config.convolution = serde_json::from_value(json!([{"calibration":true}])).unwrap();
    s.irs = Some(ConvIrs::Channels(vec![vec![0.5]]));
    let mut chain = build(s, &p).unwrap();
    let workers = LanePool::spawn(1, |_| ()).unwrap();
    workers.set_min_wait(Duration::from_secs(2));
    assert!(chain.attach_workers(&workers));
    let mut mixed = [0f32; 1024];
    chain.process_f32_with_gain_tapped(&input, &mut out, &mut gain, Some(&mut mixed));
    let first = chain.latency_out_frames() * 2;
    assert_eq!(mixed[first], mixed[first + 1]);
    assert!((mixed[first] - 0.25 * (tap[256] + tap[257])).abs() < 1e-6);
}

#[test]
fn speaker_fault_latches_across_callbacks_and_reset_restores_cold_start() {
    let mut s = spec();
    s.config.output = OutputConfig {
        bits: 16,
        dither: DitherKind::Tpdf,
    };
    let mut chain = build(s, &fixture()).unwrap();
    let mut input = [0.5f32; 1024];
    let mut out = [0; 1024];
    input[401] = f32::INFINITY;
    no_alloc::arm();
    chain.process_f32(&input, &mut out);
    let fault = chain.speaker_fault();
    let mut muted = [1; 1024];
    input[401] = 0.5;
    chain.process_f32(&input, &mut muted);
    chain.reset_to(77);
    let mut cold = [1; 1024];
    chain.process_f32(&input, &mut cold);
    let ops = no_alloc::disarm();
    assert_eq!(ops, 0);
    assert_eq!(fault, Some(Fault::NonfiniteInput));
    assert!(out[399] > 0);
    assert_eq!(out[400..], [0; 624]);
    assert_eq!(muted, [0; 1024]);
    assert_eq!(chain.speaker_fault(), None);
    assert!(cold[..256].iter().all(|n| n.abs() <= 1 << 16));
    assert!(cold[256] > 0);
}

#[test]
fn delay_and_fir_tail_scale_once_and_history_never_moves() {
    let mut s = spec();
    s.config.upsampler = ManualConfig {
        target: RateTarget::Ratio(2),
        taps: 256,
        ..Default::default()
    }
    .into_upsampler_config()
    .unwrap();
    let p = two_way();
    let mut a = build(s.clone(), &p).unwrap();
    let mut b = build(s.clone(), &p).unwrap();
    s.config.speaker = None;
    let mut plain = Chain::try_new(s).unwrap();
    assert_eq!(a.latency_out_frames() - plain.latency_out_frames(), 256);
    assert_eq!(
        a.tail_out_frames() - plain.tail_out_frames(),
        2 * (128 + 16383 * 2)
    );
    assert!(!a.inherit_filter_state(&mut b, usize::MAX));
    assert!(!a.take_input_filter_state(&mut b));
    assert!(a.take_stage_overlap_input_state(&mut b).is_none());
    assert!(!a.inherit_filter_state(&mut plain, usize::MAX));
    assert!(!plain.inherit_filter_state(&mut b, usize::MAX));
}

#[test]
fn rational_grid_rounds_the_combined_delay_and_flushes_the_longest_room_path() {
    let mut s = spec();
    s.config.upsampler = ManualConfig {
        target: RateTarget::Rate(44_100),
        taps: 32,
        taps_unit: audivane_protocol::TapsUnit::Input,
        cutoff: 0.95,
        ..Default::default()
    }
    .into_upsampler_config()
    .unwrap();
    let mut p = fixture();
    p["room"] = json!({"woofer":[[1],impulse(513,512)],"tweeter":[[1],[1]]});
    let mut a = build(s, &p).unwrap();
    let up = a.upsampler_runtime_mut().unwrap().latency_out_exact();
    let ratio = 44_100. / 48_000.;
    assert_eq!(a.latency_out_frames(), (up + 128. * ratio).round() as usize);
    assert_eq!(
        a.tail_out_frames(),
        (up + (128. + 16383. + 512.) * ratio).ceil() as usize
    );
}

#[test]
fn fault_silences_pending_room_output_and_dither_at_the_current_grid_position() {
    let mut s = spec();
    s.config.output = OutputConfig::default();
    s.config.convolution = serde_json::from_value(json!([{"calibration":true}])).unwrap();
    s.irs = Some(ConvIrs::Channels(vec![vec![1.]]));
    s.config.upsampler = ManualConfig {
        target: RateTarget::Rate(44_100),
        taps: 32,
        taps_unit: audivane_protocol::TapsUnit::Input,
        cutoff: 0.95,
        ..Default::default()
    }
    .into_upsampler_config()
    .unwrap();
    let mut chain = build(s, &fixture()).unwrap();
    let mut input = [0.5f32; 1024];
    let mut out = [-1; 1024];
    let mut tap = [-1.; 1024];
    let mut gain = StereoGainRamp::unity(44_100);
    chain.process_f32(&input[..1022], &mut out);
    let valid = chain.output_frames(17) * 2;
    let end = chain.output_frames(512) * 2;
    input[34] = f32::NAN;
    no_alloc::arm();
    chain.process_f32_with_gain_tapped(&input, &mut out, &mut gain, Some(&mut tap));
    let ops = no_alloc::disarm();
    assert_eq!(ops, 0);
    assert_eq!(chain.speaker_fault(), Some(Fault::NonfiniteInput));
    assert!(tap[valid - 1] > 0.2);
    assert!(out[valid - 1] > 0);
    assert!(out[valid..end].iter().all(|&x| x == 0));
    assert!(tap[valid..end].iter().all(|&x| x == 0.));
    assert_eq!(tap[end], -1.);
}
