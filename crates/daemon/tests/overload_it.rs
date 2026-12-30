//! DSP overload, end to end through the daemon (mock engine): a saved
//! config that overloads is never refused at start; the engine falls back
//! (status, events: accepted, then applied) while the saved config stays
//! as it was; a new heavy upsampler is refused with a plain message; a
//! light one ends the fallback. A step the engine refuses moves on to the
//! next one, and a recovery edit the engine refuses keeps the notice. A
//! fallback another DAC cannot play is replaced; the startup config counts
//! as the last one that ran fine.

mod common;

use audivane_dsp_core::upsampling::cpu_bench::KernelRates;
use audivane_protocol::ipc::{
    Call, EngineState, Event, OverloadAction, OverloadReport, SinkChoice, Status, Topic,
};
use audivane_protocol::{RateTarget, UpsamplerConfig};
use common::{Harness, Reply, TestClient};
use std::time::{Duration, Instant};

/// A machine that sustains 1 G multiply-adds per second in real time.
fn slow_machine() -> &'static KernelRates {
    Box::leak(Box::new(KernelRates {
        dot: vec![(256 << 10, 1.0e9), (8 << 20, 0.8e9)],
        // Slow spectra and transforms (a slow core): on a desktop the FFT
        // polyphase engine runs the heavy designs below well within budget.
        spectral: vec![(256 << 10, 0.06e9), (8 << 20, 0.05e9), (64 << 20, 0.03e9)],
        fft: vec![(2048, 4.0e-9), (32768, 4.0e-9)],
        mul_add: 0.3e9,
        quantizer: KernelRates::floor().quantizer,
        bridge_profile: KernelRates::floor().bridge_profile,
        elapsed: Duration::ZERO,
    }))
}

fn manual(taps: usize) -> UpsamplerConfig {
    audivane_dsp_core::upsampling::resample::ManualConfig {
        target: RateTarget::Ratio(16),
        taps,
        ..Default::default()
    }
    .into_upsampler_config()
    .unwrap()
}

fn light_up() -> UpsamplerConfig {
    audivane_dsp_core::upsampling::resample::ManualConfig {
        target: RateTarget::Ratio(4),
        taps: 4095,
        ..Default::default()
    }
    .into_upsampler_config()
    .unwrap()
}

/// The next `overload` event that reports its step applied (an accepted
/// step is announced first, then again once it runs; the pump may send
/// only the second).
fn applied_overload(events: &mut TestClient) -> OverloadReport {
    loop {
        let Some(Event::Overload(report)) = events.next_event("overload", Duration::from_secs(10))
        else {
            panic!("no overload event");
        };
        if report.applied {
            return report;
        }
    }
}

fn status(h: &Harness) -> Status {
    serde_json::from_value(h.client().ok(Call::Status)).unwrap()
}

