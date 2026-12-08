//! Tests for ratio resolution, the bypass fallback, the reopen decision and
//! the device handoff.

use super::*;

use std::collections::HashSet;

use audivane_protocol::ipc::{DeviceCapabilities, EngineState, SinkChoice};
use audivane_protocol::{MAX_OUTPUT_RATE, RateRatio, RateTarget, SampleFormat};

/// One entry point (start-up, reacquire, reopen) on a 48 kHz-only DAC
/// for [`open_with_bypass_fallback`]: an open plans like the driver's
/// (a rate with no landing moves to 48 kHz), and the engine misses the
/// chain for `missing`.
struct FakeEntry {
    rates: DeviceRates,
    graph_rate: u32,
    /// The output the RT thread handed back (reopen only).
    old: Option<String>,
    missing: Option<BypassMiss>,
    journal: Vec<String>,
    republished: Vec<DesiredDspConfig>,
}

impl BypassOpen for FakeEntry {
    type Output = (String, u32, RateRatio);
    type Negotiated = u32;

    fn open(
        &mut self,
        previous: Option<Self::Output>,
        desired: DesiredDspConfig,
    ) -> std::result::Result<Self::Output, String> {
        if let Some(out) = previous.map(|p| p.0).or_else(|| self.old.take()) {
            self.journal.push(format!("close {out}"));
        }
        let g = self.graph_rate;
        let (rate, ratio) = if self.rates.contains(g) {
            (g, RateRatio::ONE)
        } else if let Some(out) = desired.bypass_landing(g, Some(self.rates)) {
            (g, RateRatio::from_rates(g, out))
        } else {
            (48_000, RateRatio::ONE)
        };
        let name = format!("open {rate} {ratio}");
        self.journal.push(name.clone());
        Ok((name, rate, ratio))
    }

    fn negotiate(&mut self, out: &Self::Output, _: DesiredDspConfig) -> (u32, Option<BypassMiss>) {
        self.journal.push(format!("negotiate {}", out.1));
        let output = out.2.output_rate(out.1).unwrap_or(out.1);
        let miss = self
            .missing
            .filter(|m| m.input == out.1 && m.output == output && !out.2.is_unity());
        (out.1, miss)
    }

    fn republish(&mut self, desired: DesiredDspConfig) {
        self.journal.push("republish".into());
        self.republished.push(desired);
    }
}

