use super::super::*;
use audivane_dsp_core::chain::{Chain, ChainSpec};
use audivane_protocol::{Band, ChainConfig, EqProfile, FilterType, RateTarget};

#[test]
fn ab_warmup_includes_the_slower_eq_settle_before_the_room_ring() {
    use audivane_dsp_core::chain::AbChain;
    use audivane_dsp_core::level::ab_level::AbLevel;
    use audivane_protocol::ConvolutionConfig;

    const RATE: u32 = 48_000;
    let spec = |q| {
        let mut ir = vec![0.0; RATE as usize / 2 + 1];
        ir[0] = 0.5;
        *ir.last_mut().unwrap() = -0.5;
        ChainSpec {
            config: ChainConfig {
                eq: Some(EqProfile {
                    bands: vec![Band {
                        kind: FilterType::Notch,
                        freq_hz: 100.0,
                        gain_db: 0.0,
                        q,
                        enabled: true,
                    }],
                    ..Default::default()
                }),
                convolution: vec![ConvolutionConfig {
                    enabled: true,
                    name: None,
                    ir_path: "synthetic-room.wav".into(),
                    gain_db: 0.0,
                    calibration: false,
                    ir_lead: None,
                    matrix: None,
                }],
                ..ChainConfig::neutral()
            },
            sample_rate: RATE,
            channels: 2,
            max_block: 256,
            irs: Some(vec![ir].into()),
        }
    };
    let slow = Chain::new(spec(22.0)).settle_out_frames() as usize;
    assert!(slow > 0);
    let pair = AbChain::new(spec(2.0), spec(22.0), AbLevel::fixed(0.0)).unwrap();
    let mut incoming = ActiveChain::Ab(Box::new(pair));
    let ring_cap = RATE as usize;
    let room_only = incoming.cold_warm_frames(ring_cap);
    let warm = incoming.handover_warm_frames(&mut ActiveChain::Bypass, 0, ring_cap, RATE, true);
    assert_eq!(warm, room_only + slow);
}

#[test]
fn ab_splits_a_rational_period_that_exceeds_its_chain_block() {
    use audivane_dsp_core::chain::AbChain;
    use audivane_dsp_core::level::ab_level::AbLevel;
    use audivane_dsp_core::level::gain::StereoGainRamp;
    use audivane_dsp_core::upsampling::resample::ManualConfig;

    let rate = 44_100;
    let out_rate = 48_000;
    let block = audivane_protocol::chain_max_block(1024, rate);
    let mut config = ChainConfig::neutral();
    config.upsampler = ManualConfig {
        target: RateTarget::Rate(out_rate),
        taps: 1024,
        ..Default::default()
    }
    .into_upsampler_config()
    .unwrap();

    // The third 1115-frame PCM period at 160/147 needs one more source
    // frame than the nominal quantum. Leave scratch space for all of it.
    let pos = 2 * block as u64;
    let spec = || ChainSpec {
        config: config.clone(),
        sample_rate: rate,
        channels: 2,
        max_block: block,
        irs: None,
    };
    let make = || {
        let ab = AbChain::new(spec(), spec(), AbLevel::fixed(0.0)).unwrap();
        let mut chain = ActiveChain::Ab(Box::new(ab));
        chain.align_to(pos);
        chain
    };
    let mut chain = make();
    let mut reference = make();
    let frames = chain.ratio().frames_in_for(pos, 1115);
    assert_eq!(frames, block + 1);
    let input: Vec<_> = (0..frames * 2)
        .map(|i| (i as f32 * 0.13).sin() * 0.2)
        .collect();
    let mut output = vec![0; chain.output_frames(frames) * 2];
    let mut expected = output.clone();

    for (chain, out, scratch) in [
        (&mut reference, &mut expected, block),
        (&mut chain, &mut output, frames),
    ] {
        let mut gain = StereoGainRamp::unity(out_rate);
        chain.process_in_with_gain(DspIn::F32(&input), out, 2, scratch, &mut gain, None);
    }
    assert_eq!(output, expected);
    assert_eq!(chain.input_pos(), reference.input_pos());
}
