//! [`Chain::inherit_filter_state`]: a chain built from the same config
//! that takes over a running chain's EQ and convolution state plays on bit
//! for bit as that chain does (per-channel IRs or a filter matrix, whole
//! or on channel workers); another filter is not taken over.
//! [`Chain::take_over_upstream`]: an edit before an unchanged convolution,
//! taken over in place with a fade at its input, as long as the IR's fade
//! bound allows.

use audivane_dsp_core::chain::workers::LanePool;
use audivane_dsp_core::chain::{Chain, ChainSpec};
use audivane_dsp_core::convolution::matrix::{ConvIrs, FilterMatrix};
use audivane_dsp_core::level::gain::StereoGainRamp;
use audivane_dsp_core::stereo::binaural::{BinauralPosition, BinauralSet};
use audivane_protocol::{
    Band, ChainConfig, ConvolutionConfig, CrossfeedConfig, CrossfeedMode, DcBlockConfig,
    DitherKind, EqProfile, FilterType, OutputConfig,
};
use std::sync::Arc;
use std::time::Duration;

const RATE: u32 = 48_000;
const BLOCK: usize = 512;
const TAPS: usize = 20_000;

fn lcg(seed: &mut u64) -> f64 {
    *seed = seed
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    ((*seed >> 11) as f64) / ((1u64 << 53) as f64) * 2.0 - 1.0
}

fn ir(seed: u64) -> Vec<f64> {
    let mut s = seed;
    (0..TAPS)
        .map(|i| lcg(&mut s) * (-(i as f64) / 6_000.0).exp() * 0.05)
        .collect()
}

/// A room-calibration-like filter: a peak 30 ms in, ringing around it
/// (low-passed noise, 3 ms before, 6 ms after with a faint 40 ms floor),
/// about as rough as a full-phase correction the calibration makes.
fn cal_ir(seed: u64, direct: f64, ring: f64) -> Vec<f64> {
    const PEAK: i64 = 1_440;
    let mut s = seed;
    let mut lp = 0.0;
    (0..TAPS as i64)
        .map(|i| {
            lp += 0.02 * (lcg(&mut s) - lp);
            let d = i - PEAK;
            let env = if d > 0 {
                (-(d as f64) / 300.0).exp() + 0.01 * (-(d as f64) / 2_000.0).exp()
            } else {
                (d as f64 / 150.0).exp()
            };
            ring * lp * env + if d == 0 { direct } else { 0.0 }
        })
        .collect()
}

fn config(gain_db: f64) -> ChainConfig {
    ChainConfig {
        eq: Some(EqProfile {
            name: "eq".into(),
            preamp_db: -6.0,
            bands: vec![Band {
                kind: FilterType::Peaking,
                freq_hz: 60.0,
                gain_db,
                q: 2.0,
                enabled: true,
            }],
            ..Default::default()
        }),
        convolution: vec![ConvolutionConfig {
            name: None,
            enabled: true,
            ir_path: "unused.wav".into(),
            gain_db: 0.0,
            matrix: None,
            calibration: true,
            ir_lead: None,
        }],
        output: OutputConfig {
            bits: 32,
            dither: DitherKind::None,
        },
        ..ChainConfig::neutral()
    }
}

fn chain(gain_db: f64, irs: &ConvIrs, workers: Option<&Arc<LanePool>>) -> Chain {
    chain_with(config(gain_db), irs, workers, BLOCK)
}

fn chain_with(
    config: ChainConfig,
    irs: &ConvIrs,
    workers: Option<&Arc<LanePool>>,
    block: usize,
) -> Chain {
    let mut c = Chain::new(ChainSpec {
        config,
        sample_rate: RATE,
        channels: 2,
        max_block: block,
        irs: Some(irs.clone()),
    });
    if let Some(pool) = workers {
        c.attach_workers(pool);
    }
    c
}

fn pool() -> Arc<LanePool> {
    let p = LanePool::spawn(1, |_| {}).unwrap();
    assert!(p.wait_started(Duration::from_secs(10)));
    p.set_min_wait(Duration::from_secs(60));
    p
}

fn input(block: usize, len: usize) -> Vec<f32> {
    let mut s = 1_000 + block as u64;
    (0..len * 2).map(|_| (lcg(&mut s) * 0.4) as f32).collect()
}

