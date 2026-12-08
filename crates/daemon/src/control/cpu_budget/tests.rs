//! Tests for the CPU admission modules.

use super::cost::landing_cost;
use super::*;
use audivane_dsp_core::cpu_bench::KernelRates;
use audivane_dsp_core::design;
use audivane_protocol::ipc::{EngineConfig, OverloadAction, RateFallbackCause};
use audivane_protocol::{RateRatio, RateTarget, UpsamplerConfig};

fn manual(taps: usize, ratio: u32) -> UpsamplerConfig {
    audivane_dsp_core::resample::ManualConfig {
        target: RateTarget::Ratio(ratio),
        taps,
        ..Default::default()
    }
    .into_upsampler_config()
    .unwrap()
}

fn slow_machine() -> KernelRates {
    KernelRates {
        dot: vec![(256 << 10, 1.0e9), (8 << 20, 0.8e9)],
        // Slow spectra and transforms: the FFT polyphase engine runs a
        // 4M-tap kernel in a fraction of a core on a desktop, so the
        // refusals below need a slow machine.
        spectral: vec![(256 << 10, 0.06e9), (8 << 20, 0.05e9), (64 << 20, 0.03e9)],
        fft: vec![(2048, 4.0e-9), (32768, 4.0e-9)],
        mul_add: 0.3e9,
        quantizer: KernelRates::floor().quantizer,
        bridge_profile: KernelRates::floor().bridge_profile,
        elapsed: std::time::Duration::ZERO,
    }
}

/// A config whose graph runs at 48 kHz only.
fn base() -> EngineConfig {
    let mut cfg = EngineConfig::default();
    cfg.rate.allowed_rates = vec![48_000];
    cfg
}

#[test]
fn a_binaural_crossfeed_is_priced_on_the_audio_thread() {
    let rates = slow_machine();
    let mut cfg = base();
    cfg.chain.crossfeed = Some(audivane_protocol::CrossfeedConfig {
        enabled: true,
        mode: audivane_protocol::CrossfeedMode::Binaural,
        binaural_path: concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../brir/tests/fixtures/simple_free_field_hrir.sofa"
        )
        .into(),
        ..Default::default()
    });
    let load = binaural_load(&rates, &cfg.chain, 48_000, 1024);
    assert!(load > 0.0, "{load}");
    // Four single-channel convolvers, not one.
    let (native, taps) =
        audivane_dsp_brir::taps(&cfg.chain.crossfeed.as_ref().unwrap().binaural_path).unwrap();
    assert_eq!(native, 48_000);
    let one = design::budget::convolution_secs(&rates, taps, 48_000, 1024);
    assert!((load / one - 4.0).abs() < 1e-12, "{load} vs {one}");
    // The filter-model modes cost nothing here.
    cfg.chain.crossfeed = Some(audivane_protocol::CrossfeedConfig::default());
    assert_eq!(binaural_load(&rates, &cfg.chain, 48_000, 1024), 0.0);
}

fn heavy() -> EngineConfig {
    let mut cfg = base();
    cfg.chain.upsampler = manual(4 << 20, 16);
    cfg
}

/// Mono float WAVs of `taps` taps at 48 kHz in a fresh directory.
fn matrix_irs(tag: &str, taps: usize, names: &[&str]) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("audivane_budget_{tag}_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: 48_000,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    for name in names {
        let mut w = hound::WavWriter::create(dir.join(name), spec).unwrap();
        for i in 0..taps {
            w.write_sample(if i == 0 { 0.5_f32 } else { 0.0 }).unwrap();
        }
        w.finalize().unwrap();
    }
    dir
}

fn matrix_item(
    dir: &std::path::Path,
    routes: &[(usize, usize, &str)],
) -> audivane_protocol::ConvolutionConfig {
    audivane_protocol::ConvolutionConfig {
        name: None,
        enabled: true,
        ir_path: Default::default(),
        gain_db: 0.0,
        matrix: Some(
            routes
                .iter()
                .map(|&(input, output, f)| audivane_protocol::MatrixEntry {
                    input,
                    output,
                    ir_path: dir.join(f),
                    channel: None,
                    gain_db: 0.0,
                })
                .collect(),
        ),
        calibration: false,
    }
}

