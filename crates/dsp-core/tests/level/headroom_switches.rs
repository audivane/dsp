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

/// Switching a pair's headroom from Auto to a fixed 0 dB: the heard cut falls
/// over the slow ramp in every mode (no sudden jump), for both a plain pair
/// and one with a Harmonics side.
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