fn play(c: &mut Chain, block: usize) -> Vec<i32> {
    play_len(c, block, BLOCK)
}

fn play_len(c: &mut Chain, block: usize, len: usize) -> Vec<i32> {
    let mut out = vec![0i32; len * 2];
    let mut gain = StereoGainRamp::unity(RATE);
    c.process_f32_with_gain(&input(block, len), &mut out, &mut gain);
    out
}

fn per_channel() -> ConvIrs {
    ConvIrs::Channels(vec![ir(1), ir(2)])
}

fn matrix() -> ConvIrs {
    let mut m = FilterMatrix::new(2);
    m.set(0, 0, ir(1));
    m.set(1, 1, ir(2));
    m.set(0, 1, ir(3));
    ConvIrs::Matrix(m)
}

fn cal_matrix() -> ConvIrs {
    let mut m = FilterMatrix::new(2);
    m.set(0, 0, cal_ir(1, 0.7, 0.15));
    m.set(1, 1, cal_ir(2, 0.7, 0.15));
    m.set(0, 1, cal_ir(3, 0.0, 0.05));
    ConvIrs::Matrix(m)
}

/// Run `a` for longer than its IR (and a partial block on the grid), hand
/// it to `b`, then both play the same input.
fn continues(what: &str, mut a: Chain, mut b: Chain) {
    for k in 0..50 {
        play(&mut a, k);
    }
    assert!(
        b.inherit_filter_state(&mut a, usize::MAX),
        "{what}: handed over"
    );
    for k in 50..100 {
        assert_eq!(play(&mut a, k), play(&mut b, k), "{what}: block {k}");
    }
}

#[test]
fn a_chain_that_takes_over_plays_on_bit_for_bit() {
    let workers = pool();
    for (what, irs) in [("per channel", per_channel()), ("matrix", matrix())] {
        continues(what, chain(3.0, &irs, None), chain(3.0, &irs, None));
        continues(
            &format!("{what}, on workers"),
            chain(3.0, &irs, Some(&workers)),
            chain(3.0, &irs, Some(&workers)),
        );
    }
    // A stereo amp whose chassis takes the worker splits a matrix chain
    // that otherwise runs whole: the room history moves either way.
    let amp = || {
        let mut config = config(3.0);
        let system = audivane_protocol::harmonics_system("set_amp_cathode_bias").unwrap();
        config.harmonics = Some(system.to_config());
        let mut c = chain_with(config, &matrix(), None, BLOCK);
        assert!(c.attach_workers(&workers));
        c
    };
    let plain = || chain(3.0, &matrix(), Some(&workers));
    for (what, make_old, make_new) in [
        (
            "whole to split",
            &plain as &dyn Fn() -> Chain,
            &amp as &dyn Fn() -> Chain,
        ),
        ("split to whole", &amp, &plain),
    ] {
        let mut old = make_old();
        play(&mut old, 0);
        assert!(
            make_new().inherit_filter_state(&mut old, usize::MAX),
            "{what}"
        );
        assert!(make_new().take_input_filter_state(&mut old), "{what}");
    }
}

#[test]
fn moving_input_filters_preserves_the_room_tail_bit_for_bit() {
    let workers = pool();
    let make = |db, irs: &ConvIrs, lanes: Option<&Arc<LanePool>>| {
        let mut config = config(db);
        config.dc_block = Some(DcBlockConfig::default());
        chain_with(config, irs, lanes, BLOCK)
    };
    for irs in [per_channel(), matrix()] {
        for lanes in [None, Some(&workers)] {
            let mut old = make(3.0, &irs, lanes);
            let mut new = make(3.0, &irs, lanes);
            let mut reference = make(3.0, &irs, lanes);
            for block in 0..50 {
                play(&mut old, block);
                play(&mut reference, block);
            }
            let mut edited = make(6.0, &irs, lanes);
            assert!(!edited.take_input_filter_state(&mut old));
            assert!(new.take_input_filter_state(&mut old));
            assert!(
                new.dc_block_mut()
                    .unwrap()
                    .inherit_state(old.dc_block().unwrap())
            );
            for block in 50..60 {
                assert_eq!(play(&mut new, block), play(&mut reference, block));
            }
        }
    }
}

