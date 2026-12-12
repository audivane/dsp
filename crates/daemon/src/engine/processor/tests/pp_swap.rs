//! Shared 48 kHz, 5 ms stereo fixture for the two chain swap entry points.

use super::super::{ActiveChain, handover_budget};
use audivane_dsp_core::chain::{Chain, ChainSpec};
use audivane_dsp_core::convolution::matrix::ConvIrs;
use audivane_protocol::{
    ChainConfig, ConvolutionConfig, HarmonicsApproximation, HarmonicsOutputNetwork,
    harmonics_preset, harmonics_system, output_stage::output_stage_preset,
};
use std::cell::Cell;
use std::f64::consts::TAU;
use std::time::Instant;

pub(in crate::engine) const RATE: u32 = 48_000;
pub(in crate::engine) const PERIOD: usize = 240;
pub(in crate::engine) const CHANNELS: usize = 2;
pub(in crate::engine) const SWAP_BLOCK: usize = 16;

thread_local! {
    // Sum frames dispatched to chains, including any warm-up and crossfade.
    pub(in crate::engine) static RENDERED_FRAMES: Cell<Option<usize>> = const { Cell::new(None) };
}

pub(in crate::engine) fn chain(id: &str, room: bool, circuit_active: bool) -> ActiveChain {
    let mut harmonics = harmonics_system(id).unwrap().to_config();
    if !circuit_active {
        let network = output_stage_preset("pp_triode").unwrap().to_stage(None);
        crate::harmonics_test_wiring::amplifier(&mut harmonics).approximation =
            Some(HarmonicsApproximation {
                layers: vec![harmonics_preset("pp_triode").unwrap().to_layer()],
                output_network: Some(HarmonicsOutputNetwork::from_stage(&network)),
                pp_supply: None,
                circuit_fit: None,
                input_gain_db: None,
                input_high_pass: None,
            });
        crate::harmonics_test_wiring::set_circuit(&mut harmonics, false);
    }
    let mut config = ChainConfig {
        harmonics: Some(harmonics),
        ..Default::default()
    };
    let irs = room.then(|| {
        config.convolution.push(ConvolutionConfig {
            enabled: true,
            ir_path: "synthetic-room.wav".into(),
            gain_db: 0.0,
            name: None,
            matrix: None,
            calibration: false,
            ir_lead: None,
        });
        let mut taps = vec![0.0; 131_072];
        taps[0] = 0.9;
        *taps.last_mut().unwrap() = 0.01;
        ConvIrs::from(vec![taps])
    });
    let chain = Chain::new(ChainSpec {
        config,
        sample_rate: RATE,
        channels: CHANNELS,
        max_block: PERIOD,
        irs,
    });
    if room {
        assert!(chain.conv_state_bytes() > handover_budget(PERIOD, RATE, 0.0));
    }
    ActiveChain::Single(Box::new(chain))
}

pub(in crate::engine) fn check_transition(
    path: &str,
    warm_frames: usize,
    fade_block: usize,
    mut render: impl FnMut(usize, &[f32], &mut [i32]),
) {
    // The review probe's shaped noise at -14 dBFS RMS, with separate history
    // on each channel. Use real circuit output throughout the transition.
    let mut state = 0xc696_2ed0_b4a4_9b25u64;
    let mut lowpass = [[0.; 3]; CHANNELS];
    let k = [40., 400., 4000.].map(|f| 1. - (-TAU * f / f64::from(RATE)).exp());
    let mut data: Vec<f32> = (0..RATE as usize * CHANNELS)
        .map(|i| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            let x = (state >> 11) as f64 / (1u64 << 52) as f64 - 1.;
            let l = &mut lowpass[i % CHANNELS];
            for (v, k) in l.iter_mut().zip(k) {
                *v += k * (x - *v);
            }
            (4. * l[0] + 1.3 * l[1] + 0.4 * l[2] + 0.05 * x) as f32
        })
        .collect();
    let rms = (data.iter().map(|&x| f64::from(x).powi(2)).sum::<f64>() / data.len() as f64).sqrt();
    let gain = (10f64.powf(-14. / 20.) / rms) as f32;
    data.iter_mut()
        .for_each(|x| *x = (*x * gain).clamp(-1., 1.));

    // Through two periods past the fade-in, the last that is checked.
    let blocks = ((fade_block + 1) * PERIOD + warm_frames + 3 * PERIOD).div_ceil(PERIOD);
    let mut audio = Vec::with_capacity(blocks * PERIOD * CHANNELS);
    let mut costs = Vec::with_capacity(blocks);
    for (block, input) in data
        .as_chunks::<{ PERIOD * CHANNELS }>()
        .0
        .iter()
        .take(blocks)
        .enumerate()
    {
        let mut output = [0; PERIOD * CHANNELS];
        RENDERED_FRAMES.set(Some(0));
        let start = Instant::now();
        render(block, input, &mut output);
        costs.push(start.elapsed().as_secs_f64() * f64::from(RATE) / PERIOD as f64 * 100.0);
        assert_eq!(
            RENDERED_FRAMES.replace(None),
            Some(PERIOD),
            "{path} block {block} must render exactly one period of chain input"
        );
        audio.extend(output);
    }

    let cut = (fade_block + 1) * PERIOD * CHANNELS;
    assert_eq!(&audio[cut - CHANNELS..cut], &[0, 0]);
    let fade_in = cut + warm_frames * CHANNELS;
    assert!(audio[cut..fade_in].iter().all(|&x| x == 0));
    // The first frame after warm-up is bounded by the first fade weight
    // even for full-scale circuit output. The fade then restores audio.
    let first_weight = 0.5 * (1.0 - (std::f64::consts::PI / PERIOD as f64).cos());
    assert!(
        audio[fade_in..fade_in + CHANNELS]
            .iter()
            .all(|&x| f64::from(x).abs() <= first_weight * 2_147_483_648.0 + 1.0)
    );
    let audible = |samples: &[i32]| samples.iter().any(|&x| x.unsigned_abs() > 10_000_000);
    assert!(audible(&audio[cut - PERIOD * CHANNELS..cut]));
    assert!(audible(
        &audio[fade_in + PERIOD * CHANNELS..fade_in + 2 * PERIOD * CHANNELS]
    ));

    // Informational timing for the solo probe. CI asserts frame coverage
    // and audio samples, so machine load cannot make the test fail.
    let end = fade_block + 1 + (warm_frames + PERIOD).div_ceil(PERIOD);
    let transition = &costs[SWAP_BLOCK..end];
    let max = transition.iter().copied().fold(0.0, f64::max);
    let mean = transition.iter().sum::<f64>() / transition.len() as f64;
    println!(
        "{path}: {} transition periods, mean {mean:.1}%, max {max:.1}%",
        transition.len()
    );
}
