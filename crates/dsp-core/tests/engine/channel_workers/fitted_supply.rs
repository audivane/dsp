//! Fitted stereo power stages with an active shared supply at 48 kHz x16:
//! a chain on one channel worker plays bit for bit as the serial chain, with
//! the same clip statistics and live Harmonics readouts, through long
//! callbacks (at least 10 ms, which may hand the power stage's right channel
//! to the worker) alternating with short ones (which stay serial), master
//! volume moves, a reset and an A/B fade. Whether a block actually ran on
//! the worker or fell back is not visible through the public API; either
//! way the output must be the serial chain's.

use super::{band, lcg, pool};
use audivane_dsp_core::chain::{AbChain, Chain, ChainSpec, HarmonicsTap, Side};
use audivane_dsp_core::output::dither::ClipStats;
use audivane_protocol::{
    AmpProtection, ChainConfig, ChannelEq, DitherKind, EqProfile, FilterType, HarmonicsDeviceKind,
    HarmonicsModelKind, OutputConfig, RateTarget, harmonics_system,
};

const RATE: u32 = 48_000;
const BLOCK: usize = 1024;

/// Long callbacks (1024, 1000 and 512 frames: at least 10 ms) between short
/// ones, 0 and 1 included.
const CALLS: [usize; 10] = [BLOCK, 128, 1000, 37, 512, 1, BLOCK, 0, BLOCK, 256];

/// Catalog system `id` with every amplifier that has a fitted model on it,
/// at a fixed knob and without protection, so its drive is constant
/// between the knob moves the tests make.
fn fitted_system_chain(id: &str) -> ChainConfig {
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
    ChainConfig {
        // Per-channel EQ: upstream lanes on the worker before the stage.
        eq: Some(EqProfile {
            name: "supply".into(),
            preamp_db: -1.0,
            bands: vec![band(FilterType::LowShelf, 90.0, 2.0, 0.7)],
            left: Some(ChannelEq {
                enabled: true,
                preamp_db: 0.0,
                bands: vec![band(FilterType::Peaking, 300.0, 1.5, 1.0)],
            }),
            right: Some(ChannelEq {
                enabled: true,
                preamp_db: -0.5,
                bands: vec![band(FilterType::Peaking, 2_000.0, -2.0, 1.2)],
            }),
            ..Default::default()
        }),
        upsampler: audivane_dsp_core::upsampling::resample::ManualConfig {
            target: RateTarget::Ratio(16),
            taps: 2048,
            ..Default::default()
        }
        .into_upsampler_config()
        .unwrap(),
        harmonics: Some(h),
        output: OutputConfig {
            bits: 24,
            dither: DitherKind::Shaped,
        },
        ..ChainConfig::neutral()
    }
}

fn fitted_spec(id: &str) -> ChainSpec {
    ChainSpec {
        config: fitted_system_chain(id),
        sample_rate: RATE,
        channels: 2,
        max_block: BLOCK,
        irs: None,
    }
}

/// Asymmetric stereo: the right channel at a different level and envelope
/// than the left, loud passages that pull the rail down, near-silent ones
/// that let it recover, and a few overs.
fn music(frames: usize, seed: u64) -> Vec<f32> {
    let mut seed = seed;
    let mut out = Vec::with_capacity(frames * 2);
    for i in 0..frames {
        let phase = (i / 3_000) % 4;
        let (l, r) = match phase {
            0 => (0.9, 0.35),
            1 => (0.05, 1.1),
            2 => (1e-4, 0.0),
            _ => (0.6, 0.6),
        };
        let tone = (i as f64 * 0.013).sin();
        out.push((l * (0.6 * tone + 0.5 * lcg(&mut seed))) as f32);
        out.push((r * (0.4 * lcg(&mut seed) - 0.7 * tone)) as f32);
    }
    out
}