/// Two taps of +-1.9 20 ms apart (a null at 1 kHz), the preamp from 0 to
/// -12 dB. A 10 ms fade at the convolution's input would pass the null's
/// (zero) output by about a tap's height times the change (1.28 FS for a
/// 0.9 FS tone): the bound takes it over only with its longest fade
/// (500 ms), and refuses a mute (the edit warms a new chain up). A small
/// edit on the same IR takes the shortest fade; these edits on a
/// calibration-like one take over within 500 ms.
#[test]
fn the_fade_bound_decides_the_takeover() {
    let preamp = |db: f64| {
        let mut c = config(3.0);
        c.eq.as_mut().unwrap().preamp_db = db;
        c.eq.as_mut().unwrap().bands.clear();
        c
    };
    let mut far = vec![0.0; 2_000];
    far[0] = 1.9;
    far[960] = -1.9;
    let far = ConvIrs::Channels(vec![far]);
    let run = |irs: &ConvIrs, a: ChainConfig, b: ChainConfig| {
        let mut old = chain_with(a, irs, None, BLOCK);
        for k in 0..10 {
            play(&mut old, k);
        }
        let mut new = chain_with(b, irs, None, BLOCK);
        new.take_over_upstream(&mut old, usize::MAX)
            .then(|| new.upstream_fade())
    };
    let big = run(&far, preamp(0.0), preamp(-12.0)).expect("taken over");
    eprintln!("far taps, preamp -12 dB: fade {big:?}");
    assert_eq!(big.map(|f| f.0), Some(24_000), "the longest fade");
    assert_eq!(
        run(&far, preamp(0.0), preamp(-200.0)),
        None,
        "a mute refused"
    );
    let small = run(&far, preamp(0.0), preamp(-0.2)).expect("a small edit takes over");
    eprintln!("far taps, preamp -0.2 dB: fade {small:?}");
    assert_eq!(small.map(|f| f.0), Some(480));
    let ms = |frames: usize| frames as f64 * 1000.0 / f64::from(RATE);
    for (what, a, b) in [
        ("band step 3 to 9 dB", config(3.0), config(9.0)),
        ("drag step 3 to 3.5 dB", config(3.0), config(3.5)),
        ("preamp 0 to -12 dB", preamp(0.0), preamp(-12.0)),
    ] {
        let (len, bound) = run(&cal_matrix(), a, b)
            .expect("taken over")
            .expect("a fade");
        eprintln!(
            "calibration, {what}: fade {:.1} ms, bound {bound:.3} FS",
            ms(len)
        );
        assert!(bound <= 0.125);
        assert!(ms(len) <= 500.0);
    }
    // A drag step's fade is the edited band's own (five of its time
    // constants), as on a delay without any bound: the IR adds nothing.
    let mut delay = vec![0.0; TAPS];
    delay[1_440] = 0.7;
    let delay = ConvIrs::Channels(vec![delay]);
    let fade = |irs: &ConvIrs| run(irs, config(3.0), config(3.5)).unwrap().unwrap().0;
    assert_eq!(fade(&cal_matrix()), fade(&delay));
}

/// A reset while a channel worker is late (its lane still out, the
/// pipeline stalled): that lane's convolver was not cleared, so the
/// pipeline is not marked clean, and the reset when the lane is back
/// clears it. Silence in after it plays silence out on both channels (the
/// late block's 0.75 FS does not come back).
/// A measured binaural set at [`RATE`]: four short responses, distinct per
/// path.
fn binaural_set() -> BinauralSet {
    let response = |seed: u64| {
        let mut s = seed;
        (0..256)
            .map(|i| lcg(&mut s) * 0.2 * (-(i as f64) / 60.0).exp())
            .collect()
    };
    let pos = |az: f64| BinauralPosition {
        azimuth_deg: az,
        elevation_deg: 0.0,
        requested_azimuth_deg: az,
        requested_elevation_deg: 0.0,
        distance_deg: 0.0,
        distance_m: 1.4,
    };
    BinauralSet {
        irs: [response(11), response(12), response(13), response(14)],
        sample_rate: RATE,
        left: pos(30.0),
        right: pos(-30.0),
        source: "test".into(),
        note: None,
    }
}

