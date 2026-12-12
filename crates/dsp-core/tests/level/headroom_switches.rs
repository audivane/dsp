//! One virtual DAC headroom per output through chain swaps
//! ([`audivane_dsp_core::output::dac_headroom`]).
//!
//! An output learns the music's need once and every chain it plays reads
//! it: A/B on and off, a rebuild, an EQ edit, a volume position change and
//! a preset load, in every volume position, with plain and Harmonics sides
//! and with the balance off centre. Across each switch:
//!
//! - the learned need is the same before and after;
//! - no sample exceeds the higher of the old and new steady levels;
//! - where the new rule cuts less (a plain cut becomes a cut given back by
//!   the volume), the level rises no faster than the slow fall
//!   ([`audivane_dsp_core::output::dac_headroom::SWITCH_FALL_SECONDS`]).
//!
//! The switch here is a hard cut after the new chain warmed up inaudibly:
//! stricter than the daemon's crossfade.

use audivane_dsp_core::chain::{AbChain, Chain, ChainSpec, Side};
use audivane_dsp_core::level::ab_level::AbLevel;
use audivane_dsp_core::level::gain::StereoGainRamp;
use audivane_dsp_core::output::dac_headroom::{DacHeadroom, SWITCH_FALL_SECONDS};
use audivane_dsp_core::output::dither::ClipStats;
use audivane_protocol::ipc::AbHeadroom;
use audivane_protocol::{
    Band, ChainConfig, DitherKind, EqProfile, FilterType, HarmonicsVolumePosition, LimiterMode,
    harmonics_system,
};
use std::sync::Arc;

const FS: u32 = 48_000;
const BLOCK: usize = 96;
/// Blocks per second.
const PER_S: usize = FS as usize / BLOCK;

fn eq(boost_db: f64, band_db: f64) -> Option<EqProfile> {
    Some(EqProfile {
        preamp_db: boost_db,
        bands: vec![Band {
            kind: FilterType::Peaking,
            freq_hz: 3_000.0,
            gain_db: band_db,
            q: 1.0,
            enabled: true,
        }],
        ..EqProfile::default()
    })
}

fn plain(boost_db: f64) -> ChainConfig {
    let mut c = ChainConfig::neutral();
    c.output.dither = DitherKind::None;
    c.output.bits = 32;
    c.limiter.mode = LimiterMode::AutoHeadroom;
    c.limiter.ceiling_dbfs = -1.5;
    c.eq = eq(boost_db, 0.0);
    c
}

fn harmonics(system: &str, boost_db: f64, position: &HarmonicsVolumePosition) -> ChainConfig {
    let mut c = plain(boost_db);
    let mut h = harmonics_system(system).unwrap().to_config();
    h.enabled = true;
    h.volume_position = position.clone();
    c.harmonics = Some(h);
    c
}

fn spec(config: ChainConfig) -> ChainSpec {
    ChainSpec {
        config,
        sample_rate: FS,
        channels: 2,
        max_block: BLOCK,
        irs: None,
    }
}

/// What an output plays.
enum Playing {
    Single(Box<Chain>),
    Ab(Box<AbChain>),
}

impl Playing {
    fn single(c: ChainConfig) -> Self {
        Self::Single(Box::new(Chain::new(spec(c))))
    }

    /// A/B on with side A selected.
    fn ab(a: ChainConfig, b: ChainConfig) -> Self {
        Self::ab_with(a, b, AbHeadroom::Auto)
    }

    /// [`Self::ab`] with the pair's headroom `headroom`.
    fn ab_with(a: ChainConfig, b: ChainConfig, headroom: AbHeadroom) -> Self {
        let level = AbLevel {
            headroom,
            ..AbLevel::fixed(0.0)
        };
        let mut ab = AbChain::new(spec(a), spec(b), level).unwrap();
        ab.select(Side::A, 0);
        Self::Ab(Box::new(ab))
    }

    fn attach(&mut self, store: &Arc<DacHeadroom>) {
        match self {
            Self::Single(c) => c.attach_headroom(store),
            Self::Ab(ab) => ab.attach_headroom(store),
        }
    }

