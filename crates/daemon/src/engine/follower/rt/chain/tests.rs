use super::*;
use crate::engine::follower::{
    ChainSwapHost, FollowerControls, FollowerParams, FollowerStatus, chain_swaps,
};
use crate::engine::processor::tests::pp_swap::{
    CHANNELS, PERIOD, RATE, SWAP_BLOCK, chain, check_transition,
};
use crate::engine::tee::TeeHost;
use audivane_protocol::{RateRatio, ipc::EngineConfig};
use std::sync::Arc;

fn test_follower(chain: ActiveChain, graph_rate: u32) -> (FollowerRt, ChainSwapHost) {
    use crate::engine::follower::FollowerParams;
    let (mut tee, _rt) = TeeHost::pair(2);
    let key = "hw:CARD=USB,DEV=0";
    tee.add_follower(key, &EngineConfig::default()).unwrap();
    let reader = tee.slots_mut().get_mut(key).unwrap().reader.take().unwrap();
    let ratio = chain.ratio();
    let period = ratio.frames_out(0, 512);
    let mut rt = FollowerRt::new(
        FollowerParams {
            graph_rate,
            channels: 2,
            device_rate: ratio.output_rate(graph_rate).unwrap(),
            period,
            buffer: 3 * period,
            ratio,
        },
        reader,
        tee.shared().clone(),
        chain,
        Arc::new(FollowerStatus::default()),
        Arc::new(FollowerControls::new(0.0, 0.0)),
    )
    .unwrap();
    let (host, swaps) = chain_swaps();
    rt.set_swaps(Some(swaps));
    (rt, host)
}

fn worker_chain(target: audivane_protocol::RateTarget, preamp_db: f64) -> ActiveChain {
    use audivane_dsp_core::chain::{Chain, ChainSpec};
    use audivane_dsp_core::upsampling::resample::ManualConfig;
    use audivane_protocol::{ChainConfig, DitherKind, EqProfile, OutputConfig, RateTarget};
    ActiveChain::Single(Box::new(Chain::with_seed(
        ChainSpec {
            config: ChainConfig {
                eq: Some(EqProfile {
                    preamp_db,
                    ..Default::default()
                }),
                upsampler: if target == RateTarget::Off {
                    Default::default()
                } else {
                    ManualConfig {
                        target,
                        taps: if target == RateTarget::Ratio(64) {
                            160_000
                        } else {
                            4096
                        },
                        ..Default::default()
                    }
                    .into_upsampler_config()
                    .unwrap()
                },
                output: OutputConfig {
                    bits: 24,
                    dither: DitherKind::Shaped,
                },
                ..ChainConfig::neutral()
            },
            sample_rate: 44_100,
            channels: 2,
            max_block: 512,
            irs: None,
        },
        0x8abf,
    )))
}

fn pool() -> Arc<audivane_dsp_core::chain::workers::LanePool> {
    use std::time::Duration;
    let pool = audivane_dsp_core::chain::workers::LanePool::spawn(1, |_| ()).unwrap();
    assert!(pool.wait_started(Duration::from_secs(2)));
    pool.set_min_wait(Duration::from_secs(2));
    pool
}

/// [`pool`] whose worker a test can hold between jobs
/// ([`crate::engine::worker_gate`]): late lanes without timed sleeps.
fn gated_pool() -> (
    Arc<audivane_dsp_core::chain::workers::LanePool>,
    Arc<std::sync::atomic::AtomicBool>,
    std::sync::mpsc::Sender<()>,
) {
    let (pool, armed, release) = crate::engine::worker_gate::pausable_pool();
    pool.set_min_wait(std::time::Duration::from_secs(2));
    (pool, armed, release)
}

fn attach(chain: &mut ActiveChain, pool: &Arc<audivane_dsp_core::chain::workers::LanePool>) {
    let ActiveChain::Single(chain) = chain else {
        panic!("single follower chain")
    };
    assert!(
        chain.attach_follower_workers(pool, &Arc::new(std::sync::atomic::AtomicBool::new(true)))
    );
}

fn render_block(rt: &mut FollowerRt, n: usize, deadline: Option<Instant>) -> usize {
    rt.begin_render_period(
        deadline.or_else(|| Some(Instant::now() + std::time::Duration::from_secs(2))),
        true,
    );
    render_chunk(rt, n)
}

fn render_chunk(rt: &mut FollowerRt, n: usize) -> usize {
    let start = rt.chain_in as usize;
    for (ch, input) in rt.stage_out.iter_mut().enumerate() {
        for (i, sample) in input[..n].iter_mut().enumerate() {
            *sample = 0.3 * ((i + start) as f64 * (0.031 + ch as f64 * 0.021)).sin();
        }
    }
    rt.chain_out(n, Some(start as i128 * FRAME));
    rt.fifo_frames
}

