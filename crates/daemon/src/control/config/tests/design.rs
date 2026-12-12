use super::super::design_check::design_context;
use super::super::{
    ALLOWED_RATES, buildable_rate_pairs, bypass_buildable_rate_pairs, check_design,
    rational_pipelines, validate,
};
use super::{equiripple_1279, valid};
use audivane_dsp_core::upsampling::design::{self, catalogue};
#[cfg(feature = "qualification")]
use audivane_dsp_core::upsampling::resample::ManualConfig;
#[cfg(feature = "qualification")]
use audivane_protocol::FilterPhase;
use audivane_protocol::ipc::{EngineConfig, RatePolicy};
use audivane_protocol::{RateRatio, RateTarget, UpsamplerConfig};

#[test]
fn bypass_mask_covers_the_native_moves_and_follows_the_mode() {
    let cfg = EngineConfig::default();
    assert_eq!(
        cfg.rate.bypass_resampler,
        audivane_protocol::ipc::BypassResampler::Engine
    );
    let t = std::time::Instant::now();
    let mask = bypass_buildable_rate_pairs(&cfg);
    let first = t.elapsed();
    let t = std::time::Instant::now();
    assert_eq!(bypass_buildable_rate_pairs(&cfg), mask);
    let cached = t.elapsed();
    eprintln!("bypass mask: first {first:?}, cached {cached:?}");
    let mut built = Vec::new();
    let mut refused = Vec::new();
    for &i in ALLOWED_RATES {
        for &o in ALLOWED_RATES {
            if i != o {
                if mask.allows(i, o) {
                    built.push((i, o));
                } else {
                    refused.push((i, o));
                }
            }
        }
    }
    eprintln!("bypass mask refuses {refused:?}");
    // The moves PipeWire makes for DACs without the source's family.
    for (i, o) in [
        (44_100, 48_000),
        (88_200, 96_000),
        (176_400, 192_000),
        (48_000, 44_100),
        (96_000, 48_000),
        (192_000, 96_000),
        (44_100, 88_200),
    ] {
        assert!(mask.allows(i, o), "{i} -> {o}");
    }
    // Never to a rate outside the engine's graph rates.
    assert!(!mask.allows(44_100, 132_300));
    let pipewire = EngineConfig {
        rate: RatePolicy {
            bypass_resampler: audivane_protocol::ipc::BypassResampler::Pipewire,
            ..RatePolicy::default()
        },
        ..EngineConfig::default()
    };
    assert_eq!(
        bypass_buildable_rate_pairs(&pipewire),
        audivane_io_core::lifecycle::RatePairMask::NONE
    );
}

fn at_rates(up: UpsamplerConfig, rates: &[u32]) -> EngineConfig {
    let mut cfg = valid();
    cfg.chain.upsampler = up;
    cfg.rate.allowed_rates = rates.to_vec();
    cfg.rate.default_rate = rates[0];
    cfg
}

/// Acceptance and the design check decide at the landings the ladder
/// picks: under a 768 kHz cap from 44.1 and 48 kHz, the ladder skips the
/// x16 rung the design does not build at and lands both at x8, where it
/// builds. Applied, with nothing falling back.
#[test]
fn a_design_that_builds_at_the_ladders_landings_is_applied() {
    let cfg = at_rates(
        equiripple_1279(RateTarget::MaxRate(768_000)),
        &[44_100, 48_000],
    );
    validate(&cfg).unwrap();
    let check = check_design(
        cfg.chain.upsampler.design.as_ref().unwrap(),
        None,
        None,
        &cfg,
        &cfg.chain.output,
        &audivane_dsp_core::upsampling::cpu_bench::KernelRates::floor(),
        |_| None,
    );
    assert!(check.errors.is_empty(), "{:?}", check.errors);
    assert!(check.advice.is_none(), "{:?}", check.advice);
    let mut landings: Vec<_> = check
        .plans
        .iter()
        .map(|p| (p.source_rate, p.ratio))
        .collect();
    landings.sort_unstable_by_key(|p| p.0);
    assert_eq!(
        landings,
        [
            (44_100, RateRatio::integer(8)),
            (48_000, RateRatio::integer(8))
        ]
    );
    // Where no rung builds (x16 fixed), refused in the same words.
    let x16 = at_rates(equiripple_1279(RateTarget::Ratio(16)), &[44_100, 48_000]);
    let err = validate(&x16).unwrap_err();
    assert!(
        err.starts_with("chain.upsampler.design.length: 1,279 taps is too short"),
        "{err}"
    );
}

