use super::*;
use audivane_protocol::{CutoffMode, OutputConfig, TapsUnit};

fn context(source_rate: u32, output: u32) -> BuildContext {
    BuildContext {
        source_rate,
        ratio: RateRatio::from_rates(source_rate, output),
        channels: 2,
        max_block: 128,
        pipelines: 4,
        output: OutputConfig::default(),
        workspace: budget::DESIGN_WORKSPACE_FLOOR,
    }
}

fn manual(taps: usize, preserve_samples: bool, cutoff_mode: CutoffMode) -> FilterDesign {
    let config = standard::ManualConfig {
        taps,
        taps_unit: TapsUnit::Output,
        preserve_samples,
        cutoff_mode,
        ..Default::default()
    };
    super::super::Named::of(&config.into_upsampler_config().unwrap())
        .unwrap()
        .design
}

fn forced(d: &FilterDesign, cx: &BuildContext, rung: u32) -> Prepared {
    let d = d.with_output(&cx.output);
    let FilterDesign::Kernel(k) = &d else {
        unreachable!()
    };
    let bridge = Bridge::new(cx.source_rate, cx.ratio, rung).unwrap();
    let candidate = primary_candidate(k, cx, bridge, true).unwrap();
    let (grid, recipe) = candidate.primary.unwrap();
    prepare_primary(&d, cx, candidate.plan, grid, recipe).unwrap()
}

#[test]
fn bridge_has_exact_intermediate_sample_instants() {
    for rung in audivane_protocol::ratio::FRACTIONAL_RUNGS {
        let ratio = RateRatio::from_rates(44_100, 3_072_000);
        let g = Bridge::new(44_100, ratio, rung).unwrap();
        let h = g.kernel();
        let stride = g.ratio.up as usize;
        assert_eq!(h.len(), g.taps());
        for (i, &v) in h.iter().step_by(stride).enumerate() {
            assert_eq!(v, f64::from(u8::from(i == g.delay)));
        }
        let response = |f: f64| {
            let df = f / (f64::from(g.intermediate_rate) * stride as f64);
            h.iter()
                .enumerate()
                .map(|(i, &h)| {
                    h * (std::f64::consts::TAU * df * (i as f64 - g.delay as f64 * stride as f64))
                        .cos()
                })
                .sum::<f64>()
                / stride as f64
        };
        for i in 0..=16 {
            let f = 44_100.0 * f64::from(i) / 16.0;
            assert!((response(f) - 1.0).abs() < 1e-11, "{g:?} at {f}");
            let stop = f64::from(g.intermediate_rate) - 44_100.0 + 977.0 * f64::from(i);
            assert!(
                response(stop).abs() < 10f64.powf(-235.0 / 20.0),
                "{g:?} at {stop}"
            );
        }
    }
}

#[test]
fn stage_counts_reset_and_split_on_every_external_phase() {
    let d = manual(256, false, CutoffMode::Fraction);
    for (source, output, rung) in [
        (44_100, 3_072_000, 16),
        (96_000, 44_100, 4),
        (192_000, 48_000, 4),
    ] {
        let cx = context(source, output);
        let prepared = forced(&d, &cx, rung);
        let mut whole = super::super::build(&prepared, &cx, 0.0).unwrap().unwrap();
        let mut split = super::super::build(&prepared, &cx, 0.0).unwrap().unwrap();
        let mut split = split.split_channels().unwrap();
        let ratio = cx.ratio;
        let a: [f64; 128] = std::array::from_fn(|i| (i as f64 / 17.0).sin());
        let b = a.map(|v| -0.4 * v);
        let max = ratio.max_frames_out(cx.max_block);
        let mut x = vec![0.0; max];
        let mut y = x.clone();
        let mut z = x.clone();
        for p in 0..u64::from(ratio.down) {
            let p = p + (u64::MAX / 2 / u64::from(ratio.down)) * u64::from(ratio.down);
            whole.reset_to(p);
            split.iter_mut().for_each(|lane| lane.reset_to(p));
            let mut pos = p;
            for n in [0, 1, 2, 1, 113, 0, 128, 79] {
                let count = ratio.frames_out(pos, n);
                assert_eq!(whole.output_frames(n), count);
                whole.process(&[&a[..n], &b[..n]], &mut [&mut x[..count], &mut y[..count]]);
                for (lane, (input, expected)) in split.iter_mut().zip([(&a, &x), (&b, &y)]) {
                    assert_eq!(lane.output_frames(n), count);
                    lane.process(&[&input[..n]], &mut [&mut z[..count]]);
                    assert_eq!(&z[..count], &expected[..count]);
                }
                pos += n as u64;
            }
        }
        let bridge = prepared.plan.bridge.unwrap();
        let length = prepared.plan.grid_taps;
        let latency =
            (cx.max_block * rung as usize + bridge.delay) as f64 + (length - 1) as f64 / 2.0;
        assert_eq!(whole.latency_out_exact(), latency * bridge.ratio.as_f64());
    }
}

#[test]
fn a_staged_decimator_keeps_passband_tones_and_rejects_a_fold() {
    let d = manual(1024, false, CutoffMode::NyquistStop);
    let cx = context(96_000, 44_100);
    let prepared = forced(&d, &cx, 4);
    let mut rt = super::super::build(&prepared, &cx, 0.0).unwrap().unwrap();
    let mut x = [0.0; 128];
    let mut a = [0.0; 60];
    let mut b = [0.0; 60];
    let mut rms = |frequency: f64| {
        rt.reset();
        let mut power = 0.0;
        let mut count = 0;
        for block in 0..128 {
            for (i, x) in x.iter_mut().enumerate() {
                let t = (block * 128 + i) as f64 / 96_000.0;
                *x = (std::f64::consts::TAU * frequency * t).sin();
            }
            let frames = rt.output_frames(x.len());
            rt.process(&[&x, &x], &mut [&mut a[..frames], &mut b[..frames]]);
            if block >= 64 {
                power += a[..frames].iter().map(|x| x * x).sum::<f64>();
                count += frames;
            }
        }
        (power / f64::from(count as u32)).sqrt()
    };
    assert!((rms(19_000.0) - std::f64::consts::FRAC_1_SQRT_2).abs() < 1e-3);
    assert!(rms(24_000.0) < 1e-7);
}

#[test]
fn preserved_samples_survive_at_coincident_output_instants() {
    let cx = context(44_100, 48_000);
    let d = manual(1201, true, CutoffMode::Fraction);
    let prepared = forced(&d, &cx, 4);
    let bridge = prepared.plan.bridge.unwrap();
    let mut rt = super::super::build(&prepared, &cx, 0.0).unwrap().unwrap();
    let l = bridge.ratio.up as usize;
    let m = bridge.ratio.down as usize;
    let delay = (cx.max_block * 4 + prepared.kernel.unwrap().delay + bridge.delay) * l;
    let input_at = (0..m)
        .find(|i| (i * 4 * l + delay).is_multiple_of(m))
        .unwrap();
    let output_at = (input_at * 4 * l + delay) / m;
    let mut seen = 0;
    let mut found = false;
    for block in 0..12 {
        let mut x = [0.0; 128];
        if input_at / 128 == block {
            x[input_at % 128] = 0.375;
        }
        let mut a = vec![0.0; rt.output_frames(x.len())];
        let mut b = a.clone();
        rt.process(&[&x, &x], &mut [&mut a, &mut b]);
        if output_at >= seen && output_at < seen + a.len() {
            assert!((a[output_at - seen] - 0.375).abs() < 2e-14);
            found = true;
        }
        seen += a.len();
    }
    assert!(found);
}