/// A chain running measured responses, with `irs` as the room convolution
/// (none without).
fn binaural_chain(irs: Option<&ConvIrs>) -> Chain {
    binaural_chain_width(irs, CrossfeedConfig::default().width)
}

/// [`binaural_chain`] at stereo width `width`.
fn binaural_chain_width(irs: Option<&ConvIrs>, width: f64) -> Chain {
    binaural_chain_with(
        irs,
        CrossfeedConfig {
            width,
            ..Default::default()
        },
    )
}

fn binaural_chain_with(irs: Option<&ConvIrs>, crossfeed: CrossfeedConfig) -> Chain {
    let mut config = config(0.0);
    if irs.is_none() {
        config.convolution.clear();
    }
    let config = ChainConfig {
        crossfeed: Some(CrossfeedConfig {
            enabled: true,
            mode: CrossfeedMode::Binaural,
            ..crossfeed
        }),
        ..config
    };
    Chain::try_new_with_binaural(
        ChainSpec {
            config,
            sample_rate: RATE,
            channels: 2,
            max_block: BLOCK,
            irs: irs.cloned(),
        },
        Some(binaural_set()),
    )
    .unwrap()
}

/// A block of interleaved silence.
fn silence() -> Vec<f32> {
    vec![0.0; 2 * BLOCK]
}

/// Run one block of `frames` (interleaved) through `c`.
fn render(c: &mut Chain, frames: &[f32]) -> Vec<i32> {
    assert!(frames.len() <= 2 * BLOCK);
    let mut out = vec![0i32; frames.len()];
    let mut gain = StereoGainRamp::unity(RATE);
    c.process_f32_with_gain(frames, &mut out, &mut gain);
    out
}

/// One block with an impulse in both channels, then silence.
fn impulse() -> Vec<f32> {
    let mut v = silence();
    v[0] = 0.5;
    v[1] = 0.5;
    v
}

#[test]
fn a_measured_crossfeeds_state_takes_the_handover_budget() {
    // The responses' own history is a convolution: over the copy budget the
    // swap starts the stage fresh (and warms the chain up for its tail),
    // under it the chain plays on as the old one does.
    let mut old = binaural_chain(None);
    render(&mut old, &impulse());
    let bytes = binaural_chain(None).conv_state_bytes();
    assert!(bytes > 0, "a measured stage has state to copy");

    let mut under = binaural_chain(None);
    assert!(under.inherit_filter_state(&mut old, bytes), "under budget");
    let (a, b) = (render(&mut old, &silence()), render(&mut under, &silence()));
    assert!(a.iter().any(|&x| x != 0), "the tail rings on");
    assert_eq!(a, b, "the inherited stage plays the tail too");

    // A new pair: the first tail has played out.
    let mut old = binaural_chain(None);
    render(&mut old, &impulse());
    let mut over = binaural_chain(None);
    assert!(
        !over.inherit_filter_state(&mut old, bytes - 1),
        "over budget: not handed over (the chain warms up for the tail)"
    );
    let a = render(&mut old, &silence());
    assert!(a.iter().any(|&x| x != 0), "the tail rings on");
    let b = render(&mut over, &silence());
    assert!(b.iter().all(|&x| x == 0), "nothing was copied: no tail");
}

#[test]
fn a_room_convolution_and_measured_responses_hand_over_together() {
    // Both fit: the room convolution and the responses come over, bit for
    // bit; one byte less and neither does (the crossfeed's bytes are part of
    // the budget, so they never starve the convolution's own handover).
    let irs = matrix();
    let mut old = binaural_chain(Some(&irs));
    for k in 0..8 {
        play(&mut old, k);
    }
    let bytes = binaural_chain(Some(&irs)).conv_state_bytes();

    let mut under = binaural_chain(Some(&irs));
    assert!(under.inherit_filter_state(&mut old, bytes), "both fit");
    let mut over = binaural_chain(Some(&irs));
    let mut unreached = binaural_chain(Some(&irs));
    for k in 0..8 {
        play(&mut unreached, k);
    }
    assert!(
        !over.inherit_filter_state(&mut unreached, bytes - 1),
        "over budget: neither stage is handed over"
    );
    for k in 8..12 {
        let want = play(&mut old, k);
        assert_eq!(play(&mut under, k), want, "under budget, block {k}");
        assert_ne!(
            play(&mut over, k),
            play(&mut unreached, k),
            "over budget, block {k}: the convolution started fresh"
        );
    }
}