    fn set_learning(&mut self, on: bool) {
        match self {
            Self::Single(c) => c.set_learning(on),
            Self::Ab(ab) => ab.set_learning(on),
        }
    }

    fn set_knob(&mut self, db: f64) {
        match self {
            Self::Single(c) => c.set_harmonics_master_volume(db),
            Self::Ab(ab) => ab.set_harmonics_master_volume(db),
        }
    }

    fn play(&mut self, x: &[f32], gain: &mut StereoGainRamp, tap: &mut [f32]) -> ClipStats {
        let mut out = [0i32; BLOCK * 2];
        match self {
            Self::Single(c) => c.process_f32_with_gain_tapped(x, &mut out, gain, Some(tap)),
            Self::Ab(ab) => ab.process_f32_with_gain_tapped(x, &mut out, gain, Some(tap)),
        }
    }
}

/// One block of a 1 kHz sine at `left` and `right`.
fn sine(left: f32, right: f32) -> Vec<f32> {
    (0..BLOCK)
        .flat_map(|i| {
            let s = (std::f32::consts::TAU * (i % 48) as f32 / 48.0).sin();
            [left * s, right * s]
        })
        .collect()
}

fn peaks(tap: &[f32]) -> [f64; 2] {
    let mut p = [0.0_f64; 2];
    for (i, x) in tap.iter().enumerate() {
        p[i % 2] = p[i % 2].max(f64::from(x.abs()));
    }
    p
}

fn db(x: f64) -> f64 {
    20.0 * x.log10()
}

/// The steady level and the need before and after a switch, and each
/// block's peaks after it.
struct Switched {
    need_before: [f64; 2],
    need_after: [f64; 2],
    old: [f64; 2],
    new: [f64; 2],
    after: Vec<[f64; 2]>,
}

/// Play `from` on an output (knob `knob_db`, balance `balance_db`): hot
/// material to learn a need, then a steady quiet tone; warm `to` up
/// inaudibly next to it, switch, and play the tone on `to`.
fn switch(from: Playing, to: Playing, knob_db: f64, balance_db: f64, hot: [f32; 2]) -> Switched {
    let store = DacHeadroom::new_shared();
    let mut gain = StereoGainRamp::unity(FS);
    gain.set_volume_targets(knob_db, balance_db, false, false, false, false);
    let mut tap = vec![0.0_f32; BLOCK * 2];
    let (hot, quiet) = (sine(hot[0], hot[1]), sine(0.05, 0.05));
    let mut from = from;
    from.attach(&store);
    from.set_knob(knob_db);
    for _ in 0..PER_S / 4 {
        from.play(&quiet, &mut gain, &mut tap);
    }
    for _ in 0..PER_S / 4 {
        from.play(&hot, &mut gain, &mut tap);
    }
    // Long enough for the limiter's release and the amp's recovery.
    for _ in 0..PER_S * 2 / 3 {
        from.play(&quiet, &mut gain, &mut tap);
    }
    let old = peaks(&tap);
    let need_before = [store.need_db(0), store.need_db(1)];
    let mut to = to;
    to.attach(&store);
    to.set_knob(knob_db);
    to.set_learning(false);
    let mut scratch = vec![0.0_f32; BLOCK * 2];
    for _ in 0..PER_S / 10 {
        let mut g = gain;
        to.play(&quiet, &mut g, &mut scratch);
        from.play(&quiet, &mut gain, &mut tap);
    }
    assert_eq!(
        [store.need_db(0), store.need_db(1)],
        need_before,
        "warming the replacement changed the store"
    );
    to.set_learning(true);
    let mut after = Vec::new();
    for _ in 0..PER_S * 6 / 5 {
        to.play(&quiet, &mut gain, &mut tap);
        after.push(peaks(&tap));
    }
    Switched {
        need_before,
        need_after: [store.need_db(0), store.need_db(1)],
        old,
        new: *after.last().unwrap(),
        after,
    }
}