fn wait_until(what: &str, timeout: Duration, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_saved_config_that_overloads_falls_back_and_is_kept() {
    // The saved config at start: 4 Mi taps at x16. Starting never refuses.
    // Without channel workers, so the refusal below prices one thread.
    let h = Harness::start_with("overload", |cfg| {
        cfg.rate.allowed_rates = vec![48_000];
        cfg.chain.upsampler = manual(4 << 20);
        cfg.channel_workers = false;
    });
    *h.engine.cpu_rates.lock().unwrap() = Some(slow_machine());
    let mut events = h.client();
    events.subscribe(vec![Topic::Status]);

    // The engine plays over real time.
    h.engine.set_snapshot(|s| {
        s.state = EngineState::Playing;
        s.active_sink = Some(SinkChoice::Dsp);
        s.dsp_load = 1.4;
        s.output_rate = 768_000;
    });
    let report = applied_overload(&mut events);
    assert_eq!(report.action, OverloadAction::UpsamplerOff);
    assert_eq!(report.stage, "upsampler");
    assert_eq!(report.output_rate, 768_000);
    assert!(
        report
            .message
            .starts_with("The engine switched the upsampler off: it needed more CPU"),
        "{}",
        report.message
    );
    // The engine runs without the upsampler; the request stays as saved.
    wait_until("the fallback", Duration::from_secs(5), || {
        h.engine.config_now().chain.upsampler.target == RateTarget::Off
    });
    let st = status(&h);
    assert_eq!(st.overload.as_ref(), Some(&report));
    let cfg: audivane_protocol::ipc::EngineConfig =
        serde_json::from_value(h.client().ok(Call::GetConfig)).unwrap();
    assert_eq!(cfg.chain.upsampler, manual(4 << 20));
    h.engine.set_snapshot(|s| s.dsp_load = 0.2);

    // Another heavy design is refused with a plain message.
    match h.client().call(Call::SetUpsampler(manual(2 << 20))) {
        Reply::Error(e) => {
            assert!(
                e.message
                    .starts_with("Too heavy for this CPU at 768 kHz from a "),
                "{}",
                e.message
            );
            assert!(
                e.message.ends_with(
                    "this machine sustains about 1.8 G MAC/s in real time. Use fewer \
                                taps or a lower output rate."
                ),
                "{}",
                e.message
            );
        }
        Reply::Ok(v) => panic!("admitted: {v}"),
    }
    // An edit elsewhere in the chain is not refused and keeps the fallback.
    h.client().ok(Call::SetCrossfeed(Some(
        audivane_protocol::CrossfeedConfig::default(),
    )));
    let running = h.engine.config_now();
    assert!(running.chain.crossfeed.is_some());
    assert_eq!(running.chain.upsampler.target, RateTarget::Off);
    assert!(status(&h).overload.is_some());

    // A light upsampler is admitted and ends the fallback.
    h.client().ok(Call::SetUpsampler(light_up()));
    let running = h.engine.config_now();
    assert_eq!(running.chain.upsampler.target, RateTarget::Ratio(4));
    assert!(status(&h).overload.is_none());
}

#[test]
fn overload_protection_can_replace_the_chain_before_a_filter_build_finishes() {
    use audivane_protocol::{EqProfile, RateRatio, ipc::RpcError};
    use std::sync::{Arc, Mutex, mpsc};

    let h = Harness::start_with("overload-during-build", |cfg| {
        cfg.rate.allowed_rates = vec![48_000];
        cfg.chain.upsampler = light_up();
    });
    h.engine.set_snapshot(|s| {
        s.state = EngineState::Playing;
        s.active_sink = Some(SinkChoice::Dsp);
        s.ratio = RateRatio::integer(4);
        s.output_rate = 192_000;
    });

    let (started, building) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    let resume = Mutex::new(resume);
    *h.engine.on_build.lock().unwrap() = Some(Arc::new(move |_| {
        started.send(()).unwrap();
        resume
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(15))
            .unwrap();
        Ok(())
    }));
    let mut filter = h.client();
    filter.send(Call::SetEq(Some(EqProfile {
        preamp_db: -6.0,
        ..Default::default()
    })));
    building.recv_timeout(Duration::from_secs(5)).unwrap();

    h.engine.set_snapshot(|s| s.dsp_load = 1.4);
    let service = h.daemon.service();
    assert!(
        (0..48).any(|_| {
            service.overload_tick();
            h.engine.config_now().chain.upsampler.target == RateTarget::Off
        }),
        "overload protection never installed its fallback"
    );
    release.send(()).unwrap();
    let reply = serde_json::from_str(&filter.read_line().unwrap()).unwrap();
    let Reply::Error(error) = Reply::from_value(reply) else {
        panic!("accepted a candidate built before the fallback")
    };
    assert_eq!(error.code, RpcError::STALE_REVISION);
    assert_eq!(
        h.engine.config_now().chain.upsampler.target,
        RateTarget::Off
    );
    assert_eq!(service.config().chain.upsampler, light_up());
    assert!(service.config().chain.eq.is_none());
}