/// The worker is held (gated, not slept) through the block's deadline and
/// the reset, then released; the lane it brings back plays nothing.
#[test]
fn a_reset_while_a_worker_is_late_clears_its_lane_when_back() {
    use crate::worker_gate::{pausable_pool, worker_fence};

    const LONG: usize = 2_048;
    let mut delta = vec![0.0; 4_096];
    delta[0] = 1.0;
    let irs = ConvIrs::Channels(vec![delta]);
    let (workers, armed, release) = pausable_pool();
    let mut c = chain_with(config(0.0), &irs, Some(&workers), LONG);
    let mut out = vec![0i32; 2 * LONG];
    let mut gain = StereoGainRamp::unity(RATE);
    worker_fence(&workers, 0, Some(armed));
    workers.set_min_wait(Duration::ZERO);
    c.process_f32_with_gain(&vec![0.75; 2 * LONG], &mut out, &mut gain);
    assert_eq!(c.worker_late_blocks(), 1, "the worker missed the block");
    assert!(!workers.is_idle(0));
    c.reset();
    drop(release);
    // The late job, queued ahead of the fence, is back.
    worker_fence(&workers, 0, None);
    workers.set_min_wait(Duration::from_secs(60));
    let mut peak = [0i32; 2];
    for _ in 0..4 {
        c.process_f32_with_gain(&vec![0.0; 2 * LONG], &mut out, &mut gain);
        for (i, &x) in out.iter().enumerate() {
            peak[i % 2] = peak[i % 2].max(x.abs());
        }
    }
    assert_eq!(peak, [0, 0], "what the late lane had came back");
}

/// A unity IR, a full-scale 20 Hz tone and a Q 30 bell at 20 Hz edited
/// from -12 to -13 dB. The edited section starts from empty state and rings
/// for seconds (its poles' time constant 0.23 s: a cut's poles sit at about
/// `Q A`, `A` its amplitude, 0.47): faded in at once it took the output to
/// 0.511 FS against settled 0.251 and 0.224. The takeover holds the old
/// stages (the fade's weight exactly 0) for the section's settling time
/// (6.9 time constants, to -60 dB: 1.56 s), then ramps: the output never
/// passes both settings' by more than the bound, and is the old chain's,
/// bit for bit, through the hold.
#[test]
fn a_cold_section_settles_before_it_is_faded_in() {
    const LONG: usize = 2_048;
    let hz = 20.0;
    let irs = ConvIrs::Channels(vec![vec![1.0]]);
    let bell = |gain_db: f64| {
        let mut c = config(0.0);
        let eq = c.eq.as_mut().unwrap();
        eq.preamp_db = 0.0;
        eq.bands = vec![Band {
            kind: FilterType::Peaking,
            freq_hz: hz,
            gain_db,
            q: 30.0,
            enabled: true,
        }];
        chain_with(c, &irs, None, LONG)
    };
    let tone = |k: usize| -> Vec<f32> {
        (k * LONG..(k + 1) * LONG)
            .flat_map(|n| {
                [(std::f64::consts::TAU * hz * n as f64 / f64::from(RATE)).cos() as f32; 2]
            })
            .collect()
    };
    let render = |c: &mut Chain, k: usize| {
        let mut out = vec![0i32; 2 * LONG];
        let mut gain = StereoGainRamp::unity(RATE);
        c.process_f32_with_gain(&tone(k), &mut out, &mut gain);
        out
    };
    let peak = |o: &[i32]| {
        o.iter().fold(0.0f64, |m, &x| {
            m.max((f64::from(x) / 2_147_483_648.0).abs())
        })
    };
    let (mut old, mut twin, mut settled) = (bell(-12.0), bell(-12.0), bell(-13.0));
    // 160 blocks, 6.8 s: both settled.
    for k in 0..160 {
        render(&mut old, k);
        render(&mut twin, k);
        render(&mut settled, k);
    }
    let mut new = bell(-13.0);
    assert!(new.take_over_upstream(&mut old, usize::MAX));
    let hold = new.upstream_hold();
    let (len, bound) = new.upstream_fade().unwrap();
    let s = |f: usize| f as f64 / f64::from(RATE);
    assert!((1.5..1.65).contains(&s(hold)), "hold {} s", s(hold));
    let (mut got, mut refs) = (0.0f64, 0.0f64);
    for k in 160..160 + (hold + len).div_ceil(LONG) + 40 {
        let (x, a, b) = (
            render(&mut new, k),
            render(&mut twin, k),
            render(&mut settled, k),
        );
        if (k + 1 - 160) * LONG <= hold {
            assert_eq!(x, a, "block {k}: the hold plays the old chain");
        }
        got = got.max(peak(&x));
        refs = refs.max(peak(&a)).max(peak(&b));
    }
    eprintln!(
        "cold 20 Hz Q 30 section: hold {:.2} s, ramp {:.0} ms, bound {bound:.4}, peak {got:.4} FS \
         against the settings' {refs:.4}",
        s(hold),
        1000.0 * s(len)
    );
    assert!(got <= refs + bound + 0.01, "{got} over {refs} + {bound}");
}

