//! Playback of an admitted deck: the fault policy, the latch, the clamp
//! and the policy's rates.

use super::*;
use crate::harmonics::circuit::custom::fixtures;
use std::sync::OnceLock;

const RATE: f64 = 192_000.0;

/// The OTL fixture into 300 ohm, admitted at 192 kHz once for the module.
fn otl() -> (Deck, Arc<Ready>) {
    static READY: OnceLock<(Deck, Arc<Ready>)> = OnceLock::new();
    READY
        .get_or_init(|| {
            let deck = fixtures::otl().unwrap();
            let ready = verdict(&deck, &TerminalLoad::Resistor(300.0), RATE).unwrap();
            (deck, ready)
        })
        .clone()
}

/// Tests that register latches and call [`reset_latches`] run one at a
/// time: the registry is the process's.
pub(super) fn registry() -> std::sync::MutexGuard<'static, ()> {
    static REGISTRY: Mutex<()> = Mutex::new(());
    REGISTRY.lock().unwrap_or_else(|e| e.into_inner())
}

/// `latch` registered for status under a heard chain.
fn heard(latch: &Arc<Latch>) {
    register(latch, &Arc::new(CircuitCounts::default()));
}

fn player() -> Player {
    Player::new(&otl().1)
}

/// Two lanes sharing one latch, as a stage's.
fn pair() -> (Player, Player) {
    let (mut a, mut b) = (player(), player());
    let latch = Latch::new("amp", 2);
    a.share_latch(&latch, 0);
    b.share_latch(&latch, 1);
    (a, b)
}

/// Play `n` ticks of a 1 kHz sine at `level` (1: the input peak), each
/// tick's (output, how it ended).
fn play(p: &mut Player, n: usize, level: f64) -> Vec<(f64, Played)> {
    let w = std::f64::consts::TAU * 1000.0 / RATE;
    (0..n)
        .map(|t| p.sample(level * (w * t as f64).sin()))
        .collect()
}

#[test]
fn a_failed_run_of_a_window_faults_and_recovers() {
    let mut p = player();
    play(&mut p, 2000, 0.5);
    let held = p.held();
    p.force_ticks(Some(TickKind::Failed));
    // A failed tick holds the last safe output: nothing faults for a
    // window less one.
    for (y, played) in play(&mut p, WINDOW_TICKS - 1, 0.5) {
        assert_eq!(played, Played::Failed);
        assert_eq!(y, held);
    }
    assert_eq!(p.faults, 0);
    let (_, played) = p.sample(0.5);
    assert_eq!(played, Played::Fault);
    assert_eq!(p.faults, 1);
    assert!(!p.latched());
    // The fault fades to rest over 1 ms and re-enters through recovery.
    p.force_ticks(None);
    let fade = p.fade_len;
    let out = play(&mut p, fade, 0.5);
    assert!(out.iter().all(|&(_, played)| played != Played::Muted));
    let rest = p.rest / p.out_peak;
    assert!((out.last().unwrap().0 - rest).abs() < 1e-3 * held.abs().max(1.0));
    // Past the fault window it plays again, unlatched.
    let window = p.fault_window;
    let out = play(&mut p, window + 1000, 0.5);
    assert!(out.iter().all(|&(_, played)| played == Played::Solved));
    assert!(p.recovery.is_none() || out.last().unwrap().0 != rest);
    assert!(!p.latched());
}

#[test]
fn a_second_fault_within_100_ms_latches_both_lanes() {
    let _registry = registry();
    let (mut a, mut b) = pair();
    heard(&a.latch);
    play(&mut a, 2000, 0.5);
    play(&mut b, 2000, 0.5);
    a.force_ticks(Some(TickKind::Failed));
    play(&mut a, WINDOW_TICKS, 0.5);
    assert_eq!(a.faults, 1);
    assert!(!a.latched());
    // Within the window: a second run of failed ticks latches.
    play(&mut a, WINDOW_TICKS, 0.5);
    assert_eq!(a.faults, 2);
    assert!(a.latched() && b.latched());
    assert_eq!(
        Latched::of(a.latch.lanes[0].load(Ordering::Relaxed)),
        Some(Latched::RepeatedFault)
    );
    // Both lanes fade to zero within 1 ms and stay silent, without
    // solving.
    a.force_ticks(None);
    let iters = b.stats.iters;
    for p in [&mut a, &mut b] {
        let out = play(p, 2 * p.fade_len + 10, 1.0);
        assert!(out.iter().all(|o| o.1 == Played::Muted));
        assert!(
            out[p.fade_len..].iter().all(|o| o.0 == 0.0),
            "{:?}",
            &out[..4]
        );
    }
    assert_eq!(b.stats.iters, iters);
    // A stream reset (the stage's restore) keeps the latch: the lanes
    // restart still muted.
    a.restart();
    b.restart();
    assert!(a.latched() && b.latched());
    for p in [&mut a, &mut b] {
        assert!(play(p, 100, 0.5).iter().all(|o| o.1 == Played::Muted));
    }
    // The reset call clears it and the lanes play again.
    assert!(reset_latches() >= 1);
    assert!(!a.latched() && !b.latched());
    for p in [&mut a, &mut b] {
        assert!(play(p, 100, 0.5).iter().all(|o| o.1 == Played::Solved));
    }
}

