//! Direct playback, DSP toggles, and asynchronous bypass filter design.

use super::harness::{
    BuilderProcHarness, dac, eq_profile, probed, test_cfg, tone_at, tone_peak_44k,
};
use crate::engine::*;

#[test]
fn direct_and_dsp_off_play_bypass_at_x1_only() {
    // The EQ cuts the tone by 6 dB; only DSP on applies it. Direct and
    // DSP off open x1 only and play the samples unchanged; Direct away
    // from x1 (between a sink switch and its x1 reopen) is silent and
    // says so, never a chain.
    let mut on = test_cfg();
    on.chain.upsampler.target = RateTarget::Ratio(2);
    on.chain.eq = Some(eq_profile(0.0, -6.0));
    let mut off = on.clone();
    off.dsp_enabled = false;
    let x2 = RateRatio::integer(2);
    let negotiated = |h: &mut BuilderProcHarness, sink, ratio| {
        h.negotiate(48_000, ratio, sink, SampleFormat::S32)
    };
    let mut h = BuilderProcHarness::new(on.clone());
    negotiated(&mut h, SinkChoice::Dsp, x2);
    let t = tone_at(&mut h, 48_000, SinkChoice::Dsp, x2);
    assert!(!t.silent && !t.repeated);
    assert!((t.peak_db + 12.0).abs() < 0.5, "DSP: {:.2} dBFS", t.peak_db);

    // Still at x2 when the switch to Direct lands: nothing plays.
    let t = tone_at(&mut h, 48_000, SinkChoice::Direct, x2);
    assert!(t.peak_db.is_infinite() && t.silent);
    assert!(h.proc.meters().bypass_muted());
    // Direct's x1 reopen: the samples unchanged, no chain to wait for.
    let chain = negotiated(&mut h, SinkChoice::Direct, RateRatio::ONE);
    assert!(chain.required_chain_seq.is_none());
    let t = tone_at(&mut h, 48_000, SinkChoice::Direct, RateRatio::ONE);
    assert!(!t.silent);
    assert!(
        (t.peak_db + 6.0).abs() < 0.05,
        "Direct: {:.2} dBFS",
        t.peak_db
    );
    assert!(!h.proc.meters().bypass_muted());

    // DSP off on the DSP sink: x1, bypass.
    let mut h = BuilderProcHarness::new(off);
    negotiated(&mut h, SinkChoice::Dsp, RateRatio::ONE);
    let (db, silent) = tone_peak_44k(&mut h, SinkChoice::Dsp, RateRatio::ONE);
    assert!(!silent);
    assert!((db + 6.0).abs() < 0.05, "DSP off: {db:.2} dBFS");
    assert!(!h.mirror.dsp_has_effect.load(Ordering::Acquire));
}

/// The engine leg never touches a native rate: Direct and DSP off at
/// x1 stay an exact copy and wait for no chain, in engine mode.
#[test]
fn native_rates_stay_bit_perfect_with_the_engine_resampler() {
    let mut cfg = test_cfg();
    assert_eq!(cfg.rate.bypass_resampler, BypassResampler::Engine);
    cfg.chain.eq = Some(eq_profile(0.0, -6.0));
    cfg.chain.upsampler.target = RateTarget::Ratio(4);
    let mut off = cfg.clone();
    off.dsp_enabled = false;
    for (c, sink) in [(cfg, SinkChoice::Direct), (off, SinkChoice::Dsp)] {
        let mut h = BuilderProcHarness::new(c);
        let chain = h.negotiate(44_100, RateRatio::ONE, sink, SampleFormat::S32);
        // Direct waits for no chain (DSP off gates its x1 bypass chain).
        if sink == SinkChoice::Direct {
            assert!(chain.required_chain_seq.is_none());
        }
        audivane_io_core::driver::EngineAudioProcessor::poll_updates(
            &mut h.proc,
            sink,
            44_100,
            RateRatio::ONE,
            true,
        );
        assert_eq!(
            h.proc.mode(sink, RateRatio::ONE),
            processor::PlayMode::Bypass
        );
        assert!(
            audivane_io_core::driver::EngineAudioProcessor::is_chain_ready(
                &h.proc,
                sink,
                RateRatio::ONE,
                None
            )
        );
        let inp: Vec<f32> = (0..2048)
            .map(|i| ((i as f32) * 0.37).sin() * 0.7 + (i % 3) as f32 * 1e-7)
            .collect();
        let mut want = vec![0_i32; inp.len()];
        audivane_dsp_core::output::bypass::f32_to_i32(&inp, &mut want);
        let mut out = vec![0_i32; inp.len()];
        audivane_io_core::driver::EngineAudioProcessor::process_block(
            &mut h.proc,
            sink,
            &inp,
            &inp,
            &mut out,
            2,
            RateRatio::ONE,
            44_100,
            0,
        );
        assert_eq!(out, want, "{sink:?} is not an exact copy");
        assert_eq!(
            audivane_io_core::driver::EngineAudioProcessor::latency_out_frames(&h.proc, sink),
            0
        );
        let st = h
            .mirror
            .bypass_status(
                EngineState::Playing,
                true,
                Some(sink),
                RateRatio::ONE,
                false,
            )
            .unwrap();
        assert!(!st.active && st.reason.is_none());
    }
}