#[test]
fn a_width_change_keeps_a_measured_crossfeeds_tail() {
    // Only the width moved: the convolvers' history carries over, so the
    // swap reports the handover (no warm-up for the tail) and the tail
    // rings on in the new chain.
    let mut old = binaural_chain(None);
    render(&mut old, &impulse());
    let mut wider = binaural_chain_width(None, 1.5);
    assert!(
        wider.inherit_filter_state(&mut old, usize::MAX),
        "a width change is handed over"
    );
    let b = render(&mut wider, &silence());
    assert!(b.iter().any(|&x| x != 0), "the tail rings on");
}

#[test]
fn an_over_budget_binaural_takeover_uses_the_normal_warmup() {
    let room = ConvIrs::Channels(vec![vec![1.0]]);
    let mut old = binaural_chain(Some(&room));
    render(&mut old, &impulse());
    let mut wider = binaural_chain_width(Some(&room), 1.5);
    assert!(
        !wider.take_over_upstream(&mut old, 0),
        "the upstream fade must not start a cold binaural stage"
    );
    assert!(
        !wider.inherit_filter_state(&mut old, 0),
        "the ordinary swap must warm the binaural tail"
    );
    let mut within_budget = binaural_chain_width(Some(&room), 1.5);
    let budget = within_budget.conv_state_bytes();
    assert!(
        within_budget.take_over_upstream(&mut old, budget),
        "a short room filter still takes over when the measured history fits"
    );
}

#[test]
fn a_refused_binaural_takeover_does_not_copy_the_tail() {
    let mut room = vec![0.0; 2_000];
    room[0] = 1.9;
    room[960] = -1.9;
    let room = ConvIrs::Channels(vec![room]);
    let mut old = binaural_chain(Some(&room));
    render(&mut old, &impulse());
    let mut wider = binaural_chain_width(Some(&room), 1.5);
    let budget = wider.conv_state_bytes();
    assert!(
        !wider.take_over_upstream(&mut old, budget),
        "the room fade bound refuses this width edit"
    );

    let mut after_refusal = (0..4).flat_map(|_| render(&mut wider, &silence()));
    assert!(
        after_refusal.all(|sample| sample == 0),
        "the refusal must leave the measured response's history untouched"
    );
}