#[test]
fn a_runaway_latches_at_once() {
    let (mut a, mut b) = pair();
    play(&mut a, 2000, 0.5);
    let from = a.held();
    a.force_ticks(Some(TickKind::Runaway));
    let (y, played) = a.sample(0.5);
    assert_eq!(played, Played::Muted);
    assert_eq!(a.faults, 1);
    assert!(a.latched() && b.latched());
    // The fade starts from the last safe output.
    assert_eq!(y, from);
    let (_, played) = b.sample(0.5);
    assert_eq!(played, Played::Muted);
    let lanes = &a.latch.lanes;
    assert_eq!(
        Latched::of(lanes[0].load(Ordering::Relaxed)),
        Some(Latched::Runaway)
    );
    assert_eq!(
        Latched::of(lanes[1].load(Ordering::Relaxed)),
        Some(Latched::OtherChannel)
    );
}

/// The player holds every output inside its ceiling while it solves
/// hostile input (overdrive, steps, non-finite input as silence), fades
/// included.
#[test]
fn the_player_holds_its_ceiling() {
    let mut p = player();
    p.ceiling = 0.1 * p.out_peak;
    let bound = p.bound();
    let w = std::f64::consts::TAU * 1000.0 / RATE;
    // The input at tick `t` for angular step `w`.
    type Input = fn(usize, f64) -> f64;
    let inputs: [(&str, Input); 5] = [
        ("4x sine", |t, w| 4.0 * (w * t as f64).sin()),
        ("4x steps", |t, _| if t % 400 < 200 { 4.0 } else { -4.0 }),
        ("NaN", |_, _| f64::NAN),
        ("infinity", |_, _| f64::INFINITY),
        ("NaN bursts", |t, w| {
            if t % 64 < 8 {
                f64::NAN
            } else {
                (w * t as f64).sin()
            }
        }),
    ];
    for (name, x) in inputs {
        // Each input from a fresh lane, so it solves rather than plays
        // an earlier input's latch.
        p.reset();
        let mut solved = 0;
        for t in 0..4000 {
            let (y, played) = p.sample(x(t, w));
            solved += usize::from(played == Played::Solved);
            assert!(y.is_finite() && y.abs() <= bound + 1e-12, "{name}: {y}");
        }
        assert!(solved > 2000, "{name}: {solved} ticks solved");
        assert!(!p.latched(), "{name}");
    }
    p.reset();
    p.force_ticks(Some(TickKind::Runaway));
    for (y, _) in play(&mut p, 1000, 8.0) {
        assert!(y.abs() <= bound + 1e-12, "{y}");
    }
}

#[test]
fn protected_player_matches_the_same_solver_fed_only_limited_samples() {
    let (_, ready) = otl();
    let mut player = Player::new(&ready);
    player.bounded = true;
    let mut reference = Player::new(&ready);
    let peak = player.in_peak;
    let mut limited = 0;
    for t in 0..4096 {
        let x = 16.0 * (std::f64::consts::TAU * 6000.0 * t as f64 / RATE).sin();
        let drive = super::super::gate::bounded_drive(x * peak, peak);
        limited += u64::from((x * peak).abs() > peak);
        let (a, played) = player.sample(x);
        let (b, expected) = reference.sample(drive / peak);
        assert_eq!(played, expected);
        assert!((a - b).abs() < 1e-8);
    }
    assert_eq!(player.bounded_ticks(), limited);
    assert_eq!(reference.bounded_ticks(), 0);
    assert!((player.peak_attenuation_db() - 20.0 * (16.0f64 / 1.25).log10()).abs() < 1e-9);
    assert!(player.sample(f64::MAX).0.is_finite());
    assert!(player.peak_attenuation_db().is_finite());
    let count = player.bounded_ticks();
    assert!(player.sample(f64::NAN).0.is_finite());
    assert_eq!(player.bounded_ticks(), count);
}