/// A resample-only chain that fails to build at run time tells the
/// driver to fall back to PipeWire (no chain, no gate), and status says
/// why once the graph is back at a native rate.
#[test]
fn an_unbuildable_resample_chain_falls_back_to_pipewire() {
    let mut h = BuilderProcHarness::new(test_cfg());
    // No engine rate converts to 3.072 MHz (a term above 4096).
    let r = RateRatio::from_rates(44_100, 3_072_000);
    let chain = h.negotiate(44_100, r, SinkChoice::Direct, SampleFormat::S32);
    assert!(chain.bypass_unbuildable);
    assert!(chain.required_chain_seq.is_none() && !chain.fatal);
    let st = h
        .mirror
        .bypass_status(
            EngineState::Playing,
            true,
            Some(SinkChoice::Direct),
            RateRatio::ONE,
            false,
        )
        .unwrap();
    assert!(!st.active);
    assert!(st.reason.unwrap().contains("PipeWire converts instead"));
    // A successful build clears it.
    let ok = RateRatio::from_rates(44_100, 48_000);
    let chain = h.negotiate(44_100, ok, SinkChoice::Direct, SampleFormat::S32);
    assert!(!chain.bypass_unbuildable);
    let st = h
        .mirror
        .bypass_status(
            EngineState::Playing,
            true,
            Some(SinkChoice::Direct),
            RateRatio::ONE,
            false,
        )
        .unwrap();
    assert!(st.reason.is_none());
    // PipeWire mode: no engine leg in status reasons.
    let mut pw = test_cfg();
    pw.rate.bypass_resampler = BypassResampler::Pipewire;
    let h = BuilderProcHarness::new(pw);
    let st = h
        .mirror
        .bypass_status(
            EngineState::Playing,
            true,
            Some(SinkChoice::Direct),
            ok,
            true,
        )
        .unwrap();
    assert_eq!(st.mode, BypassResampler::Pipewire);
    assert!(!st.active && st.reason.is_none());
}

#[test]
fn an_edit_waiting_for_a_design_keeps_the_previous_chain_then_swaps() {
    // DSP on at 160/147, then DSP off while the resample-only design is
    // still running: the DSP chain keeps playing (no silence), and the
    // resample-only chain swaps in once the design is done.
    let r = RateRatio::from_rates(44_100, 48_000);
    let mut on = test_cfg();
    on.chain.upsampler = UpsamplerConfig {
        target: RateTarget::Rate(48_000),
        ..crate::control::config::bypass_upsampler()
    };
    let mut off = on.clone();
    off.dsp_enabled = false;
    let mut h = BuilderProcHarness::new(on.clone());
    let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    let g = Arc::clone(&gate);
    let real = bypass_chain_builder();
    h.state.designer = bypass_design::BypassDesigner::new(Arc::new(move |k| {
        let (open, cv) = &*g;
        let mut open = open.lock().unwrap();
        while !*open {
            open = cv.wait(open).unwrap();
        }
        real(k)
    }));
    let mut key = probed(&dac(&[48_000]));
    key.graph_rate = 44_100;
    h.state.landing.key = Some(key);
    let n = h.state.apply_negotiated(
        44_100,
        r,
        SinkChoice::Dsp,
        SampleFormat::S32,
        &h.mirror,
        &h.ab_atomic,
        None,
    );
    assert!(n.required_chain_seq.is_some() && !n.bypass_pending);
    assert!(!tone_at(&mut h, 44_100, SinkChoice::Dsp, r).silent);
    let reopen = h
        .state
        .apply_config(
            &off,
            &h.mirror,
            EngineState::Playing,
            44_100,
            Some(SinkChoice::Dsp),
            None,
        )
        .unwrap();
    assert!(!reopen);
    assert!(!h.state.publication.built_resample());
    assert!(h.state.pending_resample.is_some());
    let mut quieter = off.clone();
    quieter.volume.volume_db = -10.0;
    h.state.apply_levels(&quieter, &h.mirror, None);
    // DSP is off, its chain still plays until the design is done.
    let t = tone_at(&mut h, 44_100, SinkChoice::Dsp, r);
    assert!(!t.silent && !h.proc.meters().bypass_muted());
    assert!(!h.proc.chain_fits(SinkChoice::Dsp, r));
    {
        let (open, cv) = &*gate;
        *open.lock().unwrap() = true;
        cv.notify_all();
    }
    h.wait_bypass_designs();
    assert!(h.state.publication.built_resample());
    let t = tone_at(&mut h, 44_100, SinkChoice::Dsp, r);
    assert!(!t.silent);
    assert!((t.peak_db + 16.0).abs() < 0.2, "live level: {}", t.peak_db);
    assert!(h.proc.chain_fits(SinkChoice::Dsp, r));
}