impl Switched {
    fn check(&self, what: &str) {
        assert!(
            self.need_before[0] > 0.0 || self.need_before[1] > 0.0,
            "{what}: no need learnt {:?}",
            self.need_before
        );
        assert_eq!(self.need_before, self.need_after, "{what}: the need moved");
        for c in 0..2 {
            let top = self.old[c].max(self.new[c]) * 1.002;
            for (n, p) in self.after.iter().enumerate() {
                assert!(
                    p[c] <= top,
                    "{what}: channel {c} block {n} at {:.2} dBFS over {:.2} (old {:.2}, new {:.2})",
                    db(p[c]),
                    db(top),
                    db(self.old[c]),
                    db(self.new[c])
                );
            }
            // A rise no faster than the slow fall (raised cosine in dB):
            // the share of the rise reached by time `t` stays under its
            // share of the fall, with a little slack for the amp.
            let rise = db(self.new[c]) - db(self.old[c]);
            if rise > 1.0 {
                for (n, p) in self.after.iter().enumerate() {
                    let t = (n as f64 / PER_S as f64 / SWITCH_FALL_SECONDS).min(1.0);
                    let allowed = rise * (0.5 - 0.5 * (std::f64::consts::PI * t).cos()) + 0.15;
                    let up = db(p[c]) - db(self.old[c]);
                    assert!(
                        up <= allowed,
                        "{what}: channel {c} up {up:.2} dB after {:.0} ms, allowed {allowed:.2} (rise {rise:.2})",
                        n as f64 * 1000.0 / PER_S as f64
                    );
                }
            }
        }
    }
}

#[cfg(feature = "qualification")]
fn positions() -> [HarmonicsVolumePosition; 4] {
    [
        HarmonicsVolumePosition::Digital,
        HarmonicsVolumePosition::pot(),
        HarmonicsVolumePosition::Device {
            device: "power".into(),
        },
        HarmonicsVolumePosition::AfterHarmonics,
    ]
}

/// The review's case (re-check 3): plain A and After Harmonics B at a -12
/// dB master learn a 5 dB need; A/B off must not raise A (it rose from -37
/// to -32 dBFS when the need went to a limiter that gave it back). And A/B
/// on after plain A learnt 7 dB alone must not raise A (it rose 7 dB).
#[test]
fn the_reviews_ab_cases_never_step_up() {
    let after = HarmonicsVolumePosition::AfterHarmonics;
    let s = switch(
        Playing::ab(plain(0.0), harmonics("set_amp", 6.0, &after)),
        Playing::single(plain(0.0)),
        -12.0,
        0.0,
        [0.89, 0.89],
    );
    s.check("A/B off, plain A, After Harmonics B, -12 dB");
    // The pair cut A by the whole need; alone, A's volume gives it back,
    // slowly.
    assert!(
        db(s.new[0]) - db(s.old[0]) > 3.0,
        "{:?} -> {:?}",
        s.old,
        s.new
    );
    let s = switch(
        Playing::single(plain(6.0)),
        Playing::ab(plain(6.0), harmonics("set_amp", 0.0, &after)),
        0.0,
        0.0,
        [0.89, 0.89],
    );
    s.check("A/B on after plain A learnt alone");
    assert!(s.need_before[0] >= 7.0, "{:?}", s.need_before);
}

/// The pair's headroom from Auto to a fixed 0 dB (re-check 4, P2: with a
/// learned 7 dB cut the level jumped from -27 to -20 dBFS, only Auto
/// played a switch's fall): the cut heard falls over the slow rise in every
/// mode, for a plain pair and one with a Harmonics side.
#[test]
fn a_fixed_headroom_pair_never_steps_up() {
    let fixed = AbHeadroom::Fixed { db: 0.0 };
    let mut limit = plain(6.0);
    limit.limiter.mode = LimiterMode::Limit;
    let s = switch(
        Playing::ab(limit.clone(), limit.clone()),
        Playing::ab_with(limit.clone(), limit.clone(), fixed),
        0.0,
        0.0,
        [0.89, 0.89],
    );
    s.check("Auto to a fixed 0 dB, plain sides");
    assert!(
        db(s.new[0]) - db(s.old[0]) > 3.0,
        "{:?} -> {:?}",
        s.old,
        s.new
    );
    let after = HarmonicsVolumePosition::AfterHarmonics;
    let mut h = harmonics("set_amp", 0.0, &after);
    h.limiter.mode = LimiterMode::Limit;
    let s = switch(
        Playing::ab(limit.clone(), h.clone()),
        Playing::ab_with(limit, h, fixed),
        0.0,
        0.0,
        [0.89, 0.89],
    );
    s.check("Auto to a fixed 0 dB, a Harmonics side");
}