#[test]
fn ear_trim_keeps_only_compatible_history_within_budget() {
    let mut room = vec![0.0; 3 * BLOCK + 1];
    room[0] = 0.5;
    room[3 * BLOCK] = 0.25;
    let room = ConvIrs::Channels(vec![room]);
    let trimmed = || {
        binaural_chain_with(
            Some(&room),
            CrossfeedConfig {
                binaural_left_trim_db: 6.0,
                binaural_right_trim_db: -3.0,
                ..Default::default()
            },
        )
    };
    let mut old = binaural_chain(Some(&room));
    let mut under = trimmed();
    let mut over = trimmed();
    let mut reference = trimmed();
    let mut late = silence();
    late[2 * BLOCK - 2] = 0.25;
    late[2 * BLOCK - 1] = 0.25;
    render(&mut old, &late);
    render(&mut reference, &late);
    let budget = under.conv_state_bytes();

    // Even when the measured history fits, the room hears different input.
    assert!(!under.inherit_filter_state(&mut old, budget));
    assert!(!over.inherit_filter_state(&mut old, budget - 1));
    let tail = |chain: &mut Chain| {
        (0..6)
            .flat_map(|_| render(chain, &silence()))
            .collect::<Vec<_>>()
    };
    let want = tail(&mut reference);
    assert!(want.iter().any(|&x| x != 0));
    assert_eq!(
        tail(&mut under),
        want,
        "the late input is still in the measured stage"
    );
    assert!(
        tail(&mut over).iter().all(|&x| x == 0),
        "over budget starts cold"
    );
    assert!(
        tail(&mut old).iter().any(|&x| x != 0),
        "the outgoing tail still plays"
    );

    // Once the measured response has played out, only the old room can
    // still ring. Its pre-trim history must stay with the outgoing chain.
    render(&mut old, &impulse());
    render(&mut old, &silence());
    let mut incoming = trimmed();
    assert!(!incoming.inherit_filter_state(&mut old, budget));
    assert!(tail(&mut incoming).iter().all(|&x| x == 0));
    assert!(tail(&mut old).iter().any(|&x| x != 0));
}

#[test]
fn a_long_room_null_refuses_the_trim_fade_and_serial_move() {
    let delay = RATE as usize / 10;
    let mut ir = vec![0.0; delay + 1];
    ir[0] = 0.5;
    ir[delay] = -0.5;
    let room = ConvIrs::Channels(vec![ir]);
    let build = |left| {
        let mut config = config(0.0);
        config.eq = None;
        identity_binaural_chain(config, &room, left, 0.0)
    };
    // The taps cancel at either trim. A gain step in the room history
    // would expose one tap for 100 ms, adding about 0.75 FS at the peak.
    let cancelled = |samples: Vec<i32>| samples.iter().all(|s| s.unsigned_abs() <= 4);
    let (mut old, mut incoming, mut new_reference) = (build(0.0), build(12.0), build(12.0));
    let warm = incoming.tail_out_frames().div_ceil(BLOCK);
    for block in 0..warm {
        let input = tone_100_hz(block, 0.5);
        render(&mut old, &input);
        render(&mut new_reference, &input);
    }
    let budget = incoming.conv_state_bytes();
    assert!(!incoming.take_over_upstream(&mut old, budget));
    assert!(!incoming.take_input_filter_state(&mut old));
    assert!(!incoming.inherit_filter_state(&mut old, budget));
    for block in warm..2 * warm {
        let input = tone_100_hz(block, 0.5);
        assert!(cancelled(render(&mut old, &input)));
        assert!(cancelled(render(&mut new_reference, &input)));
        render(&mut incoming, &input);
    }
    assert!(cancelled(render(
        &mut incoming,
        &tone_100_hz(2 * warm, 0.5)
    )));
}

#[test]
fn a_trim_fade_keeps_the_scaled_eq_state_per_ear() {
    let room = ConvIrs::Channels(vec![vec![1.0]]);
    let build = |left, right| {
        let mut config = config(12.0);
        let band = &mut config.eq.as_mut().unwrap().bands[0];
        band.freq_hz = 100.0;
        band.q = 30.0;
        identity_binaural_chain(config, &room, left, right)
    };
    let (mut old, mut incoming, mut reference) =
        (build(0.0, 0.0), build(6.0, -3.0), build(6.0, -3.0));
    for block in 0..16 {
        let input = tone_100_hz(block, 0.1);
        render(&mut old, &input);
        render(&mut reference, &input);
    }
    assert!(!incoming.take_over_upstream(&mut old, 0));
    assert!(incoming.upstream_fade().is_none());
    assert!(incoming.take_over_upstream(&mut old, incoming.conv_state_bytes()));
    let (len, _) = incoming.upstream_fade().unwrap();
    assert_eq!(len, RATE as usize / 100);
    assert_eq!(incoming.upstream_hold(), 0);
    let transition_blocks = (incoming.latency_out_frames() + len).div_ceil(BLOCK);
    for block in 16..16 + transition_blocks {
        let input = tone_100_hz(block, 0.1);
        render(&mut incoming, &input);
        render(&mut reference, &input);
    }
    let input = tone_100_hz(16 + transition_blocks, 0.1);
    let actual = render(&mut incoming, &input);
    let expected = render(&mut reference, &input);
    assert!(
        actual
            .iter()
            .zip(expected)
            .all(|(&a, b)| a.abs_diff(b) <= 4)
    );
}