/// A filter matrix over budget is refused with its own message (also
/// through `set_convolution`, a change that leaves the upsampler
/// alone); removing or shortening it passes even while still over.
#[test]
fn a_heavy_filter_matrix_is_refused_and_can_always_be_removed() {
    let dir = matrix_irs("refuse", 65_536, &["a.wav", "b.wav"]);
    let mut full = base();
    full.chain.convolution = vec![matrix_item(
        &dir,
        &[
            (0, 0, "a.wav"),
            (1, 0, "b.wav"),
            (0, 1, "b.wav"),
            (1, 1, "a.wav"),
        ],
    )];
    // A machine on which the four convolvers alone take 2.4 cores (two:
    // 1.2, still over).
    let slow = slow_machine();
    let w = worst_case(&slow, &full, None).unwrap().unwrap();
    let rates = scaled(&slow, w.load_conv / 2.4);
    let err = admit(&rates, &base(), &full, None, None).unwrap_err();
    assert!(err.contains("the convolution filter matrix"), "{err}");
    assert!(
        err.ends_with("Use shorter filters or fewer matrix entries."),
        "{err}"
    );
    // Lighter, still over: passes; none: passes.
    let mut sum = base();
    sum.chain.convolution = vec![matrix_item(&dir, &[(0, 0, "a.wav"), (1, 0, "b.wav")])];
    let w_sum = worst_case(&rates, &sum, None).unwrap().unwrap();
    assert!(w_sum.load > RT_BUDGET, "{w_sum:?}");
    admit(&rates, &full, &sum, None, None).unwrap();
    admit(&rates, &full, &base(), None, None).unwrap();
    // Disabling it is a convolution change too, and lighter.
    let mut off = full.clone();
    off.chain.convolution[0].enabled = false;
    admit(&rates, &full, &off, None, None).unwrap();
    // Lighter with another field changed too (a preset that also moves
    // the limiter's ceiling): still passes, as a heavier one is refused.
    let mut sum_ceiling = sum.clone();
    sum_ceiling.chain.limiter.ceiling_dbfs -= 1.0;
    admit(&rates, &full, &sum_ceiling, None, None).unwrap();
    let mut full_ceiling = full.clone();
    full_ceiling.chain.limiter.ceiling_dbfs -= 1.0;
    assert!(admit(&rates, &sum, &full_ceiling, None, None).is_err());
    // A/B off with the matrix on both sides halves the load: passes.
    let mut ab = full.clone();
    ab.ab = Some(audivane_protocol::ipc::AbConfig::new(
        audivane_protocol::ipc::AbB::Patch(serde_json::json!({})),
    ));
    assert!(super::super::config::normalize_config(&mut ab).is_none());
    let w_full = worst_case(&rates, &full, None).unwrap().unwrap();
    let w_ab = worst_case(&rates, &ab, None).unwrap().unwrap();
    assert!(w_ab.load > 1.9 * w_full.load_conv, "{w_ab:?}");
    admit(&rates, &ab, &full, None, None).unwrap();
    assert!(admit(&rates, &full, &ab, None, None).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_heavy_design_is_refused_with_a_plain_message() {
    let rates = slow_machine();
    let mut old = base();
    old.channel_workers = false;
    let mut single = heavy();
    single.channel_workers = false;
    let err = admit(&rates, &old, &single, None, None).unwrap_err();
    assert!(
        err.starts_with("Too heavy for this CPU at 768 kHz from a "),
        "{err}"
    );
    assert!(err.contains("G MAC/s needed"), "{err}");
    assert!(err.contains("% of one core)"), "{err}");
    assert!(
        err.contains("this machine sustains about 1.8 G MAC/s in real time"),
        "{err}"
    );
    // With channel workers (the default) each channel's thread takes
    // half the load and the machine sustains twice as much.
    if lanes(&heavy()) == 2 {
        let w1 = worst_case(&rates, &single, None).unwrap().unwrap();
        let w2 = worst_case(&rates, &heavy(), None).unwrap().unwrap();
        assert!((w2.load - w1.load / 2.0).abs() < 1e-12, "{w1:?} {w2:?}");
        let err = admit(&rates, &base(), &heavy(), None, None).unwrap_err();
        assert!(
            err.contains("% of a core on each channel's thread)"),
            "{err}"
        );
        assert!(err.contains("sustains about 3.6 G MAC/s"), "{err}");
    }
    let old = base();
    assert!(
        err.ends_with("Use fewer taps or a lower output rate."),
        "{err}"
    );
    // A light design passes, and an edit that leaves the upsampler
    // alone passes even when the current one is too heavy.
    let mut light = base();
    light.chain.upsampler = manual(4095, 4);
    admit(&rates, &old, &light, None, None).unwrap();
    let mut eq_edit = heavy();
    eq_edit.chain.eq = None;
    eq_edit.dsp_enabled = true;
    admit(&rates, &heavy(), &eq_edit, None, None).unwrap();
    // DSP off runs nothing.
    let mut off = heavy();
    off.dsp_enabled = false;
    admit(&rates, &old, &off, None, None).unwrap();
}

/// A design to 768 kHz that fits at 48 kHz (x16) and not at 192 kHz
/// (x4: the FFT engine's cost grows with the source rate), with its
/// config over both rates.
fn fits_at_48k_only(rates: &KernelRates) -> (EngineConfig, f64, f64) {
    for taps in (1..=256).map(|k| k << 16) {
        let mut cfg = base();
        cfg.rate.allowed_rates = vec![48_000, 192_000];
        cfg.chain.upsampler = UpsamplerConfig {
            target: RateTarget::MaxRate(768_000),
            ..manual(taps, 16)
        };
        let costs = landing_costs(rates, &cfg, None).unwrap();
        let at = |r| {
            costs
                .iter()
                .find(|(_, w)| w.source_rate == r)
                .unwrap()
                .1
                .load
        };
        let (l48, l192) = (at(48_000), at(192_000));
        if l48 <= RT_BUDGET && l192 > RT_BUDGET {
            return (cfg, l48, l192);
        }
    }
    panic!("no design fits at 48 kHz only");
}

/// `k` `f` times faster (slower below 1).
fn scaled(k: &KernelRates, f: f64) -> KernelRates {
    let t = |v: &[(usize, f64)]| v.iter().map(|&(n, r)| (n, r * f)).collect();
    KernelRates {
        dot: t(&k.dot),
        spectral: t(&k.spectral),
        fft: k.fft.iter().map(|&(n, s)| (n, s / f)).collect(),
        mul_add: k.mul_add * f,
        quantizer: k.quantizer.iter().map(|&(d, r)| (d, r * f)).collect(),
        bridge_profile: k.bridge_profile,
        elapsed: k.elapsed,
    }
}

/// Where a design does not build and Recommended is over budget, a
/// genuinely lighter Recommended plays, checked at that landing; the
/// plan, its row and the price admission and the cost table charge
/// agree on it. At a rational ratio, where the cost follows the grid
/// taps (at integer ratios the FFT polyphase engine costs the same for
/// every length near Recommended's, so Recommended stays).
#[test]
fn a_light_fallback_is_lighter_and_fits() {
    let mut cfg = base();
    cfg.rate.allowed_rates = vec![44_100, 48_000];
    cfg.rate.default_rate = 48_000;
    cfg.chain.upsampler = crate::control::config::tests::equiripple_1279(RateTarget::Rate(48_000));
    let frac = RateRatio::from_rates(44_100, 48_000);
    assert!(crate::control::config::chain_a_builds_at(&cfg, 44_100, frac).is_err());
    let price = |k: &KernelRates, up: &UpsamplerConfig| {
        let mut c = cfg.clone();
        c.chain.upsampler = up.clone();
        landing_cost(k, &c, None, 44_100, frac).unwrap().load
    };
    let all = fallback_upsamplers(&cfg.chain.upsampler);
    let slow = slow_machine();
    let (rec, lightest) = (price(&slow, &all[0].1), price(&slow, &all[3].1));
    assert!(lightest < rec * 0.8, "{rec} {lightest}");
    // Recommended at 110 % of the budget.
    let k = scaled(&slow, rec / (RT_BUDGET * 1.1));
    assert!(price(&k, &all[0].1) > RT_BUDGET);
    let sub = design_substitute(Some(&k), &cfg, None, 44_100, frac).unwrap();
    assert_eq!(sub.action, OverloadAction::LightUpsampler);
    assert_ne!(sub.up, all[0].1);
    let load = sub.load.unwrap();
    assert!(load <= RT_BUDGET, "{load}");
    assert_eq!(load, price(&k, &sub.up));
    let mut c = cfg.clone();
    c.chain.upsampler = sub.up.clone();
    crate::control::config::chain_builds_at(&c, 44_100, frac).unwrap();

    let (plan, rows) = plan_rates(Some(&k), &cfg, None, None, &[]);
    let row = rows.iter().find(|w| w.source_rate == 44_100).unwrap();
    let f = row.fallback.clone().unwrap();
    assert_eq!(
        (f.action, f.cause),
        (OverloadAction::LightUpsampler, RateFallbackCause::Design)
    );
    assert_eq!((f.load, row.load), (load, load));
    assert_eq!(plan.substitute(&cfg, 44_100), Some(&sub.up));
    let costs = landing_costs(&k, &cfg, None).unwrap();
    let (r, w) = costs.iter().find(|(_, w)| w.source_rate == 44_100).unwrap();
    assert_eq!((*r, w.load), (frac, load));
    assert_eq!(
        admission_case(&k, &cfg, None, Some(44_100))
            .unwrap()
            .unwrap()
            .load,
        load
    );
}

#[test]
fn rates_over_budget_fall_back_per_rate() {
    let rates = slow_machine();
    let (cfg, l48, l192) = fits_at_48k_only(&rates);
    let (plan, rows) = plan_rates(Some(&rates), &cfg, None, None, &[]);
    assert_eq!(rows.len(), 2, "{rows:?}");
    let row = |r: u32| rows.iter().find(|w| w.source_rate == r).unwrap();
    assert_eq!(row(48_000).fallback, None);
    assert_eq!(row(48_000).load, l48);
    assert_eq!(row(192_000).output_rate, 768_000);
    assert_eq!(row(192_000).load, l192);
    let f = row(192_000).fallback.clone().unwrap();
    // Recommended fits here, so Recommended it is (not "light").
    assert_eq!(f.action, OverloadAction::Recommended);
    assert_eq!(f.cause, RateFallbackCause::Estimate);
    assert!(f.load <= RT_BUDGET, "{f:?}");
    // The engine builds Recommended at 192 kHz only, at the requested
    // target (so the device lands where it would).
    let up = plan.substitute(&cfg, 192_000).unwrap();
    assert_eq!(up.target, cfg.chain.upsampler.target);
    assert_eq!(
        *up,
        UpsamplerConfig {
            target: cfg.chain.upsampler.target,
            ..super::super::overload::cheapest_upsampler(&cfg.chain.upsampler)
        }
    );
    assert_eq!(plan.substitute(&cfg, 48_000), None);
    assert_eq!(plan.apply(&cfg, 48_000).as_ref(), &cfg);
    // Only for the request it was made for, with DSP on.
    let mut other = cfg.clone();
    other.chain.upsampler = manual(4095, 16);
    assert_eq!(plan.substitute(&other, 192_000), None);
    let mut off = cfg.clone();
    off.dsp_enabled = false;
    assert_eq!(plan.substitute(&off, 192_000), None);

    // The last setting that ran comes first where it fits.
    let good = manual(1 << 16, 16);
    let (plan, rows) = plan_rates(Some(&rates), &cfg, None, Some(&good), &[]);
    let f = rows
        .iter()
        .find(|w| w.source_rate == 192_000)
        .unwrap()
        .fallback
        .clone()
        .unwrap();
    assert_eq!(f.action, OverloadAction::Reverted);
    assert_eq!(
        plan.substitute(&cfg, 192_000),
        Some(&UpsamplerConfig {
            target: cfg.chain.upsampler.target,
            ..good
        })
    );

    // A rate where the request overloaded falls back too.
    let (plan, rows) = plan_rates(Some(&rates), &cfg, None, None, &[48_000]);
    let f = rows
        .iter()
        .find(|w| w.source_rate == 48_000)
        .unwrap()
        .fallback
        .clone()
        .unwrap();
    assert_eq!(f.cause, RateFallbackCause::Overload);
    assert!(plan.substitute(&cfg, 48_000).is_some());

    // A design that fits everywhere: no plan.
    let mut light = cfg.clone();
    light.chain.upsampler.target = RateTarget::MaxRate(768_000);
    light.chain.upsampler = UpsamplerConfig {
        target: RateTarget::MaxRate(768_000),
        ..manual(4095, 16)
    };
    let (plan, rows) = plan_rates(Some(&rates), &light, None, None, &[]);
    assert_eq!(plan, crate::api::RatePlan::default());
    assert!(rows.iter().all(|r| r.fallback.is_none()), "{rows:?}");
    // DSP off: nothing.
    let (_, rows) = plan_rates(Some(&rates), &off, None, None, &[]);
    assert!(rows.is_empty());
}

#[test]
fn a_new_follower_is_checked_at_its_probed_ratio_and_format() {
    use audivane_protocol::SampleFormat;
    use audivane_protocol::ipc::{
        ChannelMode, DeviceCapabilities, FollowerConfig, FormatCapability, OutputChannels,
        RateCapability,
    };

    let mut old = base();
    old.device = "hw:CARD=Master,DEV=0".into();
    old.formats = vec![SampleFormat::S16];
    old.rate.allowed_rates = vec![44_100];
    old.chain.upsampler.target = RateTarget::MaxRateAny(3_072_000);
    let mut follower = FollowerConfig::new("hw:CARD=USB,DEV=0");
    follower.output_channels = Some(OutputChannels([2, 3]));
    let mut next = old.clone();
    next.outputs.followers.push(follower.clone());
    let supported = |rate, format| RateCapability {
        rate,
        formats: vec![FormatCapability {
            format,
            sbits: None,
        }],
    };
    let caps = DeviceCapabilities {
        device: follower.device.clone(),
        modes: vec![
            ChannelMode {
                channels: 2,
                rates: vec![supported(1_536_000, SampleFormat::S16)],
            },
            ChannelMode {
                channels: 4,
                rates: vec![supported(3_072_000, SampleFormat::S24)],
            },
        ],
        ..Default::default()
    };
    let projected = crate::control::follower_chain::config(&next, &follower);
    assert_eq!(
        crate::engine::follower_landings(&projected, Some(&caps)),
        vec![(
            44_100,
            RateRatio::from_rates(44_100, 3_072_000),
            Some(SampleFormat::S24)
        )]
    );
    assert_eq!(
        crate::engine::follower_landings(&projected, None),
        vec![(44_100, RateRatio::integer(64), None)]
    );
    let incomplete = DeviceCapabilities {
        device: follower.device.clone(),
        ..Default::default()
    };
    assert_eq!(
        crate::engine::follower_landings(&projected, Some(&incomplete)),
        vec![(44_100, RateRatio::integer(64), None)]
    );
    let mut rates = slow_machine();
    rates.fft = vec![(2048, 1e-7), (32768, 1e-7)];
    let error = admit_follower(&rates, &old, &next, &follower, Some(&caps)).unwrap_err();
    assert!(error.contains("3072 kHz"), "{error}");
    assert!(admit_follower(&rates, &next, &next, &follower, Some(&caps)).is_ok());
    assert!(next.channel_workers);
    assert_eq!(lanes(&next), 1, "the master retains its conservative price");
    next.channel_workers = false;
    assert_eq!(
        admit_follower(&rates, &old, &next, &follower, Some(&caps)).unwrap_err(),
        error
    );
}

#[test]
fn long_deep_decimation_with_ab_and_a_follower_exceeds_admission() {
    use audivane_protocol::design::{
        ArithmeticPath, Cutoff, FilterDesign, Length, Sampling, Shape, Stepped, Window,
    };
    use audivane_protocol::ipc::{AbConfig, FollowerConfig};

    let mut old = base();
    old.quantum = 512;
    old.rate.allowed_rates = vec![768_000];
    old.rate.default_rate = 768_000;
    let mut cfg = old.clone();
    cfg.outputs
        .followers
        .push(FollowerConfig::new("hw:CARD=USB,DEV=0"));
    let FilterDesign::Kernel(mut kernel) = design::catalogue::recommended() else {
        unreachable!()
    };
    kernel.numerics.path = ArithmeticPath::Fir;
    let mut rates = KernelRates::floor();
    // Keep the synthetic profile fast enough for the recorded pre-review
    // estimate to admit the long design and the first correction to admit
    // the two near-gate cases.
    let scale = 16.0;
    rates.dot.iter_mut().for_each(|(_, r)| *r *= scale);
    rates.spectral.iter_mut().for_each(|(_, r)| *r *= scale);
    rates.fft.iter_mut().for_each(|(_, s)| *s /= scale);
    for (quantum, taps) in [(512, 524_288), (512, 196_608), (256, 393_216)] {
        cfg.quantum = quantum;
        kernel.shape = Shape::WindowedSinc {
            window: Window::Dpss {
                nw: Some(8.0),
                sampling: Sampling::Symmetric,
            },
            length: Length::PerInput(Stepped::Fixed(taps)),
            cutoff: Cutoff::Fraction(Stepped::Fixed(0.95)),
        };
        cfg.chain.upsampler = UpsamplerConfig {
            target: RateTarget::Rate(44_100),
            design: Some(audivane_protocol::StoredDesign::new(FilterDesign::Kernel(
                kernel.clone(),
            ))),
            preset: None,
        };
        cfg.ab = Some(AbConfig::chain(cfg.chain.clone()));
        let error = admit(&rates, &old, &cfg, None, Some(768_000)).unwrap_err();
        assert!(error.contains("Too heavy"), "{error}");
    }
    cfg.quantum = 512;
    cfg.chain.upsampler = super::cost::fallback_upsamplers(&cfg.chain.upsampler)[0]
        .1
        .clone();
    cfg.ab = Some(AbConfig::chain(cfg.chain.clone()));
    assert!(admit(&rates, &old, &cfg, None, Some(768_000)).is_ok());
}