/// A chain or pair under test.
trait Player {
    fn play(&mut self, input: &[f32], out: &mut [i32]) -> ClipStats;
    fn frames_out(&self, frames: usize) -> usize;
    fn tap(&self) -> Option<HarmonicsTap<'_>>;
    fn load(&self) -> String;
    fn volume(&mut self, db: f64);
    fn restart(&mut self);
}

impl Player for Chain {
    fn play(&mut self, input: &[f32], out: &mut [i32]) -> ClipStats {
        self.process_f32(input, out)
    }
    fn frames_out(&self, frames: usize) -> usize {
        self.output_frames(frames)
    }
    fn tap(&self) -> Option<HarmonicsTap<'_>> {
        self.harmonics_tap()
    }
    fn load(&self) -> String {
        format!("{:?}", self.live_load_db())
    }
    fn volume(&mut self, db: f64) {
        self.set_harmonics_master_volume(db);
    }
    fn restart(&mut self) {
        self.reset();
    }
}

impl Player for AbChain {
    fn play(&mut self, input: &[f32], out: &mut [i32]) -> ClipStats {
        self.process_f32(input, out)
    }
    fn frames_out(&self, frames: usize) -> usize {
        self.output_frames(frames)
    }
    fn tap(&self) -> Option<HarmonicsTap<'_>> {
        self.harmonics_tap()
    }
    fn load(&self) -> String {
        format!("{:?}", self.live_load_db())
    }
    fn volume(&mut self, db: f64) {
        self.set_harmonics_master_volume(db);
    }
    fn restart(&mut self) {
        self.reset();
    }
}

fn same_bits(a: &[f32], b: &[f32]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.to_bits() == y.to_bits())
}

/// The tap's readouts other than its samples (Debug prints floats exactly).
fn readouts(t: &HarmonicsTap<'_>) -> String {
    format!(
        "{} {} {:?} {:?} {:?} {:?} {:?} {:?} {} {:?}",
        t.channels,
        t.side,
        t.dc,
        t.linear_gain,
        t.drive_offset_db,
        t.volume_db,
        t.load_gain,
        t.source_cut_db,
        t.ramping,
        t.layers
    )
}

/// Play `calls` on both; PCM, clip statistics, the Harmonics tap and the
/// live load must agree after every call. `each(i, player)` runs before call
/// `i` on both. Returns the deepest sag the tap showed, dB.
fn assert_parity<P: Player>(
    what: &str,
    serial: &mut P,
    workers: &mut P,
    calls: &[usize],
    input: &[f32],
    mut each: impl FnMut(usize, &mut P),
) -> f64 {
    let max_out = serial.frames_out(BLOCK) * 2;
    let (mut o1, mut o2) = (vec![0i32; max_out], vec![0i32; max_out]);
    let mut pos = 0;
    let mut sag = 0f64;
    let mut audible = false;
    for (i, &n) in calls.iter().enumerate() {
        each(i, serial);
        each(i, workers);
        let block = &input[pos * 2..(pos + n) * 2];
        pos += n;
        let k = serial.frames_out(n);
        assert_eq!(k, workers.frames_out(n), "{what}: output frames, call {i}");
        let s1 = serial.play(block, &mut o1);
        let s2 = workers.play(block, &mut o2);
        assert_eq!(
            format!("{s1:?}"),
            format!("{s2:?}"),
            "{what}: clip statistics, call {i} ({n} frames)"
        );
        if let Some(j) = (0..k * 2).find(|&j| o1[j] != o2[j]) {
            panic!(
                "{what}: call {i} ({n} frames), frame {} channel {}: {} vs {}",
                j / 2,
                j % 2,
                o1[j],
                o2[j]
            );
        }
        audible |= o1[..k * 2].iter().any(|&v| v != 0);
        assert_eq!(serial.load(), workers.load(), "{what}: live load, call {i}");
        match (serial.tap(), workers.tap()) {
            (None, None) => {}
            (Some(a), Some(b)) => {
                assert!(same_bits(a.input, b.input), "{what}: tap input, call {i}");
                assert!(
                    same_bits(a.output, b.output),
                    "{what}: tap output, call {i}"
                );
                assert!(same_bits(a.input0, b.input0), "{what}: tap left, call {i}");
                assert!(same_bits(a.input1, b.input1), "{what}: tap right, call {i}");
                assert_eq!(readouts(&a), readouts(&b), "{what}: readouts, call {i}");
                sag = a.layers.iter().fold(sag, |m, l| m.max(l.sag_db.abs()));
            }
            (a, b) => panic!(
                "{what}: tap presence differs, call {i}: {} vs {}",
                a.is_some(),
                b.is_some()
            ),
        }
    }
    assert!(audible, "{what}: the signal reached the output");
    sag
}