#[test]
fn follower_idle_fade_clears_the_recursive_eq_and_pad_before_resuming() {
    use audivane_dsp_core::chain::{Chain, ChainSpec};
    use audivane_protocol::{Band, ChainConfig, DitherKind, EqProfile, FilterType, OutputConfig};

    let chain = ActiveChain::Single(Box::new(Chain::new(ChainSpec {
        config: ChainConfig {
            eq: Some(EqProfile {
                bands: vec![Band {
                    kind: FilterType::LowPass,
                    freq_hz: 30.0,
                    gain_db: 0.0,
                    q: 16.0,
                    enabled: true,
                }],
                ..Default::default()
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
    })));
    let (mut rt, _host) = test_follower(chain, 48_000);
    rt.pad.jump(9);
    for samples in &mut rt.stage_out {
        samples[..512].fill(0.5);
    }
    rt.chain_out(512, None);
    assert!(rt.pending(512).iter().any(|&sample| sample != 0));
    rt.advance(512);

    rt.controls.set_keep_dac_awake(true);
    for _ in 0..8 {
        rt.fill(512);
        rt.advance(512);
    }
    assert!(rt.idle_tail_end.is_some_and(|end| rt.rendered >= end));
    rt.master_valid = true;
    rt.fill(512);
    assert!(rt.pending(512).iter().all(|&sample| sample == 0));
}

#[test]
fn follower_worker_preserves_pcm_and_phase_across_a_live_edit() {
    use audivane_protocol::RateTarget;

    for target in [RateTarget::Ratio(64), RateTarget::Rate(96_000)] {
        let pool = pool();
        let initial = || worker_chain(target, -1.0);
        let mut split = initial();
        attach(&mut split, &pool);
        let (mut multi, mut multi_host) = test_follower(split, 44_100);
        let (mut single, mut single_host) = test_follower(initial(), 44_100);
        let mut audible = false;
        for block in 0..84 {
            if block == 56 {
                let next = worker_chain(target, -3.0);
                let mut split_next = worker_chain(target, -3.0);
                attach(&mut split_next, &pool);
                single_host.offer(next, PlaybackIdentity::default());
                multi_host.offer(split_next, PlaybackIdentity::default());
            }
            let frames = [229, 512, 113][block % 3];
            let n = render_block(&mut multi, frames, None);
            assert_eq!(n, render_block(&mut single, frames, None));
            assert_eq!(
                multi.pending(n),
                single.pending(n),
                "target {target:?}, block {block}"
            );
            assert_eq!(multi.chain.input_pos(), single.chain.input_pos());
            audible |= single.pending(n).iter().any(|v| v.abs() > 1 << 20);
            single.advance(n);
            multi.advance(n);
            single_host.reap();
            multi_host.reap();
        }
        assert!(audible);
        assert_eq!(multi.swaps_done, 1);
        assert_eq!(pool.stats().inline_runs.load(Ordering::Relaxed), 0);
        assert_eq!(pool.stats().late_blocks.load(Ordering::Relaxed), 0);
    }
}

#[test]
fn follower_misses_do_not_advance_warmup_or_drop_the_playing_chain() {
    use audivane_protocol::RateTarget;
    use std::time::Duration;

    let pool = pool();
    let playing = || worker_chain(RateTarget::Rate(96_000), -1.0);
    let (mut active, mut swaps) = test_follower(playing(), 44_100);
    let (mut reference, _swaps) = test_follower(playing(), 44_100);
    let mut incoming = worker_chain(RateTarget::Rate(96_000), -3.0);
    attach(&mut incoming, &pool);
    swaps.offer(incoming, PlaybackIdentity::default());
    let n = render_block(&mut active, 229, None);
    render_block(&mut reference, 229, None);
    assert!(matches!(active.swap, Swap::Warming { .. }));
    active.advance(n);
    reference.advance(n);

    let n = render_block(
        &mut active,
        113,
        Some(Instant::now() - Duration::from_millis(1)),
    );
    render_block(&mut reference, 113, None);
    assert!(active.render_missed);
    assert_eq!(active.pending(n), reference.pending(n));
    assert_eq!(active.chain.input_pos(), reference.chain.input_pos());
    assert!(matches!(active.swap, Swap::Warming { warmed: 0, .. }));
    assert!(swaps.retired.pop().is_err());
    assert_eq!(active.swaps_done, 0);
}

#[test]
fn follower_warmup_rejects_a_panicked_lane_without_interrupting_pcm() {
    use audivane_protocol::RateTarget;

    let pool = pool();
    let playing = || worker_chain(RateTarget::Rate(96_000), -1.0);
    let (mut active, mut swaps) = test_follower(playing(), 44_100);
    let (mut reference, _swaps) = test_follower(playing(), 44_100);
    let old_identity = PlaybackIdentity { open: 1, config: 2 };
    let next_identity = PlaybackIdentity {
        config: 3,
        ..old_identity
    };
    active.set_playback_identity(old_identity);
    active
        .status
        .config_generation
        .store(next_identity.config, Ordering::Release);
    let mut incoming = worker_chain(RateTarget::Rate(96_000), -3.0);
    attach(&mut incoming, &pool);
    swaps.offer(incoming, next_identity);
    let n = render_block(&mut active, 229, None);
    assert_eq!(n, render_block(&mut reference, 229, None));
    assert!(matches!(active.swap, Swap::Warming { .. }));
    active.advance(n);
    reference.advance(n);

    pool.panic_next(0);
    let n = render_block(&mut active, 113, None);
    assert_eq!(n, render_block(&mut reference, 113, None));
    assert_eq!(active.pending(n), reference.pending(n));
    assert!(active.render_missed);
    assert!(matches!(active.swap, Swap::Idle));
    assert_eq!(active.status.playing(), old_identity);
    assert!(active.status.rejected(next_identity));
    assert!(swaps.retired.pop().unwrap().follower_worker_poisoned());
}

#[test]
fn follower_crossfade_keeps_blending_when_the_playing_block_finishes_late() {
    use audivane_protocol::RateTarget;
    use std::time::Duration;

    let pool = pool();
    let playing = || worker_chain(RateTarget::Rate(96_000), -1.0);
    let mut outgoing = playing();
    attach(&mut outgoing, &pool);
    let (mut late, mut late_swaps) = test_follower(outgoing, 44_100);
    let (mut on_time, mut on_time_swaps) = test_follower(playing(), 44_100);
    for swaps in [&mut late_swaps, &mut on_time_swaps] {
        swaps.offer(
            worker_chain(RateTarget::Rate(96_000), -10.0),
            PlaybackIdentity::default(),
        );
    }
    for _ in 0..40 {
        let n = render_block(&mut late, 113, None);
        assert_eq!(n, render_block(&mut on_time, 113, None));
        assert_eq!(late.pending(n), on_time.pending(n));
        late.advance(n);
        on_time.advance(n);
        if matches!(late.swap, Swap::Crossfade { .. }) {
            break;
        }
    }
    assert!(matches!(late.swap, Swap::Crossfade { .. }));
    assert!(matches!(on_time.swap, Swap::Crossfade { .. }));

    // Enter the blend with a complete playing block and an expired
    // period. Keep the outgoing worker available to catch any dispatch.
    late.begin_render_period(Some(Instant::now() + Duration::from_secs(2)), true);
    late.period_deadline = Some(Instant::now() - Duration::from_millis(1));
    pool.panic_next(0);
    let n = render_chunk(&mut late, 113);
    assert_eq!(n, render_block(&mut on_time, 113, None));
    assert!(matches!(late.swap, Swap::Crossfade { pos, .. } if pos == n));
    assert_eq!(late.pending(n), on_time.pending(n));
    assert!(late.render_missed);
    assert!(late_swaps.retired.is_empty());
    assert_eq!(pool.stats().panics.load(Ordering::Relaxed), 0);
}

#[test]
fn follower_crossfade_keeps_the_incoming_gain_curve_when_the_old_lane_panics() {
    use audivane_protocol::RateTarget;

    let pool = pool();
    let playing = || worker_chain(RateTarget::Rate(96_000), -1.0);
    let mut outgoing = playing();
    attach(&mut outgoing, &pool);
    let (mut active, mut swaps) = test_follower(outgoing, 44_100);
    let (mut reference, mut reference_swaps) = test_follower(playing(), 44_100);
    for swaps in [&mut swaps, &mut reference_swaps] {
        swaps.offer(
            worker_chain(RateTarget::Rate(96_000), -10.0),
            PlaybackIdentity::default(),
        );
    }
    for _ in 0..40 {
        let n = render_block(&mut active, 113, None);
        assert_eq!(n, render_block(&mut reference, 113, None));
        assert_eq!(active.pending(n), reference.pending(n));
        active.advance(n);
        reference.advance(n);
        if matches!(active.swap, Swap::Crossfade { pos, .. } if pos > 0) {
            break;
        }
    }
    let Swap::Crossfade { mut pos, len, .. } = active.swap else {
        panic!("the crossfade did not start");
    };
    assert!(pos > 0 && pos < len);
    assert!(matches!(reference.swap, Swap::Crossfade { .. }));
    // Read the same incoming signal at unity from the reference.
    reference.swap = Swap::Idle;
    pool.panic_next(0);
    while pos < len {
        let n = render_block(&mut active, 113, None);
        assert!(n > 0);
        assert_eq!(n, render_block(&mut reference, 113, None));
        assert!(reference.pending(n).iter().any(|&x| x != 0));
        for (i, (&actual, &unscaled)) in active
            .pending(n)
            .iter()
            .zip(reference.pending(n))
            .enumerate()
        {
            let w = rise(pos + i / active.p.channels, len);
            assert_eq!(actual, (f64::from(unscaled) * w).round() as i32);
        }
        active.advance(n);
        reference.advance(n);
        pos += n;
    }
    assert!(matches!(active.swap, Swap::Idle));
    assert!(swaps.retired.pop().unwrap().follower_worker_poisoned());
}

#[test]
fn follower_crossfade_panic_restores_the_playing_chain_and_identity() {
    test_crossfade_rollback(false);
}

#[test]
fn follower_crossfade_timeout_recovers_inline_before_the_lane_returns() {
    test_crossfade_rollback(true);
}

fn test_crossfade_rollback(timeout: bool) {
    use crate::engine::worker_gate::worker_fence;
    use audivane_protocol::RateTarget;
    use std::time::Duration;

    let (pool, armed, release) = gated_pool();
    let playing = || worker_chain(RateTarget::Rate(96_000), -1.0);
    let (mut active, mut swaps) = test_follower(playing(), 44_100);
    let (mut reference, _swaps) = test_follower(playing(), 44_100);
    let old_identity = PlaybackIdentity { open: 3, config: 1 };
    let next_identity = PlaybackIdentity {
        config: 2,
        ..old_identity
    };
    active.set_playback_identity(old_identity);
    active
        .status
        .config_generation
        .store(next_identity.config, Ordering::Release);
    let mut incoming = worker_chain(RateTarget::Rate(96_000), -10.0);
    attach(&mut incoming, &pool);
    swaps.offer(incoming, next_identity);
    for _ in 0..40 {
        let n = render_block(&mut active, 229, None);
        assert_eq!(n, render_block(&mut reference, 229, None));
        active.advance(n);
        reference.advance(n);
        if matches!(active.swap, Swap::Crossfade { .. }) {
            break;
        }
    }
    assert!(matches!(active.swap, Swap::Crossfade { .. }));

    let deadline = if timeout {
        // Held through all three blocks: the lane stays out until the
        // release at the end.
        worker_fence(&pool, 0, Some(Arc::clone(&armed)));
        Some(Instant::now() + Duration::from_millis(50))
    } else {
        pool.panic_next(0);
        None
    };
    for deadline in [deadline, None, None] {
        let n = render_block(&mut active, 229, deadline);
        assert_eq!(n, render_block(&mut reference, 229, None));
        assert_eq!(active.pending(n), reference.pending(n));
        assert!(active.pending(n).iter().any(|&v| v != 0));
        assert_eq!(active.identity, old_identity);
        active.advance(n);
        reference.advance(n);
    }
    assert!(matches!(active.swap, Swap::Idle));
    assert_eq!(active.swaps_done, 0);
    assert_eq!(active.status.playing(), old_identity);
    assert!(active.status.rejected(next_identity));
    let failed = swaps.retired.pop().unwrap();
    if timeout {
        assert!(failed.follower_worker_pending());
        drop(release);
        return;
    }
    assert!(failed.follower_worker_poisoned());
    active.master_valid = true;
    assert!(active.timed_chain().is_some());

    // The route was posted before control saw the rejection.
    use crate::engine::measure::{ArmGuard, MeasureDevice, MeasureJob, Revision};
    let revision = Arc::new(Revision::default());
    let job = Arc::new(MeasureJob::new(
        MeasureChain::Active,
        true,
        0.0,
        0,
        44_100,
        vec![MeasureDevice::new(
            Some("hw:CARD=USB,DEV=0".into()),
            44_100,
            96_000,
            vec![],
            0,
        )],
    ));
    job.arm_guard
        .set(ArmGuard {
            epoch: revision.epoch(),
            revision,
            pending_main_swap: Arc::default(),
            calibration: true,
        })
        .unwrap();
    active
        .controls
        .measure_slot()
        .post(Some((Arc::clone(&job), 0)));
    active.measure.poll();
    active.check_measurement_chain();
    assert!(job.s0().is_none());
    assert_eq!(job.any_fault(), MeasureFault::Precondition);
}

#[test]
fn follower_swap_prices_harmonics_and_recent_render_load() {
    use audivane_protocol::{ChainConfig, harmonics_system};
    let rate = 48_000;
    let harmonics = harmonics_system("set_amp_cathode_bias")
        .unwrap()
        .to_config();
    // Most of the 512-frame period, as if a probe measured it.
    crate::control::cpu_budget::seed_harmonics_price(&harmonics, 6_000.0);
    let cfg = EngineConfig {
        dsp_enabled: true,
        channel_workers: false,
        chain: ChainConfig {
            harmonics: Some(harmonics),
            ..ChainConfig::neutral()
        },
        ..Default::default()
    };
    let build = |cfg: &EngineConfig| {
        let mut ir = crate::engine::ir::IrCache::new();
        // Price this follower's negotiated 512-frame period.
        let mut chain = crate::engine::chain_build::build_unpriced_follower_chain(
            cfg,
            &mut ir,
            rate,
            RateRatio::ONE,
        )
        .ok()
        .unwrap();
        let callbacks = chain.upsampler_callbacks();
        let rates = audivane_dsp_core::upsampling::cpu_bench::KernelRates::floor();
        let worst = crate::control::cpu_budget::follower_landing_cost(
            &rates,
            cfg,
            rate,
            RateRatio::ONE,
            Some(&callbacks),
            Some(512),
        )
        .unwrap();
        crate::engine::chain_build::set_callback_estimate(
            &mut chain,
            cfg,
            rate,
            RateRatio::ONE,
            Some(512),
            &worst,
            true,
        );
        chain
    };
    for recent in [0.0, 0.93] {
        let mut old = cfg.clone();
        if recent > 0.0 {
            old.chain.harmonics = None;
        }
        let mut edit = old.clone();
        edit.chain.eq = Some(audivane_protocol::EqProfile {
            preamp_db: -1.0,
            ..Default::default()
        });
        let (mut rt, mut swaps) = test_follower(build(&old), rate);
        rt.recent_render_load = recent;
        let next = build(&edit);
        let combined = rt.chain.combined_swap_load(&next, recent);
        assert!(
            combined.is_finite() && combined > 0.9,
            "combined {combined}"
        );
        swaps.offer(next, PlaybackIdentity::default());
        let n = render_block(&mut rt, 8, None);
        assert!(n > 0);
        assert!(matches!(rt.swap, Swap::SerialFadeOut { .. }));
    }
}

#[test]
fn follower_serial_boundary_leaves_binaural_history_to_warm_when_measured_load_is_high() {
    use audivane_dsp_core::chain::{Chain, ChainSpec};
    use audivane_dsp_core::stereo::binaural::{BinauralPosition, BinauralSet};
    use audivane_protocol::{ChainConfig, CrossfeedConfig, CrossfeedMode, EqProfile};

    let rate = 48_000;
    let position = |azimuth_deg| BinauralPosition {
        azimuth_deg,
        elevation_deg: 0.0,
        requested_azimuth_deg: azimuth_deg,
        requested_elevation_deg: 0.0,
        distance_deg: 0.0,
        distance_m: 1.4,
    };
    let responses = BinauralSet {
        irs: [0.5, 0.1, 0.1, 0.5].map(|gain| {
            let mut ir = vec![0.0; 8192];
            ir[0] = gain;
            ir[8191] = 0.01;
            ir
        }),
        sample_rate: rate,
        left: position(30.0),
        right: position(-30.0),
        source: "fixture".into(),
        note: None,
    };
    let build = |preamp_db| {
        let chain = Chain::try_new_with_binaural(
            ChainSpec {
                config: ChainConfig {
                    crossfeed: Some(CrossfeedConfig {
                        enabled: true,
                        mode: CrossfeedMode::Binaural,
                        ..Default::default()
                    }),
                    eq: Some(EqProfile {
                        preamp_db,
                        ..Default::default()
                    }),
                    ..ChainConfig::neutral()
                },
                sample_rate: rate,
                channels: 2,
                max_block: 512,
                irs: None,
            },
            Some(responses.clone()),
        )
        .unwrap();
        assert!(chain.conv_state_bytes() > 0);
        assert!(chain.conv_state_bytes() < handover_budget(512, rate, 0.2));
        let mut chain = ActiveChain::Single(Box::new(chain));
        chain.set_swap_load(0.1);
        chain
    };
    for (recent, tail_stays_muted) in [(0.1, false), (0.93, true)] {
        let (mut rt, _) = test_follower(build(0.0), rate);
        rt.recent_render_load = recent;
        let next = build(-1.0);
        let check_frames = next.cold_warm_frames(1) + 32;
        assert!(next.conv_ring_frames() > 33);
        rt.swap = Swap::SerialFadeOut {
            next,
            fade: OutFade::new(8, 1.0),
            waiting_since: None,
        };
        render_block(&mut rt, 8, None);
        assert_eq!(rt.swaps_done, 1);
        let Swap::SerialFadeIn(mut fade) = std::mem::replace(&mut rt.swap, Swap::Idle) else {
            panic!("the edit should reach the serial fade-in");
        };

        let mut output = vec![1_000_000; check_frames * 2];
        fade.apply(&mut rt.chain, &mut output, 2);
        assert_eq!(output.iter().all(|&sample| sample == 0), tail_stays_muted);
    }
}

#[test]
fn follower_steady_load_ignores_a_period_that_finishes_a_swap() {
    use audivane_protocol::RateTarget;
    use std::time::Duration;

    let (mut rt, _) = test_follower(worker_chain(RateTarget::Off, -1.0), 44_100);
    rt.master_valid = true;
    rt.recent_render_load = 0.6;
    rt.swap = Swap::FadeIn { pos: 4, len: 8 };

    let mut before = rt.start_period_timing().unwrap();
    before.start -= Duration::from_millis(10);
    let n = render_block(&mut rt, 8, None);
    assert!(matches!(rt.swap, Swap::Idle));
    rt.finish_period_timing(Some(before));
    assert_eq!(rt.recent_render_load, 0.6);
    rt.advance(n);

    let mut before = rt.start_period_timing().unwrap();
    before.start -= Duration::from_millis(10);
    render_block(&mut rt, 8, None);
    rt.finish_period_timing(Some(before));
    assert!(rt.recent_render_load > 0.6);
}

#[test]
fn follower_repeated_warmup_misses_land_the_edit_via_serial_fade() {
    use audivane_protocol::RateTarget;
    use std::time::Duration;

    let pool = pool();
    let playing = worker_chain(RateTarget::Rate(96_000), -1.0);
    let (mut active, mut swaps) = test_follower(playing, 44_100);
    let mut incoming = worker_chain(RateTarget::Rate(96_000), -3.0);
    attach(&mut incoming, &pool);
    swaps.offer(incoming, PlaybackIdentity::default());
    let n = render_block(&mut active, 512, None);
    active.advance(n);
    for _ in 0..2 {
        // The inline playing side succeeds. The incoming side reaches
        // the tail of the two-render period without any time left.
        let expired = Instant::now() - Duration::from_millis(1);
        let n = render_block(&mut active, 512, Some(expired));
        assert!(active.render_missed);
        assert!(active.pending(n).iter().any(|&v| v != 0));
        active.advance(n);
    }
    assert!(matches!(active.swap, Swap::SerialFadeOut { .. }));
    for _ in 0..40 {
        let n = render_block(&mut active, 512, None);
        assert!(!active.render_missed, "either chain fits on its own");
        active.advance(n);
        if matches!(active.swap, Swap::Idle) {
            break;
        }
    }
    assert_eq!(active.swaps_done, 1);
    assert!(matches!(active.swap, Swap::Idle));
}

#[test]
fn follower_split_period_retries_warmup_only_after_a_fresh_deadline() {
    use audivane_protocol::RateTarget;
    use std::time::Duration;

    let pool = pool();
    let (mut rt, mut swaps) = test_follower(worker_chain(RateTarget::Rate(96_000), -1.0), 44_100);
    let mut incoming = worker_chain(RateTarget::Rate(96_000), -3.0);
    attach(&mut incoming, &pool);
    swaps.offer(incoming, PlaybackIdentity::default());
    let n = render_block(&mut rt, 229, None);
    rt.advance(n);

    let expired = Some(Instant::now() - Duration::from_millis(1));
    rt.begin_render_period(expired, true);
    for _ in 0..2 {
        let n = render_chunk(&mut rt, 113);
        rt.advance(n);
    }
    assert!(rt.render_missed);
    assert!(matches!(
        rt.swap,
        Swap::Warming { warmed: 0, first_missed_period: Some(period), .. }
            if period == rt.render_period
    ));
    let n = render_block(&mut rt, 113, None);
    rt.advance(n);
    assert!(matches!(rt.swap, Swap::Warming { warmed: 1.., .. }));
    let n = render_block(&mut rt, 113, expired);
    rt.advance(n);
    assert!(matches!(rt.swap, Swap::SerialFadeOut { .. }));
}

#[test]
fn follower_serial_handover_keeps_the_old_chain_if_the_pending_lane_panics() {
    use crate::engine::worker_gate::worker_fence;
    use audivane_protocol::RateTarget;
    use std::time::Duration;

    let (pool, armed, release) = gated_pool();
    let (mut rt, mut swaps) = test_follower(worker_chain(RateTarget::Rate(96_000), -1.0), 44_100);
    let old_identity = PlaybackIdentity { open: 1, config: 2 };
    let next_identity = PlaybackIdentity {
        config: 3,
        ..old_identity
    };
    rt.set_playback_identity(old_identity);
    rt.status
        .config_generation
        .store(next_identity.config, Ordering::Release);
    let mut next = worker_chain(RateTarget::Rate(96_000), -3.0);
    attach(&mut next, &pool);
    swaps.offer(next, next_identity);
    let n = render_block(&mut rt, 512, None);
    rt.advance(n);

    // Held until released below; the held job then panics.
    worker_fence(&pool, 0, Some(armed));
    pool.panic_next(0);
    let n = render_block(
        &mut rt,
        512,
        Some(Instant::now() + Duration::from_millis(20)),
    );
    rt.advance(n);
    let n = render_block(
        &mut rt,
        512,
        Some(Instant::now() - Duration::from_millis(1)),
    );
    rt.advance(n);
    assert!(matches!(rt.swap, Swap::SerialFadeOut { .. }));

    let n = render_block(&mut rt, 512, None);
    rt.advance(n);
    assert_eq!(
        rt.identity, old_identity,
        "an outstanding lane must not be installed"
    );
    assert!(matches!(&rt.swap, Swap::SerialFadeOut { next, .. } if next.follower_worker_pending()));
    drop(release);
    // The panicked job, queued ahead of the fence, is back.
    worker_fence(&pool, 0, None);
    assert!(
        !matches!(&rt.swap, Swap::SerialFadeOut { next, .. } if next.follower_worker_pending())
    );
    let n = render_block(&mut rt, 512, None);
    assert!(rt.pending(n).iter().any(|&sample| sample != 0));
    assert_eq!(rt.identity, old_identity);
    assert_eq!(rt.swaps_done, 0);
    assert!(rt.status.rejected(next_identity));
    assert!(swaps.retired.pop().unwrap().follower_worker_poisoned());
}

#[test]
fn follower_rejects_stuck_serial_handover_and_lands_newer_offer() {
    use audivane_dsp_core::chain::workers::{LanePool, WorkerHook};
    use audivane_protocol::RateTarget;
    use std::sync::mpsc;
    use std::time::Duration;

    struct HoldFirstJob(Option<mpsc::Receiver<()>>);

    impl WorkerHook for HoldFirstJob {
        fn between_jobs(&mut self) {
            if let Some(release) = self.0.take() {
                let _ = release.recv_timeout(Duration::from_secs(5));
            }
        }
    }

    let (release, held) = mpsc::channel();
    let held = std::sync::Mutex::new(Some(held));
    let pool = LanePool::spawn(1, move |_| HoldFirstJob(held.lock().unwrap().take())).unwrap();
    assert!(pool.wait_started(Duration::from_secs(2)));

    let mut playing = worker_chain(RateTarget::Rate(96_000), -1.0);
    let ActiveChain::Single(c) = &mut playing else {
        unreachable!();
    };
    let playing_assigned = Arc::new(std::sync::atomic::AtomicBool::new(false));
    assert!(c.attach_follower_workers(&pool, &playing_assigned));
    let (mut rt, mut swaps) = test_follower(playing, 44_100);
    let old = PlaybackIdentity { open: 1, config: 2 };
    let stuck = PlaybackIdentity { config: 3, ..old };
    let newest = PlaybackIdentity { config: 4, ..old };
    rt.set_playback_identity(old);
    rt.status
        .config_generation
        .store(stuck.config, Ordering::Release);

    let mut next = worker_chain(RateTarget::Rate(96_000), -3.0);
    attach(&mut next, &pool);
    swaps.offer(next, stuck);
    let n = render_block(&mut rt, 512, None);
    rt.advance(n);
    let n = render_block(
        &mut rt,
        512,
        Some(Instant::now() + Duration::from_millis(50)),
    );
    assert!(matches!(&rt.swap, Swap::Warming { next, .. }
        if next.follower_worker_pending()));
    assert!(rt.render_missed);
    rt.advance(n);

    // The playing chain can still run both lanes even once it is
    // eligible to dispatch to the same busy worker.
    playing_assigned.store(true, Ordering::Release);
    let n = render_block(&mut rt, 512, None);
    assert!(rt.render_missed);
    assert!(rt.pending(n).iter().any(|&v| v != 0));
    rt.advance(n);
    let Swap::SerialFadeOut { fade, .. } = &mut rt.swap else {
        panic!("two missed periods should select serial handover");
    };
    // Exercise a hold that began at the end of a latency-changing fade.
    *fade = OutFade::new(fade.frames(), 0.0);

    rt.status
        .config_generation
        .store(newest.config, Ordering::Release);
    swaps.offer(worker_chain(RateTarget::Rate(96_000), -6.0), newest);
    for _ in 0..SERIAL_LANE_HOLD_PERIODS {
        let n = render_block(&mut rt, 512, None);
        assert!(matches!(&rt.swap, Swap::SerialFadeOut { next, .. }
            if next.follower_worker_pending()));
        assert!(rt.pending(n).iter().all(|&v| v == 0));
        rt.advance(n);
    }
    let n = render_block(&mut rt, 512, None);
    assert!(rt.pending(n).iter().any(|&v| v != 0));
    assert_eq!(rt.identity, old);
    assert!(rt.status.rejected(stuck));
    rt.advance(n);

    for _ in 0..40 {
        swaps.reap();
        assert!(swaps.retired.is_empty());
        let n = render_block(&mut rt, 512, None);
        rt.advance(n);
        if rt.identity == newest && matches!(rt.swap, Swap::Idle) {
            break;
        }
    }
    assert_eq!(rt.identity, newest);
    assert_eq!(rt.swaps_done, 1);
    swaps.reap();
    assert!(swaps.retired.is_empty());
    assert!(!pool.is_idle(0));
    release.send(()).unwrap();
}

#[test]
fn follower_primes_inline_and_skips_a_demoted_worker_during_playback() {
    use crate::engine::follower::{FollowerPcm, PcmFault, prime_device};
    use crate::engine::workers::FollowerWorker;
    use audivane_protocol::RateTarget;

    #[derive(Default)]
    struct Pcm {
        frames: usize,
        started: bool,
    }
    impl FollowerPcm for Pcm {
        fn status(&mut self) -> Result<(i64, i64), PcmFault> {
            unreachable!()
        }
        fn avail(&mut self) -> Result<usize, PcmFault> {
            unreachable!()
        }
        fn wait(&mut self, _: u32) -> Result<bool, PcmFault> {
            unreachable!()
        }
        fn write(&mut self, samples: &[i32]) -> Result<usize, PcmFault> {
            self.frames += samples.len() / 2;
            Ok(samples.len() / 2)
        }
        fn start(&mut self) -> Result<(), PcmFault> {
            self.started = true;
            Ok(())
        }
        fn needs_restart(&self) -> bool {
            false
        }
    }

    let pool = pool();
    let worker = FollowerWorker::with_test_pool(Arc::clone(&pool));
    let mut chain = worker_chain(RateTarget::Rate(96_000), -1.0);
    let ActiveChain::Single(c) = &mut chain else {
        unreachable!()
    };
    assert!(worker.attach(c));
    let (mut rt, _swaps) = test_follower(chain, 44_100);
    let worker = Arc::new(worker);
    rt.set_worker(Some(Arc::clone(&worker)));
    pool.panic_next(0);
    let mut pcm = Pcm::default();
    prime_device(&mut pcm, &mut rt).unwrap();
    assert!(pcm.started && pcm.frames >= rt.p.buffer);
    assert_eq!(pool.stats().panics.load(Ordering::Relaxed), 0);
    assert!(!rt.chain.follower_worker_pending());
    assert!(!rt.render_missed);
    assert!(!rt.status.worker_can_reopen.load(Ordering::Acquire));

    // The worker was ready during prime but lost priority by the next
    // period. Neither path may hand it a lane.
    worker.set_test_realtime(false);
    rt.fill(rt.p.period);
    assert_eq!(pool.stats().panics.load(Ordering::Relaxed), 0);
    assert!(!rt.render_missed);
}

#[test]
fn follower_worker_deadline_survives_an_in_flight_lane_and_recovers() {
    use crate::engine::worker_gate::worker_fence;
    use audivane_protocol::RateTarget;
    use std::time::Duration;

    let (pool, armed, release) = gated_pool();
    let mut chain = worker_chain(RateTarget::Rate(96_000), -1.0);
    attach(&mut chain, &pool);
    let (mut rt, _swaps) = test_follower(chain, 44_100);
    worker_fence(&pool, 0, Some(armed));
    let deadline = Instant::now() + Duration::from_millis(50);
    let n = render_block(&mut rt, 113, Some(deadline));
    assert!(rt.render_missed);
    assert!(rt.pending(n).iter().all(|&v| v == 0));
    rt.advance(n);

    // Let the worker finish off the audio path, then check recovery
    // starts at the phase the lost block left on its rational grid.
    assert!(rt.chain.follower_worker_pending());
    drop(release);
    worker_fence(&pool, 0, None);
    assert!(!rt.chain.follower_worker_pending());
    let want = rt.chain.output_frames(229);
    pool.panic_next(0);
    let n = render_block(&mut rt, 229, None);
    assert_eq!(n, want);
    assert!(!rt.render_missed);
    assert_eq!(pool.stats().panics.load(Ordering::Relaxed), 0);
    assert_eq!(
        rt.chain.input_pos(),
        (113 + 229) % u64::from(rt.p.ratio.down)
    );
}

#[test]
fn follower_worker_panic_silences_both_channels_and_keeps_the_frame_grid() {
    use audivane_protocol::RateTarget;

    let pool = pool();
    let mut chain = worker_chain(RateTarget::Rate(96_000), -1.0);
    attach(&mut chain, &pool);
    let (mut rt, _swaps) = test_follower(chain, 44_100);
    pool.panic_next(0);
    for frames in [113, 229, 137] {
        let want = rt.chain.output_frames(frames);
        let n = render_block(&mut rt, frames, None);
        assert_eq!(n, want);
        assert!(rt.render_missed);
        assert!(rt.pending(n).iter().all(|&v| v == 0));
        rt.advance(n);
    }
    assert_eq!(
        rt.chain.input_pos(),
        (113 + 229 + 137) % u64::from(rt.p.ratio.down)
    );
    assert_eq!(pool.stats().panics.load(Ordering::Relaxed), 1);
}

#[test]
fn follower_rebuilt_chain_resumes_audio_after_a_worker_panic() {
    use audivane_protocol::RateTarget;

    let pool = pool();
    let mut chain = worker_chain(RateTarget::Off, -1.0);
    attach(&mut chain, &pool);
    let (mut rt, mut host) = test_follower(chain, 44_100);
    let before = {
        let n = render_block(&mut rt, 229, None);
        let out = rt.pending(n).to_vec();
        rt.advance(n);
        out
    };
    assert!(
        before.iter().any(|&v| v != 0),
        "audio before the worker panic"
    );
    pool.panic_next(0);
    let n = render_block(&mut rt, 229, None);
    assert!(
        rt.pending(n).iter().all(|&v| v == 0),
        "a panicked follower lane silences the chain"
    );
    rt.advance(n);
    assert_eq!(pool.stats().panics.load(Ordering::Relaxed), 1);

    let mut rebuilt = worker_chain(RateTarget::Off, -1.0);
    attach(&mut rebuilt, &pool);
    host.offer(rebuilt, PlaybackIdentity::default());
    let mut resumed = false;
    for _ in 0..40 {
        host.reap();
        let n = render_block(&mut rt, 229, None);
        let out = rt.pending(n).to_vec();
        rt.advance(n);
        if out.iter().any(|&v| v != 0) {
            resumed = true;
            break;
        }
    }
    assert!(
        resumed,
        "audio must resume after the rebuilt chain takes over"
    );
    assert_eq!(rt.swaps_done, 1);
}

#[test]
fn enabling_pp_triode_renders_a_single_chain_per_follower_period() {
    check_pp_triode_swap(false);
}

#[test]
fn pp_triode_swap_keeps_the_follower_room_history_over_the_copy_budget() {
    check_pp_triode_swap(true);
}

#[test]
fn follower_auto_same_rate_serial_swap_keeps_room_history() {
    use crate::engine::processor::tests::pp_swap::RENDERED_FRAMES;
    use audivane_dsp_core::chain::{Chain, ChainSpec};
    use audivane_dsp_core::upsampling::resample::ManualConfig;
    use audivane_protocol::{
        ChainConfig, CircuitSolverRate, ConvolutionConfig, RateTarget, harmonics_system,
    };

    for (source, factor) in [(44_100, 4), (48_000, 16)] {
        let ratio = RateRatio::integer(factor);
        let period = PERIOD * factor as usize;
        let output = source * factor;
        let build = |solver_rate| {
            let mut h = harmonics_system("tube_output_stage").unwrap().to_config();
            let circuit = h.active_circuits_mut().next().unwrap();
            circuit.solver_rate = solver_rate;
            let mut ir = vec![0.0; 131_072];
            ir[0] = 0.8;
            ir[131_071] = 0.05;
            ActiveChain::Single(Box::new(Chain::new(ChainSpec {
                config: ChainConfig {
                    harmonics: Some(h),
                    convolution: vec![ConvolutionConfig {
                        enabled: true,
                        ir_path: "synthetic-calibration.wav".into(),
                        gain_db: 0.0,
                        name: None,
                        matrix: None,
                        calibration: true,
                        ir_lead: None,
                    }],
                    upsampler: ManualConfig {
                        target: RateTarget::Ratio(factor),
                        taps: 16_384,
                        ..Default::default()
                    }
                    .into_upsampler_config()
                    .unwrap(),
                    ..ChainConfig::neutral()
                },
                sample_rate: source,
                channels: CHANNELS,
                max_block: PERIOD,
                irs: Some(vec![ir.clone(), ir].into()),
            })))
        };

        let (mut tee, _host) = TeeHost::pair(CHANNELS);
        let key = "hw:CARD=USB,DEV=0";
        tee.add_follower(key, &EngineConfig::default()).unwrap();
        let reader = tee.slots_mut().get_mut(key).unwrap().reader.take().unwrap();
        let status = Arc::new(FollowerStatus::default());
        let mut rt = FollowerRt::new(
            FollowerParams {
                graph_rate: source,
                channels: CHANNELS,
                device_rate: output,
                period,
                buffer: 3 * period,
                ratio,
            },
            reader,
            tee.shared().clone(),
            build(CircuitSolverRate::Auto),
            status.clone(),
            Arc::new(FollowerControls::new(0.0, 0.0)),
        )
        .unwrap();
        status.set_state(crate::engine::follower::FollowerState::Locked);
        rt.master_valid = true;
        status.audible.store(true, Ordering::Relaxed);
        let identity = PlaybackIdentity { open: 2, config: 1 };
        status
            .config_generation
            .store(identity.config, Ordering::Release);
        rt.set_playback_identity(identity);
        let (mut host, swaps) = chain_swaps();
        rt.set_swaps(Some(swaps));
        let initial_latency = rt.chain.latency_out_frames();
        let mut reduced = build(CircuitSolverRate::Reduced);
        let new_latency = reduced.latency_out_frames();
        // Same source and DAC rates can be reopened while the builder
        // is still working. An offer from either old identity must
        // retire even when its shape and timing otherwise fit.
        for stale in [
            PlaybackIdentity {
                open: 1,
                ..identity
            },
            PlaybackIdentity {
                config: 0,
                ..identity
            },
        ] {
            status.record_period_timing(
                stale,
                PeriodTiming {
                    load: 1.0,
                    stages: crate::api::StageLoad {
                        upsampler: 0.1,
                        circuit: 0.8,
                        class_ab: 0.0,
                    },
                    reduced: true,
                },
            );
            status.note_reduced_write(stale);
            assert!(status.take_period_timing(identity).is_none());
            assert!(!status.reduced_written(identity));
            host.offer(reduced, stale);
            assert!(rt.take_chain().is_none());
            reduced = host.retired.pop().unwrap();
        }
        let mut reduced = Some(reduced);
        let mut saw_reduced_timing = false;
        let mut muted_periods = 0;
        for block in 0..80 {
            if block == SWAP_BLOCK {
                host.offer(reduced.take().unwrap(), identity);
            }
            let stable = matches!(rt.swap, Swap::Idle);
            let timing = rt.start_period_timing();
            for channel in &mut rt.stage_out {
                for (i, sample) in channel[..PERIOD].iter_mut().enumerate() {
                    let at = (block * PERIOD + i) as f64 / f64::from(source);
                    *sample = 0.1 * (std::f64::consts::TAU * 1000.0 * at).sin();
                }
            }
            RENDERED_FRAMES.set(Some(0));
            rt.chain_out(PERIOD, Some((block * PERIOD) as i128 * FRAME));
            assert_eq!(RENDERED_FRAMES.replace(None), Some(PERIOD));
            let samples = rt.pending(period);
            assert_eq!(samples.len(), period * CHANNELS);
            if block > SWAP_BLOCK && samples.iter().all(|&x| x == 0) {
                muted_periods += 1;
            }
            let rendered_reduced = rt.finish_period_timing(timing);
            let measured = status.take_period_timing(identity);
            assert!(stable || measured.is_none());
            if rendered_reduced && !saw_reduced_timing {
                // Reproduce a short/restarting PCM write: timing is
                // visible and pressure is recorded, but applying Auto
                // is confirmed only by a full audible write.
                assert!(measured.is_some_and(|m| m.reduced));
                rt.note_pcm_write(rendered_reduced, false);
                assert!(status.take_pcm_miss(identity));
                assert!(!status.reduced_written(identity));
                status.audible.store(false, Ordering::Relaxed);
                saw_reduced_timing = true;
            } else if rendered_reduced && !status.audible.load(Ordering::Relaxed) {
                // Restart acquisition can remain muted while the governor
                // continues to see render timing from the installed chain.
                assert!(measured.is_some_and(|m| m.reduced));
                rt.note_pcm_write(rendered_reduced, true);
                assert!(!status.reduced_written(identity));
                status.audible.store(true, Ordering::Relaxed);
            } else {
                rt.note_pcm_write(rendered_reduced, true);
            }
            rt.advance(period);
        }
        assert_eq!(rt.params().device_rate, output);
        assert_eq!(rt.swaps_done, 1);
        assert!(new_latency > initial_latency && saw_reduced_timing);
        assert!(status.reduced_written(identity));
        assert!(muted_periods <= new_latency.div_ceil(period) + 3);
        assert!(host.retired.pop().is_ok());
    }
}

fn check_pp_triode_swap(room: bool) {
    let (mut host, _tee) = TeeHost::pair(CHANNELS);
    let key = "hw:CARD=USB,DEV=0";
    host.add_follower(key, &EngineConfig::default()).unwrap();
    let reader = host
        .slots_mut()
        .get_mut(key)
        .unwrap()
        .reader
        .take()
        .unwrap();
    let mut rt = FollowerRt::new(
        FollowerParams {
            graph_rate: RATE,
            channels: CHANNELS,
            device_rate: RATE,
            period: PERIOD,
            buffer: 3 * PERIOD,
            ratio: RateRatio::ONE,
        },
        reader,
        host.shared().clone(),
        chain("pp_triode_amp", room, room),
        Arc::new(FollowerStatus::default()),
        Arc::new(FollowerControls::new(0.0, 0.0)),
    )
    .unwrap();
    let (mut host, swaps) = chain_swaps();
    rt.set_swaps(Some(swaps));
    let next = chain("pp_triode_amp_mismatched", room, true);
    let warm = next.latency_out_frames() + 1024;
    let mut incoming = Some(next);
    check_transition("follower", warm, SWAP_BLOCK + 1, |block, input, out| {
        if block == SWAP_BLOCK {
            host.offer(incoming.take().unwrap(), PlaybackIdentity::default());
        }
        for (c, stage) in rt.stage_out.iter_mut().enumerate() {
            for (frame, sample) in stage[..PERIOD].iter_mut().enumerate() {
                *sample = f64::from(input[frame * CHANNELS + c]);
            }
        }
        rt.chain_out(PERIOD, Some((block * PERIOD) as i128 * FRAME));
        out.copy_from_slice(rt.pending(PERIOD));
        rt.advance(PERIOD);
    });
    assert_eq!(rt.swaps_done, 1);
    assert!(matches!(rt.swap, Swap::Idle));
    assert_eq!(
        host.retired.pop().unwrap().needs_serial_circuit_handover(),
        room
    );
    assert!(host.retired.pop().is_err());
}