#[test]
fn a_missing_bypass_chain_falls_back_before_anything_resumes() {
    let caps = audivane_protocol::ipc::DeviceCapabilities {
        device: "hw:CARD=USB,DEV=0".into(),
        channels: 2,
        channels_min: 2,
        channels_max: 2,
        rates: vec![audivane_protocol::ipc::RateCapability {
            rate: 48_000,
            formats: vec![audivane_protocol::ipc::FormatCapability {
                format: audivane_protocol::SampleFormat::S32,
                sbits: Some(32),
            }],
        }],
        rate_min: 48_000,
        rate_max: 48_000,
        formats: vec![audivane_protocol::SampleFormat::S32],
        modes: Vec::new(),
    };
    let rates = DeviceRates::playable(Some(&caps), &[]).unwrap();
    let base = |keep: RatePairMask| {
        DesiredDspConfig {
            dsp_enabled: false,
            bypass: BypassLeg {
                engine: true,
                buildable: RatePairMask::ALL,
                allowed: BypassLeg::allowed_bits(&[48_000]),
            },
            ..DesiredDspConfig::default()
        }
        .keep_bypass(keep)
    };
    // Start-up and reacquire open from nothing; reopen first closes the
    // output the RT thread handed back.
    for (entry, old) in [
        ("start-up", None),
        ("reacquire", None),
        ("reopen", Some("rt")),
    ] {
        for pending in [false, true] {
            let what = format!("{entry}, pending {pending}");
            let miss = BypassMiss {
                input: 44_100,
                output: 48_000,
                pending,
                epoch: 0,
            };
            let mut fake = FakeEntry {
                rates,
                graph_rate: 44_100,
                old: old.map(str::to_string),
                missing: Some(miss),
                journal: Vec::new(),
                republished: Vec::new(),
            };
            let mut held = BypassHeld::NONE;
            let desired = base(held.keep());
            assert_eq!(desired.bypass_landing(44_100, Some(rates)), Some(48_000));
            let (out, negotiated, ran) =
                open_with_bypass_fallback(&mut fake, desired, &mut held, base).unwrap();
            let mut expected: Vec<String> = old.iter().map(|o| format!("close {o}")).collect();
            expected.extend(
                [
                    "open 44100 160/147",
                    "negotiate 44100",
                    // Recorded and republished, then opened again
                    // (closing the missed open) at the native rate.
                    "republish",
                    "close open 44100 160/147",
                    "open 48000 x1",
                    "negotiate 48000",
                ]
                .map(String::from),
            );
            assert_eq!(fake.journal, expected, "{what}");
            assert_eq!((out.1, out.2, negotiated), (48_000, RateRatio::ONE, 48_000));
            // The pair is held back in what resumes and in the policies.
            assert!(!held.keep().allows(44_100, 48_000), "{what}");
            assert_eq!(ran.bypass_landing(44_100, Some(rates)), None, "{what}");
            assert_eq!(fake.republished, vec![ran], "{what}");
            assert!(ran.generation > desired.generation);
            // A design that finishes brings a pending pair back; a
            // failed pair stays out.
            assert!(held.designed(44_100, 48_000, true) == pending, "{what}");
            assert_eq!(held.keep().allows(44_100, 48_000), pending, "{what}");
            assert!(!held.designed(44_100, 48_000, true));
        }
    }
    // Nothing missing: one open, no republish.
    let mut fake = FakeEntry {
        rates,
        graph_rate: 44_100,
        old: None,
        missing: None,
        journal: Vec::new(),
        republished: Vec::new(),
    };
    let mut held = BypassHeld::NONE;
    let (out, _, _) =
        open_with_bypass_fallback(&mut fake, base(held.keep()), &mut held, base).unwrap();
    assert_eq!(out.2, RateRatio::from_rates(44_100, 48_000));
    assert!(fake.republished.is_empty());
    assert_eq!(held, BypassHeld::NONE);
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Op {
    Reserve(u32, String),
    Release(u32),
    Open(String, u32, u32),
    Close(String),
}

struct MockBackend {
    ops: Vec<Op>,
    fail_reserve_cards: HashSet<u32>,
    fail_open_devices: HashSet<String>,
    max_rate_for_device: Option<u32>,
    /// Device plays only this graph rate (like a 48k-only USB DAC).
    only_rate: Option<u32>,
    /// Closes, releases and (from the test's hook) hand-overs, in order.
    journal: std::rc::Rc<std::cell::RefCell<Vec<String>>>,
    fail_resolve: bool,
    session: u64,
    session_steps_per_open: u64,
}

impl MockBackend {
    fn new() -> Self {
        Self {
            ops: Vec::new(),
            fail_reserve_cards: HashSet::new(),
            fail_open_devices: HashSet::new(),
            max_rate_for_device: None,
            only_rate: None,
            journal: Default::default(),
            fail_resolve: false,
            session: 0,
            session_steps_per_open: 0,
        }
    }
}

impl DeviceBackend for MockBackend {
    type Reservation = u32;
    type Output = String;

    fn playback_session(&self) -> u64 {
        self.session
    }

    fn card_index(&mut self, device: &str) -> std::result::Result<u32, String> {
        let rest = device
            .strip_prefix("hw:")
            .ok_or_else(|| format!("not hw: {device}"))?;
        let card = rest.split(',').next().unwrap_or("");
        if card == "Loopback" {
            return Ok(10);
        }
        if card == "CardA" {
            return Ok(1);
        }
        if card == "CardB" {
            return Ok(2);
        }
        card.parse::<u32>()
            .map_err(|_| format!("bad card name: {device}"))
    }

    fn reserve(
        &mut self,
        device: &str,
        card: u32,
        _priority: i32,
    ) -> std::result::Result<Self::Reservation, String> {
        if self.fail_reserve_cards.contains(&card) {
            return Err(format!("busy card {card}"));
        }
        self.ops.push(Op::Reserve(card, device.to_string()));
        Ok(card)
    }

    fn is_release_requested(&self, _res: &Self::Reservation) -> bool {
        false
    }

    fn release_reservation(&mut self, res: Self::Reservation) {
        self.journal.borrow_mut().push(format!("release {res}"));
        self.ops.push(Op::Release(res));
    }

    fn open_and_prepare(
        &mut self,
        device: &str,
        graph_rate: u32,
        ladder: &[RateRatio],
        _quantum: u32,
    ) -> std::result::Result<OpenedDevice<Self::Output>, String> {
        if self.fail_open_devices.contains(device) {
            return Err(format!("cannot open {device}"));
        }
        let mut r = ladder.first().map_or(1, |d| d.up).max(1);
        if let Some(max_r) = self.max_rate_for_device {
            while r > 1 && graph_rate * r > max_r {
                r /= 2;
            }
        }
        let out_rate = graph_rate * r;
        self.ops.push(Op::Open(device.to_string(), graph_rate, r));
        // A stream may start while the device opens.
        self.session += self.session_steps_per_open;
        Ok(OpenedDevice {
            output: device.to_string(),
            actual_ratio: RateRatio::integer(r),
            output_rate: out_rate,
            graph_rate,
            quantum: _quantum,
            plan: crate::output_plan::RatioOpen::at(RateRatio::integer(r)),
            session: 0,
        })
    }

    fn close_output(&mut self, out: Self::Output) {
        self.journal.borrow_mut().push(format!("close {out}"));
        self.ops.push(Op::Close(out));
    }

    fn resolve_graph_rate(
        &mut self,
        _device: &str,
        graph_rate: u32,
        quantum: u32,
        _target_sink: SinkChoice,
        _desired_dsp: DesiredDspConfig,
    ) -> std::result::Result<(u32, u32), String> {
        if self.fail_resolve {
            return Err("no usable rate".into());
        }
        Ok(match self.only_rate {
            Some(r) if r != graph_rate => (r, quantum * r / graph_rate),
            _ => (graph_rate, quantum),
        })
    }
}

#[test]
fn switching_between_different_cards_releases_old_reservation_before_reserving_new() {
    let mut backend = MockBackend::new();
    let mut lc = DeviceLifecycle::new();
    let dsp = DesiredDspConfig {
        dsp_enabled: true,
        rate_target: RateTarget::Ratio(4),
        max_ratio: 16,
        generation: 1,
        buildable: RatePairMask::ALL,
        bypass: crate::lifecycle::BypassLeg::OFF,
    };

    let out_a = lc
        .handoff_and_open(
            &mut backend,
            None,
            "hw:CardA,0,0",
            true,
            1000,
            48_000,
            1024,
            SinkChoice::Dsp,
            dsp,
            &|_, _| {},
        )
        .unwrap()
        .output;
    assert_eq!(lc.state, EngineState::Ready);
    assert_eq!(lc.reservation, Some((1, 1)));

    let out_b = lc
        .handoff_and_open(
            &mut backend,
            Some(out_a),
            "hw:CardB,0,0",
            true,
            1000,
            48_000,
            1024,
            SinkChoice::Dsp,
            dsp,
            &|_, _| {},
        )
        .unwrap()
        .output;
    assert_eq!(out_b, "hw:CardB,0,0");
    assert_eq!(lc.state, EngineState::Ready);
    assert_eq!(lc.reservation, Some((2, 2)));
    assert_eq!(lc.active_device.as_deref(), Some("hw:CardB,0,0"));
    assert_eq!(
        backend.ops,
        vec![
            Op::Reserve(1, "hw:CardA,0,0".into()),
            Op::Open("hw:CardA,0,0".into(), 48_000, 4),
            Op::Close("hw:CardA,0,0".into()),
            Op::Release(1),
            Op::Reserve(2, "hw:CardB,0,0".into()),
            Op::Open("hw:CardB,0,0".into(), 48_000, 4),
        ]
    );
}

#[test]
fn device_change_failure_enters_error_and_does_not_silently_keep_old_device() {
    let mut backend = MockBackend::new();
    backend.fail_open_devices.insert("hw:CardB,0,0".into());
    let mut lc = DeviceLifecycle::new();
    let dsp = DesiredDspConfig::default();

    let out_a = lc
        .handoff_and_open(
            &mut backend,
            None,
            "hw:CardA,0,0",
            true,
            1000,
            48_000,
            1024,
            SinkChoice::Dsp,
            dsp,
            &|_, _| {},
        )
        .unwrap()
        .output;

    let err = lc
        .handoff_and_open(
            &mut backend,
            Some(out_a),
            "hw:CardB,0,0",
            true,
            1000,
            48_000,
            1024,
            SinkChoice::Dsp,
            dsp,
            &|_, _| {},
        )
        .unwrap_err();
    assert!(err.contains("hw:CardB,0,0"), "got: {err}");
    assert_eq!(lc.state, EngineState::Error);
    assert!(lc.last_error.is_some());
    assert_eq!(lc.reservation, None, "failed switch must release card B");
    assert_eq!(lc.active_device, None, "old device A must not stay active");
    assert!(!lc.output_held);

    // Switching to a working device afterwards recovers cleanly out of Error.
    let _out_c = lc
        .handoff_and_open(
            &mut backend,
            None,
            "hw:Loopback,0,0",
            true,
            1000,
            48_000,
            1024,
            SinkChoice::Dsp,
            dsp,
            &|_, _| {},
        )
        .unwrap()
        .output;
    assert_eq!(lc.state, EngineState::Ready);
    assert!(lc.last_error.is_none());
    assert_eq!(lc.active_device.as_deref(), Some("hw:Loopback,0,0"));
}

#[test]
fn reopen_gate_suppresses_duplicate_reopens_and_allows_error_recovery() {
    let mut gate = ReopenGate::new();

    // Rapid double force_reopen on control thread emits only one SuspendForReopen.
    assert!(gate.ctrl_request_reopen(true, false, EngineState::Ready));
    assert!(!gate.ctrl_request_reopen(true, false, EngineState::Switching));

    // RT thread accepts SuspendForReopen and suppresses concurrent NeedReopen.
    assert!(gate.rt_try_begin_reopen());
    assert!(!gate.rt_try_begin_reopen());

    // Control thread processes NeedReopen, then fails -> sends ReopenAborted.
    assert!(gate.ctrl_take_awaiting_cfg());
    assert!(!gate.ctrl_take_awaiting_cfg());
    gate.rt_finish_reopen();

    // Recovery apply from EngineState::Error MUST trigger a fresh reopen.
    assert!(gate.ctrl_request_reopen(true, false, EngineState::Error));
    assert!(gate.rt_try_begin_reopen());
    assert!(gate.ctrl_take_awaiting_cfg());
    gate.rt_finish_reopen();

    // Released / Idle state suppresses reopen requests.
    assert!(!gate.ctrl_request_reopen(true, true, EngineState::Ready));
    assert!(!gate.ctrl_request_reopen(true, false, EngineState::Idle));
}

/// Where a fresh open lands for `cfg` on a device that plays `caps`.
fn landing(cfg: DesiredDspConfig, graph: u32, caps: &DeviceCapabilities) -> RateRatio {
    cfg.open_landing(
        SinkChoice::Dsp,
        graph,
        DeviceRates::playable(Some(caps), &[]),
        &Rungs::EMPTY,
    )
    .unwrap()
}

fn target(rate_target: RateTarget) -> DesiredDspConfig {
    DesiredDspConfig {
        rate_target,
        ..DesiredDspConfig::default()
    }
}

#[test]
fn a_device_that_stops_at_768k_is_never_offered_more() {
    let rates: Vec<u32> = crate::driver::engine_probe_rates(64)
        .into_iter()
        .filter(|&r| r <= 768_000)
        .collect();
    let dac = caps_of(&rates);
    for rate_target in [
        RateTarget::MaxRate(MAX_OUTPUT_RATE),
        RateTarget::MaxRateAny(MAX_OUTPUT_RATE),
        RateTarget::Ratio(64),
        RateTarget::Ratio(48),
        RateTarget::Rate(1_411_200),
    ] {
        let cfg = target(rate_target);
        for &graph in audivane_protocol::ALLOWED_RATES {
            let landed = landing(cfg, graph, &dac);
            let out = landed.output_rate(graph).unwrap();
            assert!(out <= 768_000, "{rate_target:?} at {graph}: {landed}");
            let rates = DeviceRates::playable(Some(&dac), &[]);
            assert!(
                rates.is_some_and(|r| r.iter().all(|r| r <= 768_000)),
                "the device rates stay as probed"
            );
        }
    }
    // Exactly what a x16 engine picks there.
    let top = target(RateTarget::MaxRate(MAX_OUTPUT_RATE));
    assert_eq!(landing(top, 44_100, &dac), RateRatio::integer(16));
    assert_eq!(landing(top, 48_000, &dac), RateRatio::integer(16));
    assert_eq!(landing(top, 96_000, &dac), RateRatio::integer(8));
    assert_eq!(landing(top, 768_000, &dac), RateRatio::ONE);
    let any = target(RateTarget::MaxRateAny(MAX_OUTPUT_RATE));
    assert_eq!(landing(any, 44_100, &dac), RateRatio::integer(16));
    // A fixed high rate falls down its integer ladder like any other.
    let fixed = target(RateTarget::Rate(1_411_200));
    assert_eq!(landing(fixed, 44_100, &dac), RateRatio::integer(16));
}

fn caps_of(rates: &[u32]) -> DeviceCapabilities {
    use audivane_protocol::ipc::{FormatCapability, RateCapability};
    DeviceCapabilities {
        device: "hw:Test".into(),
        channels: 2,
        channels_min: 2,
        channels_max: 2,
        rates: rates
            .iter()
            .map(|&rate| RateCapability {
                rate,
                formats: vec![FormatCapability {
                    format: audivane_protocol::SampleFormat::S32,
                    sbits: Some(32),
                }],
            })
            .collect(),
        rate_min: rates.iter().copied().min().unwrap_or(0),
        rate_max: rates.iter().copied().max().unwrap_or(0),
        formats: vec![audivane_protocol::SampleFormat::S32],
        modes: Vec::new(),
    }
}

fn any_family(cap: u32) -> DesiredDspConfig {
    DesiredDspConfig {
        rate_target: RateTarget::MaxRateAny(cap),
        ..DesiredDspConfig::default()
    }
}

/// Opens like the driver with a probe (S32): ALSA's plan, and its key.
fn open(
    cfg: DesiredDspConfig,
    sink: SinkChoice,
    graph: u32,
    caps: &DeviceCapabilities,
) -> (RateRatio, NegotiatedKey) {
    let formats = [SampleFormat::S32];
    let ladder = cfg.ratio_ladder_for(sink, graph, Some(caps), &formats);
    let actual = crate::output_plan::plan_open(caps, graph, &ladder, &formats)
        .unwrap()
        .0;
    let rates = DeviceRates::playable(Some(caps), &formats);
    let open = crate::output_plan::RatioOpen::at(actual);
    (actual, negotiated_key(cfg, sink, graph, rates, &open))
}

/// Where the RT thread ends after `cfg` (on `sink`) replaces what was
/// opened as `(active_sink, active, key)`: reopens until it stays.
fn settle(
    cfg: DesiredDspConfig,
    sink: SinkChoice,
    graph: u32,
    caps: &DeviceCapabilities,
    (mut active_sink, mut active, mut key): (SinkChoice, RateRatio, NegotiatedKey),
) -> (SinkChoice, RateRatio, NegotiatedKey) {
    for _ in 0..4 {
        let rt = decide_rt_reopen(cfg, Some(key), active_sink, sink, graph, graph, active);
        if rt.is_none() {
            return (sink, active, key);
        }
        (active, key) = open(cfg, sink, graph, caps);
        active_sink = sink;
    }
    panic!("reopens forever: {cfg:?} {sink:?} {graph}");
}

#[test]
fn every_history_ends_at_the_fresh_open_pick() {
    let caps = caps_of(&[44_100, 48_000]);
    let on = any_family(48_000);
    let fresh = open(on, SinkChoice::Dsp, 44_100, &caps).0;
    assert_eq!(fresh, RateRatio::new(160, 147));
    // Opened for Direct, then the app moves to DSP.
    let direct = open(on, SinkChoice::Direct, 44_100, &caps);
    assert_eq!(direct.0, RateRatio::ONE);
    let state = settle(
        on,
        SinkChoice::Dsp,
        44_100,
        &caps,
        (SinkChoice::Direct, direct.0, direct.1),
    );
    assert_eq!(state.1, fresh);
    // Started with DSP off, then turned on.
    let off = DesiredDspConfig {
        dsp_enabled: false,
        ..on
    };
    let started = open(off, SinkChoice::Dsp, 44_100, &caps);
    assert_eq!(started.0, RateRatio::ONE);
    let on2 = DesiredDspConfig {
        generation: 1,
        ..on
    };
    let state = settle(
        on2,
        SinkChoice::Dsp,
        44_100,
        &caps,
        (SinkChoice::Dsp, started.0, started.1),
    );
    assert_eq!(state.1, fresh);
    // A device without the first entry stays where the plan put it: a
    // 48k-only DAC asked for x4 plays x1, and an edit does not reopen.
    let only48 = caps_of(&[48_000]);
    let x4 = DesiredDspConfig {
        rate_target: RateTarget::Ratio(4),
        ..DesiredDspConfig::default()
    };
    let (active, key) = open(x4, SinkChoice::Dsp, 48_000, &only48);
    assert_eq!(active, RateRatio::ONE);
    let edit = DesiredDspConfig {
        generation: 5,
        ..x4
    };
    assert_eq!(
        decide_rt_reopen(
            edit,
            Some(key),
            SinkChoice::Dsp,
            SinkChoice::Dsp,
            48_000,
            48_000,
            active
        ),
        None
    );
}

#[test]
fn a_refused_fractional_chain_retries_the_probed_ladder() {
    struct Entry(Vec<RateRatio>);

    impl BypassOpen for Entry {
        type Output = RateRatio;
        type Negotiated = bool;

        fn open(
            &mut self,
            _previous: Option<Self::Output>,
            desired: DesiredDspConfig,
        ) -> Result<Self::Output, String> {
            let rates = DeviceRates::from_rates([3_072_000, 1_536_000, 48_000]);
            let ratio = desired.ladder(SinkChoice::Dsp, 44_100, rates).as_slice()[0];
            self.0.push(ratio);
            Ok(ratio)
        }

        fn negotiate(
            &mut self,
            ratio: &RateRatio,
            _: DesiredDspConfig,
        ) -> (bool, Option<BypassMiss>) {
            (ratio.output_rate(44_100) == Some(1_536_000), None)
        }

        fn dsp_miss(&self, ratio: &RateRatio, built: &bool) -> Option<(u32, u32)> {
            (!built).then(|| (44_100, ratio.output_rate(44_100).unwrap()))
        }

        fn republish(&mut self, _: DesiredDspConfig) {}
    }

    let desired = DesiredDspConfig {
        rate_target: RateTarget::MaxRateAny(MAX_OUTPUT_RATE),
        ..DesiredDspConfig::default()
    };
    let mut entry = Entry(Vec::new());
    let mut held = BypassHeld::NONE;
    let (ratio, built, ran) =
        open_with_bypass_fallback(&mut entry, desired, &mut held, |_| desired).unwrap();
    assert!(built);
    assert_eq!(ratio.output_rate(44_100), Some(1_536_000));
    assert_eq!(entry.0, [RateRatio::from_rates(44_100, 3_072_000), ratio]);
    assert!(!ran.buildable.allows(44_100, 3_072_000));
    assert!(ran.buildable.allows(44_100, 1_536_000));
    assert_eq!(held, BypassHeld::NONE);
}