/// One rule for the cut on both sides of a pair (re-check 4, P2): Digital
/// volume, 18 dB learned on the left, the balance 2 dB to the right, -12
/// dB master. The plain side cut 4 dB and the Harmonics side none (it
/// capped the need at 12 dB before taking the master off). Both now cut
/// 18 - 2 - 12 = 4 dB.
#[test]
fn both_sides_of_a_pair_cut_alike_with_the_balance() {
    let mut a = plain(0.0);
    a.limiter.mode = LimiterMode::Limit;
    let mut b = harmonics("set_amp", 0.0, &HarmonicsVolumePosition::Digital);
    b.limiter.mode = LimiterMode::Limit;
    let x = sine(0.02, 0.02);
    let mut tap = vec![0.0_f32; BLOCK * 2];
    let mut level = |need: f64, side: Side| {
        let Playing::Ab(mut ab) = Playing::ab(a.clone(), b.clone()) else {
            unreachable!()
        };
        ab.headroom_store().raise(0, need);
        ab.set_harmonics_master_volume(-12.0);
        ab.select(side, 0);
        let mut gain = StereoGainRamp::unity(FS);
        gain.set_volume_targets(-12.0, 2.0, false, false, false, false);
        let mut out = [0i32; BLOCK * 2];
        for _ in 0..PER_S / 2 {
            ab.process_f32_with_gain_tapped(&x, &mut out, &mut gain, Some(&mut tap));
        }
        peaks(&tap)[1]
    };
    for side in [Side::A, Side::B] {
        let cut = db(level(0.0, side)) - db(level(18.0, side));
        assert!(
            (cut - 4.0).abs() < 0.05,
            "side {side}: cut {cut:.2} dB, the rule says 4"
        );
    }
}

/// Run each transition off the same kind of learned output.
fn ab_on_and_off(position: HarmonicsVolumePosition, knob: f64, plain_learns: bool) {
    let (plain_boost, harmonics_boost) = if plain_learns { (6.0, 0.0) } else { (0.0, 6.0) };
    let p = plain(plain_boost);
    let h = harmonics("set_amp", harmonics_boost, &position);
    for (name, from, to) in [
        (
            "A/B on, plain A",
            Playing::single(p.clone()),
            Playing::ab(p.clone(), h.clone()),
        ),
        (
            "A/B off, plain A",
            Playing::ab(p.clone(), h.clone()),
            Playing::single(p.clone()),
        ),
        (
            "A/B off, Harmonics A",
            Playing::ab(h.clone(), p),
            Playing::single(h),
        ),
    ] {
        switch(from, to, knob, 0.0, [0.89, 0.89]).check(&format!(
            "{name}, {position:?}, knob {knob}, boosts {plain_boost}/{harmonics_boost}"
        ));
    }
}

#[test]
fn ab_on_and_off_never_step_up_digital() {
    ab_on_and_off(HarmonicsVolumePosition::Digital, 0.0, true);
}

#[test]
fn ab_on_and_off_never_step_up_pot() {
    ab_on_and_off(HarmonicsVolumePosition::pot(), -12.0, false);
}

#[test]
fn ab_on_and_off_never_step_up_device_pot() {
    ab_on_and_off(
        HarmonicsVolumePosition::Device {
            device: "power".into(),
        },
        0.0,
        false,
    );
}