#[test]
fn design_preview_runs_once_only_after_acceptance() {
    let cfg = at_rates(equiripple_1279(RateTarget::Ratio(16)), &[44_100, 48_000]);
    let rates = audivane_dsp_core::upsampling::cpu_bench::KernelRates::floor();
    let mut previews = 0;
    let mut check = |target| {
        check_design(
            cfg.chain.upsampler.design.as_ref().unwrap(),
            target,
            None,
            &cfg,
            &cfg.chain.output,
            &rates,
            |up| {
                previews += 1;
                assert_eq!(up.target, RateTarget::Ratio(8));
                Some(vec![(48_000, RateRatio::integer(4))])
            },
        )
    };
    let refused = check(None);
    assert!(!refused.errors.is_empty());
    assert!(refused.advice.is_some());
    let accepted = check(Some(RateTarget::Ratio(8)));
    assert_eq!(previews, 1);
    assert!(accepted.errors.is_empty());
    assert_eq!(accepted.plans.len(), 1);
    assert_eq!(accepted.plans[0].source_rate, 48_000);
    assert_eq!(accepted.plans[0].ratio, RateRatio::integer(4));
}

/// Check the published rate mask against the actual prepare path with and
/// without A/B. The tasks sample every source rate and both pipeline counts.
#[cfg(feature = "qualification")]
#[test]
fn qualification_custom_designs_build_at_their_published_rate_pairs() {
    use audivane_dsp_core::upsampling::design::{Named, prepare};
    let pairs: Vec<_> = published_rate_pairs().collect();
    // The rational prepare jobs share the current test CPU budget.
    use std::sync::atomic::{AtomicUsize, Ordering};
    let customs = mask_customs();
    let n = ALLOWED_RATES.len();
    let tasks: Vec<(usize, u32, bool)> = (0..customs.len())
        .flat_map(|d| {
            [
                (d, ALLOWED_RATES[(2 * d) % n], d % 2 == 0),
                (d, ALLOWED_RATES[(2 * d + 1) % n], d % 2 == 1),
            ]
        })
        .collect();
    let sources: std::collections::HashSet<u32> = tasks.iter().map(|t| t.1).collect();
    assert_eq!(sources.len(), n, "every source rate is sampled");
    let checks: usize = tasks
        .iter()
        .map(|&(_, i, _)| pairs.iter().filter(|p| p.0 == i).count())
        .sum();
    // One job per (task, output rate): a single pair can take most of a
    // second to prepare, so the jobs spread over every core.
    let jobs: Vec<(usize, u32, bool, u32)> = tasks
        .iter()
        .flat_map(|&(d, input, ab)| {
            pairs
                .iter()
                .filter(move |p| p.0 == input)
                .map(move |&(_, output)| (d, input, ab, output))
        })
        .collect();
    let masks: Vec<[_; 2]> = customs
        .iter()
        .map(|up| [false, true].map(|ab| buildable_rate_pairs(up, rational_pipelines(ab))))
        .collect();
    let designs: Vec<_> = customs
        .iter()
        .map(|up| Named::of(up).unwrap().design)
        .collect();
    let threads = std::env::var("AUDIVANE_CPUS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(4, |n| n.get()))
        .clamp(1, jobs.len());
    let (next, built, refused) = (
        AtomicUsize::new(0),
        AtomicUsize::new(0),
        AtomicUsize::new(0),
    );
    let failures = std::sync::Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                while let Some(&(d, i, ab, output)) = jobs.get(next.fetch_add(1, Ordering::Relaxed))
                {
                    if !masks[d][usize::from(ab)].allows(i, output) {
                        refused.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    let pipelines = rational_pipelines(ab);
                    let r = RateRatio::from_rates(i, output);
                    match prepare(&designs[d], &design_context(i, r, pipelines)) {
                        Ok(_) => {
                            built.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(e) => failures.lock().unwrap().push(format!(
                            "{:?} with {pipelines} pipelines: the mask allows \
                                 {i} -> {output}, prepare refuses: {e}",
                            customs[d]
                        )),
                    }
                }
            });
        }
    });
    let failures = failures.into_inner().unwrap();
    assert!(failures.is_empty(), "{failures:#?}");
    let (built, refused) = (built.into_inner(), refused.into_inner());
    assert_eq!(built + refused, checks);
    eprintln!("{built} allowed pairs build, {refused} not allowed");
    assert!(built > 100 && refused > 0, "{built} {refused}");
}

