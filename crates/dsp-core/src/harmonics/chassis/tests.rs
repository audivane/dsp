//! The wired render of a fitted chassis against the general stereo loop.

mod worker;

use super::Ran;
use crate::Stage;
use crate::harmonics::layer::dispatch::LayerGroup;
use crate::harmonics::{Harmonics, LiveLayer};
use audivane_protocol::{
    AmpProtection, HarmonicsConfig, HarmonicsDeviceKind, HarmonicsModelKind, harmonics_system,
};
use std::f64::consts::TAU;

/// The two systems the wired render is for.
pub(super) const SYSTEMS: [&str; 2] = ["tube_pre_ss_power", "pp_amp"];
/// ×16 of 44.1 kHz and ×32 of 48 kHz.
pub(super) const RATES: [f64; 2] = [705_600.0, 1_536_000.0];

/// Catalog system `id` on its fitted models wherever it has them.
pub(super) fn fitted(id: &str) -> HarmonicsConfig {
    let mut h = harmonics_system(id).unwrap().to_config();
    h.enabled = true;
    h.system = Some(id.into());
    h.volume_db = Some(0.0);
    h.amp_protection = AmpProtection::Off;
    for device in &mut h.devices {
        if let HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind
            && amp.approximation.is_some()
        {
            amp.active_model = HarmonicsModelKind::Approximation;
        }
    }
    h
}

pub(super) fn stage(id: &str, rate: f64, channels: usize) -> Harmonics {
    let mut h = Harmonics::try_new(&fitted(id), rate, channels).unwrap();
    h.set_master_volume_db(0.0);
    h
}

/// The stage that holds the fitted chassis supply, if any.
pub(super) fn find_leaf(h: &mut Harmonics) -> Option<&mut Harmonics> {
    if h.fitted_supply.is_some() {
        return Some(h);
    }
    h.series.iter_mut().find_map(find_leaf)
}

pub(super) fn leaf(h: &mut Harmonics) -> &mut Harmonics {
    find_leaf(h).expect("a fitted chassis supply")
}

pub(super) fn ran(h: &mut Harmonics) -> Ran {
    leaf(h).fitted_supply.as_ref().unwrap().ran
}

/// Frames of `ms` at `rate` plus `extra`: never a multiple of the flush
/// grid when `extra` is odd.
pub(super) fn frames(rate: f64, ms: f64, extra: usize) -> usize {
    (rate * ms * 1e-3) as usize / 32 * 32 + extra
}

/// Block `block` of a stereo test signal from frame `at`: the channels
/// differ in level, tone and bursts, loud enough to sag the supply, with
/// overs, non-finite and signed-zero samples on some blocks and silence
/// on block 4.
pub(super) fn signal(block: usize, at: usize, len: usize, rate: f64) -> [Vec<f64>; 2] {
    let mut seed = 0x9E37_79B9_7F4A_7C15_u64 ^ (block as u64).wrapping_mul(0xD1B5_4A32_D192_ED03);
    let mut noise = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 11) as f64 / (1_u64 << 53) as f64 - 0.5
    };
    let (gain_l, gain_r) =
        [(1.6, 0.25), (0.4, 1.3), (1.1, 1.1), (0.08, 2.0), (0.0, 0.0)][block % 5];
    let mut l = Vec::with_capacity(len);
    let mut r = Vec::with_capacity(len);
    for i in 0..len {
        let t = (at + i) as f64 / rate;
        let burst = if (at + i) % 9_001 < 4_000 { 1.0 } else { 0.35 };
        l.push(gain_l * burst * (TAU * 997.0 * t).sin() + 0.01 * gain_l * noise());
        r.push(
            gain_r * (TAU * 61.0 * t + 1.0).sin() * (TAU * 3_001.0 * t).sin()
                + 0.01 * gain_r * noise(),
        );
    }
    if block % 5 == 1 && len > 16 {
        l[3] = f64::NAN;
        r[5] = f64::INFINITY;
        l[7] = f64::NEG_INFINITY;
        r[9] = -0.0;
        l[11] = 40.0;
        r[13] = -1e9;
    }
    [l, r]
}