#[test]
fn ab_on_and_off_never_step_up_after_harmonics() {
    ab_on_and_off(HarmonicsVolumePosition::AfterHarmonics, -12.0, true);
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_ab_on_and_off_never_step_up() {
    for position in positions() {
        for knob in [0.0, -12.0] {
            for plain_learns in [true, false] {
                ab_on_and_off(position.clone(), knob, plain_learns);
            }
        }
    }
}

#[test]
fn rebuilds_edits_and_preset_loads_never_step_up() {
    let after = HarmonicsVolumePosition::AfterHarmonics;
    let digital = HarmonicsVolumePosition::Digital;
    let original = harmonics("set_amp", 6.0, &after);
    let mut edited = original.clone();
    edited.eq = eq(6.0, 2.0);
    for (name, target) in [
        ("rebuild", original.clone()),
        ("EQ edit", edited),
        ("preset load", harmonics("class_d_amp", 6.0, &after)),
        (
            "After Harmonics to Digital",
            harmonics("set_amp", 6.0, &digital),
        ),
    ] {
        let s = switch(
            Playing::single(original.clone()),
            Playing::single(target),
            -12.0,
            0.0,
            [0.89, 0.89],
        );
        s.check(name);
        if name == "After Harmonics to Digital" {
            assert!(
                db(s.new[0]) - db(s.old[0]) > 1.0,
                "{name}: {:?} -> {:?}",
                s.old,
                s.new
            );
        }
    }
    assert_plain_eq_edit();
}

fn assert_plain_eq_edit() {
    let mut edited = plain(6.0);
    edited.eq = eq(6.0, 2.0);
    switch(
        Playing::single(plain(6.0)),
        Playing::single(edited),
        -6.0,
        0.0,
        [0.89, 0.89],
    )
    .check("plain EQ edit");
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_rebuilds_edits_and_preset_loads_never_step_up() {
    let positions = positions();
    for (k, position) in positions.iter().enumerate() {
        let original = harmonics("set_amp", 6.0, position);
        let mut edited = original.clone();
        edited.eq = eq(6.0, 2.0);
        let next = &positions[(k + 1) % positions.len()];
        for (name, target) in [
            ("rebuild", original.clone()),
            ("EQ edit", edited),
            ("position change", harmonics("set_amp", 6.0, next)),
            ("preset load", harmonics("class_d_amp", 6.0, position)),
        ] {
            switch(
                Playing::single(original.clone()),
                Playing::single(target),
                -12.0,
                0.0,
                [0.89, 0.89],
            )
            .check(&format!("{name}, {position:?}"));
        }
    }
    assert_plain_eq_edit();
}

/// Same output rebuilds keep the store itself. Reset and a separate
/// output each play the same quiet material as a fresh chain.
#[test]
fn a_rebuilt_pair_reuses_the_output_headroom_store() {
    let mut a = plain(0.0);
    a.limiter.mode = LimiterMode::Off;
    let mut b = a.clone();
    let mut eq = eq(0.0, 6.0).unwrap();
    eq.bands[0].freq_hz = 1_000.0;
    b.eq = Some(eq);
    let build = || {
        let mut ab = AbChain::new(
            spec(a.clone()),
            spec(b.clone()),
            AbLevel {
                headroom: AbHeadroom::Auto,
                ..AbLevel::fixed(0.0)
            },
        )
        .unwrap();
        ab.select(Side::B, 0);
        ab
    };
    let store = DacHeadroom::new_shared();
    let mut previous = build();
    previous.attach_headroom(&store);
    let loud = sine(0.9, 0.9);
    let quiet = sine(0.05, 0.05);
    let mut pcm = [0; BLOCK * 2];
    for _ in 0..PER_S / 4 {
        previous.process_f32(&loud, &mut pcm);
    }
    let need = store.max_need_db(2);
    assert_eq!(need, 5.5);
    let mut heard = |ab: &mut AbChain| {
        let mut gain = StereoGainRamp::unity(FS);
        let mut tap = [0.0; BLOCK * 2];
        let mut stats = ClipStats::default();
        for _ in 0..PER_S / 10 {
            stats = ab.process_f32_with_gain_tapped(&quiet, &mut pcm, &mut gain, Some(&mut tap));
        }
        (peaks(&tap)[0], stats.limiter.learned_db)
    };

    let mut rebuilt = build();
    rebuilt.attach_headroom(&store);
    assert!(Arc::ptr_eq(rebuilt.headroom_store(), &store));
    let (trained, learned) = heard(&mut rebuilt);
    assert_eq!(learned, need);
    let (fresh, untrained) = heard(&mut build());
    assert_eq!(untrained, 0.0);
    assert!(
        (db(fresh / trained) - need).abs() < 0.02,
        "{fresh} vs {trained}"
    );

    rebuilt.reset();
    let (reset, reset_need) = heard(&mut rebuilt);
    assert_eq!(reset_need, 0.0);
    assert!((db(reset / fresh)).abs() < 0.02);
    assert_eq!(store.max_need_db(2), 0.0);
}

/// The balance off centre with hot material on the channel it turns down.
#[test]
fn switches_with_the_balance_never_step_up() {
    let p = plain(8.0);
    let h = harmonics("set_amp", 0.0, &HarmonicsVolumePosition::AfterHarmonics);
    let s = switch(
        Playing::ab(p.clone(), h),
        Playing::single(p),
        -12.0,
        6.0,
        [0.89, 0.05],
    );
    s.check("A/B off with asymmetric need and balance");
    assert!(s.need_before[0] > s.need_before[1], "{:?}", s.need_before);
    assert!(db(s.new[0] / s.old[0]) > 1.0, "{:?} -> {:?}", s.old, s.new);
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_switches_with_the_balance_at_both_positions() {
    for position in [
        HarmonicsVolumePosition::Digital,
        HarmonicsVolumePosition::AfterHarmonics,
    ] {
        let p = plain(6.0);
        let h = harmonics("set_amp", 0.0, &position);
        for knob in [0.0, -12.0] {
            let what = |s: &str| format!("{s}, {position:?}, knob {knob}");
            switch(
                Playing::single(p.clone()),
                Playing::ab(p.clone(), h.clone()),
                knob,
                6.0,
                [0.89, 0.05],
            )
            .check(&what("A/B on, balance"));
            switch(
                Playing::ab(p.clone(), h.clone()),
                Playing::single(p.clone()),
                knob,
                6.0,
                [0.89, 0.05],
            )
            .check(&what("A/B off, balance"));
        }
    }
}

#[test]
fn fixed_headroom_ab_keeps_the_selected_paths_level() {
    let a = harmonics("set_amp", 8.0, &HarmonicsVolumePosition::AfterHarmonics);
    let s = switch(
        Playing::single(a.clone()),
        Playing::ab_with(a, plain(0.0), AbHeadroom::Fixed { db: 0.0 }),
        -12.0,
        0.0,
        [0.89, 0.89],
    );
    eprintln!(
        "need {:?}; old {:.2} dBFS; initial {:.2}; at 100 ms {:.2}; new {:.2}",
        s.need_before,
        db(s.old[0]),
        db(s.after[0][0]),
        db(s.after[50][0]),
        db(s.new[0])
    );
    assert!((db(s.old[0]) - db(s.new[0])).abs() < 0.1);
    assert!(db(s.old[0]) - db(s.after[50][0]) < 0.5);

    // On exit, the inactive Harmonics side must not add its cut.
    let a = plain(0.0);
    let b = harmonics("set_amp", 8.0, &HarmonicsVolumePosition::AfterHarmonics);
    let s = switch(
        Playing::ab_with(a.clone(), b, AbHeadroom::Fixed { db: 0.0 }),
        Playing::single(a),
        -12.0,
        0.0,
        [0.89, 0.89],
    );
    eprintln!(
        "need {:?}; old {:.2} dBFS; initial {:.2}; at 100 ms {:.2}; new {:.2}",
        s.need_before,
        db(s.old[0]),
        db(s.after[0][0]),
        db(s.after[50][0]),
        db(s.new[0])
    );
    assert!((db(s.old[0]) - db(s.new[0])).abs() < 0.1);
    assert!(db(s.old[0]) - db(s.after[50][0]) < 0.5);
}