fn calls(cycles: usize) -> Vec<usize> {
    CALLS
        .iter()
        .copied()
        .cycle()
        .take(CALLS.len() * cycles)
        .collect()
}

fn assert_system(id: &str) {
    let workers = pool(1);
    let build = || {
        let mut chain = Chain::new(fitted_spec(id));
        chain.set_harmonics_tap(true);
        chain
    };
    let (mut serial, mut multi) = (build(), build());
    assert!(
        multi.attach_workers(&workers) && multi.uses_workers(),
        "{id}: the chain uses its worker"
    );
    assert!(!serial.uses_workers());

    let plan = calls(3);
    let total = plan.iter().sum::<usize>();
    let x = music(total, 41);
    let sag = assert_parity(
        id,
        &mut serial,
        &mut multi,
        &plan,
        &x,
        |i, c: &mut Chain| {
            // A knob move mid-run: the drive ramps, then holds again.
            if i == 14 {
                c.volume(-6.0);
            } else if i == 22 {
                c.volume(-1.5);
            }
        },
    );
    assert!(sag > 0.0, "{id}: the shared supply sagged");

    // A new stream on the same chains, a different signal and knob.
    serial.restart();
    multi.restart();
    let plan = calls(2);
    let x = music(plan.iter().sum(), 97);
    assert_parity(
        &format!("{id} after reset"),
        &mut serial,
        &mut multi,
        &plan,
        &x,
        |i, c: &mut Chain| {
            if i == 5 {
                c.volume(2.0);
            }
        },
    );
}

#[test]
fn fitted_supply_tube_pre_ss_power_matches_serial_on_a_worker() {
    assert_system("tube_pre_ss_power");
}

/// Both systems as an A/B pair on one worker, faded back and forth across
/// long and short calls: bit for bit the serial pair.
#[test]
fn fitted_supply_ab_pair_matches_serial_on_a_worker() {
    let workers = pool(1);
    let level = audivane_dsp_core::level::ab_level::AbLevel {
        offset: audivane_dsp_core::level::ab_level::AbOffset::Fixed(-1.5),
        headroom: audivane_protocol::ipc::AbHeadroom::Auto,
    };
    let build = || {
        let mut ab = AbChain::new(
            fitted_spec("tube_pre_ss_power"),
            fitted_spec("pp_amp"),
            level,
        )
        .unwrap();
        ab.set_harmonics_tap(true);
        ab
    };
    let (mut serial, mut multi) = (build(), build());
    assert!(multi.attach_workers(&workers) && multi.uses_workers());
    let plan = calls(2);
    let x = music(plan.iter().sum(), 5);
    let sag = assert_parity(
        "A/B",
        &mut serial,
        &mut multi,
        &plan,
        &x,
        |i, ab: &mut AbChain| {
            match i {
                // A fade that spans a long call, then one inside short calls.
                2 => ab.select(Side::B, 700),
                11 => ab.select(Side::A, 64),
                16 => ab.volume(-4.0),
                _ => {}
            }
        },
    );
    assert!(sag > 0.0, "A/B: the shared supply sagged");
    assert_eq!(serial.current(), multi.current());
    assert_eq!(multi.current(), Side::A);
}