/// Everything the chassis carries from one callback to the next on the
/// fitted stage, exactly (`Debug` prints each float's shortest round
/// trip): the envelope and flush position, the bank's and both clip
/// channels' states, then the live sag readout and the fitted rail.
pub(super) fn snapshot(h: &mut Harmonics) -> String {
    let mut live = [LiveLayer::default(); 8];
    let n = h.live_layers(&mut live);
    let rail = h.fitted_rail();
    let leaf = leaf(h);
    let supply = leaf.fitted_supply.as_ref().unwrap();
    let mut s = format!(
        "{:x} {} {:?} {:?}",
        supply.envelope.to_bits(),
        supply.pos,
        leaf.bank.dc_state,
        leaf.bank.tilt_state
    );
    for group in &leaf.groups {
        let LayerGroup::Clip(group) = group else {
            panic!("a lone clip group");
        };
        for c in 0..leaf.channels {
            s += &format!(" {:?}", group.lone_state(c));
        }
    }
    s + &format!(" {:?} {:?}", &live[..n], rail.map(f64::to_bits))
}

/// Process `input` on both stages and require the same bits out and the
/// same carried state.
pub(super) fn same_block(
    candidate: &mut Harmonics,
    reference: &mut Harmonics,
    input: &[Vec<f64>],
    what: &str,
) {
    let mut a = input.to_vec();
    let mut b = input.to_vec();
    candidate.process(&mut a.iter_mut().map(Vec::as_mut_slice).collect::<Vec<_>>());
    reference.process(&mut b.iter_mut().map(Vec::as_mut_slice).collect::<Vec<_>>());
    for (c, (x, y)) in a.iter().zip(&b).enumerate() {
        let first = x
            .iter()
            .zip(y)
            .position(|(p, q)| p.to_bits() != q.to_bits());
        assert_eq!(first, None, "{what}: channel {c} differs");
    }
    assert!(
        snapshot(candidate) == snapshot(reference),
        "{what}: state differs"
    );
}

/// The reference: the general stereo loop on every block.
pub(super) fn general(id: &str, rate: f64) -> Harmonics {
    let mut h = stage(id, rate, 2);
    leaf(&mut h).fitted_supply.as_mut().unwrap().stereo_only = true;
    h
}

/// Long callbacks take the wired render, short ones the general loop, and
/// every block matches the general loop bit for bit, state included,
/// through overs and non-finite input, silence, a volume step, a reset and
/// changes of path.
#[test]
fn the_wired_render_matches_the_stereo_loop() {
    for id in SYSTEMS {
        for rate in RATES {
            let mut wired = stage(id, rate, 2);
            let mut reference = general(id, rate);
            let long = frames(rate, 21.4, 17);
            let blocks = [
                (long, Ran::Wired),
                (frames(rate, 10.7, 3), Ran::Wired),
                (frames(rate, 2.7, 5), Ran::Stereo),
                (frames(rate, 10.05, 0), Ran::Wired),
                (long + 32, Ran::Wired),
                (frames(rate, 5.3, 1), Ran::Stereo),
                (long - 30, Ran::Wired),
                (long, Ran::Wired),
            ];
            let mut at = 0;
            let mut sagged = false;
            for (block, &(len, path)) in blocks.iter().enumerate() {
                let what = format!("{id} at {rate}, block {block} of {len}");
                if block == 3 {
                    wired.set_master_volume_db(-9.0);
                    reference.set_master_volume_db(-9.0);
                }
                if block == 6 {
                    wired.reset();
                    reference.reset();
                }
                same_block(
                    &mut wired,
                    &mut reference,
                    &signal(block, at, len, rate),
                    &what,
                );
                assert_eq!(ran(&mut wired), path, "{what}");
                assert_eq!(ran(&mut reference), Ran::Stereo, "{what}");
                sagged |= leaf(&mut wired).fitted_supply.as_ref().unwrap().envelope > 1e-3;
                at += len;
            }
            assert!(sagged, "{id} at {rate}: the supply never sagged");
        }
    }
}