fn published_rate_pairs() -> impl Iterator<Item = (u32, u32)> {
    use audivane_io_core::lifecycle::MASK_OUTPUT_RATES;
    ALLOWED_RATES
        .iter()
        .flat_map(|&i| MASK_OUTPUT_RATES.iter().map(move |&o| (i, o)))
        .filter(|&(i, o)| i != o)
}

#[test]
fn preset_rate_masks_match_feasibility_and_playback_geometry() {
    let pairs: Vec<_> = published_rate_pairs().collect();
    for &p in audivane_protocol::FilterPreset::ALL {
        let up = UpsamplerConfig {
            preset: Some(p.name().to_string()),
            target: RateTarget::MaxRateAny(audivane_protocol::MAX_OUTPUT_RATE),
            ..UpsamplerConfig::default()
        };
        for pipelines in [rational_pipelines(false), rational_pipelines(true)] {
            let mask = buildable_rate_pairs(&up, pipelines);
            for &(input, output) in &pairs {
                let r = RateRatio::from_rates(input, output);
                let ok = audivane_protocol::ratio::rational_geometry(input, r)
                    && design::feasibility(
                        &catalogue::design(p),
                        &design_context(input, r, pipelines),
                    )
                    .is_ok();
                assert_eq!(mask.allows(input, output), ok, "{p:?} {input} -> {output}");
            }
        }
    }
    let recommended = UpsamplerConfig {
        target: RateTarget::MaxRateAny(audivane_protocol::MAX_OUTPUT_RATE),
        preset: Some(catalogue::RECOMMENDED.to_string()),
        design: None,
    };
    let mask = buildable_rate_pairs(&recommended, rational_pipelines(false));
    for (input, output) in [
        (44_100, 1_536_000),
        (44_100, 3_072_000),
        (88_200, 3_072_000),
    ] {
        assert!(mask.allows(input, output));
    }
}

/// Custom designs over the length rules, phases and windows the mask
/// sees, short enough to design at every pair.
#[cfg(feature = "qualification")]
fn mask_customs() -> Vec<UpsamplerConfig> {
    use audivane_protocol::{BandSpec, CutoffMode, TapsUnit, WindowKind};
    let custom = ManualConfig {
        preset: None,
        target: RateTarget::MaxRateAny(audivane_protocol::MAX_OUTPUT_RATE),
        taps: 24,
        taps_unit: TapsUnit::Input,
        kaiser_beta: 10.0,
        cutoff: 0.95,
        ..Default::default()
    };
    let band = BandSpec {
        passband_end: 0.8,
        passband_end_hz: None,
        stopband_start: 1.0,
        attenuation_db: 90.0,
    };
    let to_up = |m: ManualConfig| m.into_upsampler_config().unwrap();
    vec![
        to_up(custom.clone()),
        to_up(ManualConfig {
            taps: 255,
            taps_unit: TapsUnit::Output,
            ..custom.clone()
        }),
        to_up(ManualConfig {
            phase: FilterPhase::Minimum,
            ..custom.clone()
        }),
        to_up(ManualConfig {
            phase: FilterPhase::Intermediate,
            phase_mix: 0.5,
            ..custom.clone()
        }),
        to_up(ManualConfig {
            phase: FilterPhase::Intermediate,
            phase_mix: 1.0,
            ..custom.clone()
        }),
        to_up(ManualConfig {
            cutoff_mode: CutoffMode::NyquistStop,
            ..custom.clone()
        }),
        to_up(ManualConfig {
            cutoff_mode: CutoffMode::Band,
            band,
            ..custom.clone()
        }),
        to_up(ManualConfig {
            window: WindowKind::Tukey,
            cutoff: 1.0,
            ..custom.clone()
        }),
        // Two taps at x2: all zeros, never offered.
        to_up(ManualConfig {
            window: WindowKind::Tukey,
            cutoff: 1.0,
            taps: 2,
            taps_unit: TapsUnit::Output,
            ..custom.clone()
        }),
        to_up(ManualConfig {
            window: WindowKind::Gaussian,
            ..custom.clone()
        }),
    ]
}