type DesignGate = Arc<(Mutex<bool>, std::sync::Condvar)>;

/// A designer whose builds wait until [`open_design_gate`], then build
/// the real chain, or fail for keys `fails` picks.
fn gated_designer(
    fails: impl Fn(&bypass_design::DesignKey) -> bool + Send + Sync + 'static,
) -> (bypass_design::BypassDesigner<ActiveChain>, DesignGate) {
    let gate: DesignGate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    let g = Arc::clone(&gate);
    let real = bypass_chain_builder();
    let designer = bypass_design::BypassDesigner::new(Arc::new(move |k| {
        let (open, cv) = &*g;
        let mut open = open.lock().unwrap();
        while !*open {
            open = cv.wait(open).unwrap();
        }
        drop(open);
        if fails(k) {
            Err("no design for this test".into())
        } else {
            real(k)
        }
    }));
    (designer, gate)
}

fn open_design_gate(gate: &DesignGate) {
    let (open, cv) = &**gate;
    *open.lock().unwrap() = true;
    cv.notify_all();
}

/// DSP on at 160/147 (44.1 kHz into a 48 kHz-only DAC), negotiated,
/// with `designer` for the resample-only chain.
fn dsp_on_at_160_147(
    designer: bypass_design::BypassDesigner<ActiveChain>,
) -> (BuilderProcHarness, EngineConfig, RateRatio) {
    let r = RateRatio::from_rates(44_100, 48_000);
    let mut on = test_cfg();
    on.chain.upsampler = UpsamplerConfig {
        target: RateTarget::Rate(48_000),
        ..crate::control::config::bypass_upsampler()
    };
    let mut h = BuilderProcHarness::new(on.clone());
    h.state.designer = designer;
    let mut key = probed(&dac(&[48_000]));
    key.graph_rate = 44_100;
    h.state.landing.key = Some(key);
    let n = h.state.apply_negotiated(
        44_100,
        r,
        SinkChoice::Dsp,
        SampleFormat::S32,
        &h.mirror,
        &h.ab_atomic,
        None,
    );
    assert!(n.required_chain_seq.is_some() && !n.bypass_pending);
    assert!(!tone_at(&mut h, 44_100, SinkChoice::Dsp, r).silent);
    (h, on, r)
}

#[test]
fn a_failed_design_ends_a_dsp_toggles_hold() {
    // As above, but the design fails: the DSP chain stops playing (DSP
    // is off) and the pair falls silent, as a toggle with no chain on
    // its way does, with the reason in status.
    let (designer, gate) = gated_designer(|_| true);
    let (mut h, on, r) = dsp_on_at_160_147(designer);
    let mut off = on.clone();
    off.dsp_enabled = false;
    for cfg in [off.clone(), {
        let mut q = off.clone();
        q.volume.volume_db = -10.0;
        q
    }] {
        h.state
            .apply_config(
                &cfg,
                &h.mirror,
                EngineState::Playing,
                44_100,
                Some(SinkChoice::Dsp),
                None,
            )
            .unwrap();
    }
    assert!(!tone_at(&mut h, 44_100, SinkChoice::Dsp, r).silent);
    open_design_gate(&gate);
    h.wait_bypass_designs();
    assert!(h.state.pending_resample.is_none() && !h.state.publication.built_resample());
    let t = tone_at(&mut h, 44_100, SinkChoice::Dsp, r);
    assert!(t.silent && h.proc.meters().bypass_muted());
    // (Status once the driver's fallback opened at 48 kHz, x1.)
    let reason = h
        .mirror
        .bypass_status(
            EngineState::Playing,
            true,
            Some(SinkChoice::Dsp),
            RateRatio::ONE,
            false,
        )
        .and_then(|s| s.reason);
    assert!(
        reason
            .as_deref()
            .is_some_and(|r| r.contains("no design for this test")),
        "{reason:?}"
    );
}