fn tone_100_hz(block: usize, amplitude: f64) -> Vec<f32> {
    (0..2 * BLOCK)
        .map(|i| {
            let phase = (block * BLOCK + i / 2) % (RATE as usize / 100);
            (amplitude * (std::f64::consts::TAU * phase as f64 * 100.0 / f64::from(RATE)).sin())
                as f32
        })
        .collect()
}

fn identity_binaural_chain(
    mut config: ChainConfig,
    room: &ConvIrs,
    left_trim: f64,
    right_trim: f64,
) -> Chain {
    config.crossfeed = Some(CrossfeedConfig {
        enabled: true,
        mode: CrossfeedMode::Binaural,
        binaural_left_trim_db: left_trim,
        binaural_right_trim_db: right_trim,
        ..Default::default()
    });
    Chain::try_new_with_binaural(
        ChainSpec {
            config,
            sample_rate: RATE,
            channels: 2,
            max_block: BLOCK,
            irs: Some(room.clone()),
        },
        Some(BinauralSet {
            irs: [vec![1.0], vec![0.0], vec![0.0], vec![1.0]],
            ..binaural_set()
        }),
    )
    .unwrap()
}

#[test]
fn a_fixed_ear_boost_increases_the_eq_edit_fade_allowance() {
    let mut ir = vec![0.0; 129];
    ir[0] = 0.75;
    ir[128] = -0.75;
    let room = ConvIrs::Channels(vec![ir]);
    let build = |preamp_db, left_trim_db| {
        let mut cfg = config(0.0);
        cfg.eq = Some(EqProfile {
            preamp_db,
            ..Default::default()
        });
        identity_binaural_chain(cfg, &room, left_trim_db, 0.0)
    };
    let attempt = |trim| {
        let mut old = build(0.0, trim);
        let mut new = build(audivane_dsp_core::math::db::lin_to_db(0.75), trim);
        new.take_over_upstream(&mut old, usize::MAX)
            .then(|| new.upstream_fade().unwrap().0)
    };
    let unity = attempt(0.0).unwrap();
    assert!(attempt(12.0).is_none_or(|boosted| boosted > unity));
}

#[test]
fn a_refused_trim_fade_keeps_the_eq_settled_with_copied_binaural_history() {
    let delay = RATE as usize / 2;
    let mut ir = vec![0.0; delay + 1];
    ir[0] = 0.5;
    ir[delay] = -0.5;
    let room = ConvIrs::Channels(vec![ir]);
    let build = |left| {
        let mut cfg = config(0.0);
        let eq = cfg.eq.as_mut().unwrap();
        eq.preamp_db = 0.0;
        let band = &mut eq.bands[0];
        band.kind = FilterType::Notch;
        band.freq_hz = 100.0;
        band.q = 22.0;
        identity_binaural_chain(cfg, &room, left, 0.0)
    };
    let (mut old, mut incoming) = (build(12.0), build(11.0));
    let warm = (incoming.tail_out_frames() + incoming.latency_out_frames()).div_ceil(BLOCK);
    let start = 4 * warm;
    for block in 0..start {
        render(&mut old, &tone_100_hz(block, 0.5));
    }
    let budget = incoming.conv_state_bytes();
    assert!(!incoming.take_over_upstream(&mut old, budget));
    assert!(!incoming.take_input_filter_state(&mut old));
    assert!(!incoming.inherit_filter_state(&mut old, budget));
    assert_eq!(incoming.settle_out_frames(), 0.0, "EQ is already settled");

    for block in start..start + warm {
        render(&mut incoming, &tone_100_hz(block, 0.5));
    }
    for block in start + warm..start + 2 * warm {
        let output = render(&mut incoming, &tone_100_hz(block, 0.5));
        assert!(output.iter().all(|sample| sample.unsigned_abs() < 536_870));
    }
}