/// Streams a steady half-scale 50 Hz tone through the DSP sink at 44.1
/// kHz into a 48 kHz-only DAC (160/147), with `from` negotiated, and
/// applies `to` live (a DSP toggle at the same ratio: no reopen) after
/// 20 blocks. Returns the left channel, in full scale.
fn stream_across_dsp_toggle(from: &EngineConfig, to: &EngineConfig) -> Vec<f64> {
    let r = RateRatio::from_rates(44_100, 48_000);
    let mut h = BuilderProcHarness::new(from.clone());
    let mut key = probed(&dac(&[48_000]));
    key.graph_rate = 44_100;
    h.state.landing.key = Some(key);
    let n = h.negotiate(44_100, r, SinkChoice::Dsp, SampleFormat::S32);
    assert!(!n.bypass_unbuildable && n.error.is_none());
    h.wait_bypass_designs();
    let block_in = 1024usize;
    let step = 2.0 * std::f64::consts::PI * 50.0 / 44_100.0;
    let mut phase = 0.0_f64;
    let mut pos = 0u64;
    let mut left = Vec::new();
    for b in 0..80 {
        if b == 20 {
            let reopen = h
                .state
                .apply_config(
                    to,
                    &h.mirror,
                    EngineState::Playing,
                    44_100,
                    Some(SinkChoice::Dsp),
                    None,
                )
                .unwrap();
            assert!(!reopen);
        }
        if b > 20 {
            h.wait_bypass_designs();
        }
        let mut inp = Vec::with_capacity(block_in * 2);
        for _ in 0..block_in {
            let v = (phase.sin() * 0.5) as f32;
            inp.extend([v, v]);
            phase += step;
        }
        let mut out = vec![0_i32; r.frames_out(pos, block_in) * 2];
        audivane_io_core::driver::EngineAudioProcessor::poll_updates(
            &mut h.proc,
            SinkChoice::Dsp,
            44_100,
            r,
            true,
        );
        audivane_io_core::driver::EngineAudioProcessor::process_block(
            &mut h.proc,
            SinkChoice::Dsp,
            &inp,
            &inp,
            &mut out,
            2,
            r,
            44_100,
            pos,
        );
        pos += block_in as u64;
        left.extend(
            out.iter()
                .step_by(2)
                .map(|&v| f64::from(v) / 2_147_483_648.0),
        );
        while h.recycle_rx.pop().is_ok() {}
    }
    left
}

/// The largest step between adjacent samples after the toggle, against
/// the tone's own steady step before it.
fn toggle_steps(left: &[f64]) -> (f64, f64) {
    let per_block = left.len() / 80;
    let steady = left[10 * per_block..20 * per_block]
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0, f64::max);
    let after = left[19 * per_block..]
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0, f64::max);
    (steady, after)
}

#[test]
fn a_same_ratio_dsp_toggle_never_steps() {
    // DSP on with the bypass resampler's own design (equal latency: a
    // crossfade), and with a linear-phase design and an EQ (other
    // latency: a fade through silence), both directions. No adjacent
    // samples step more than the tone itself does, plus a small bound.
    let mut same = test_cfg();
    same.chain.upsampler = UpsamplerConfig {
        target: RateTarget::Rate(48_000),
        ..crate::control::config::bypass_upsampler()
    };
    let mut other = test_cfg();
    other.chain.upsampler = audivane_dsp_core::upsampling::resample::ManualConfig {
        target: RateTarget::Rate(48_000),
        taps: 64,
        taps_unit: audivane_protocol::TapsUnit::Input,
        ..Default::default()
    }
    .into_upsampler_config()
    .unwrap();
    other.chain.eq = Some(eq_profile(0.0, -1.0));
    for on in [same, other] {
        let mut off = on.clone();
        off.dsp_enabled = false;
        for (from, to, what) in [(&on, &off, "on -> off"), (&off, &on, "off -> on")] {
            let left = stream_across_dsp_toggle(from, to);
            let (steady, after) = toggle_steps(&left);
            assert!(steady > 0.001, "{what}: no steady tone ({steady})");
            assert!(
                after <= steady + 0.005,
                "{what}: a step of {after:.6} against the tone's {steady:.6}"
            );
            // And it keeps playing: no block falls silent.
            let per_block = left.len() / 80;
            for (b, chunk) in left.chunks(per_block).enumerate().skip(5) {
                let peak = chunk.iter().fold(0.0_f64, |m, v| m.max(v.abs()));
                assert!(peak > 0.05, "{what}: block {b} is silent ({peak})");
            }
        }
    }
}
