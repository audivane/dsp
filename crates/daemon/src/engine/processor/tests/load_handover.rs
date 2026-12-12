use super::super::{ActiveChain, DaemonProcessor, MeterBank, PendingSwap, RtDspCmd};
use audivane_dsp_core::chain::{AbChain, Chain, ChainSpec};
use audivane_dsp_core::harmonics::calibration::{load_level_db, path_order};
use audivane_dsp_core::harmonics::volume::load_gain::{LOAD_GAIN_RISE_S, LoadCalibration};
use audivane_dsp_core::level::ab_level::{AbLevel, AbOffset};
use audivane_dsp_core::level::loudness::Weighting;
use audivane_io_core::driver::EngineAudioProcessor;
use audivane_protocol::ipc::{AbHeadroom, AbSide, SinkChoice};
use audivane_protocol::{
    ChainConfig, DitherKind, EqProfile, HarmonicsConfig, HarmonicsVolumePosition, LimiterMode,
    LoadRef, PitchQuality, RateRatio, harmonics_system,
};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

const RATE: u32 = 48_000;
const BLOCK: usize = 96;
const RISE_BLOCKS: usize = (LOAD_GAIN_RISE_S * RATE as f64 / BLOCK as f64) as usize;

fn harmonics(ohm: f64) -> HarmonicsConfig {
    let mut h = harmonics_system("tube_output_stage").unwrap().to_config();
    h.enabled = true;
    h.volume_position = HarmonicsVolumePosition::AfterHarmonics;
    let jack = *path_order(&h).last().unwrap();
    h.devices[jack].inputs[0].impedance = LoadRef::Resistor { ohm };
    h
}

#[derive(Clone, Copy)]
struct Load {
    ohm: f64,
    cal: LoadCalibration,
}

fn load(ohm: f64, measured: bool, key: u64) -> Load {
    static DB_50: OnceLock<f64> = OnceLock::new();
    static DB_51: OnceLock<f64> = OnceLock::new();
    static DB_600: OnceLock<f64> = OnceLock::new();
    static DB_100K: OnceLock<f64> = OnceLock::new();
    let required_db = measured.then(|| {
        let db = match ohm {
            50.0 => &DB_50,
            51.0 => &DB_51,
            600.0 => &DB_600,
            100_000.0 => &DB_100K,
            _ => unreachable!("no fixture for {ohm} ohms"),
        };
        *db.get_or_init(|| -load_level_db(&harmonics(ohm), f64::from(RATE)).unwrap())
    });
    Load {
        ohm,
        cal: LoadCalibration {
            key,
            system: 1,
            load: ohm as u64,
            required_db,
        },
    }
}

fn chain(
    ohm: f64,
    measured: bool,
    key: u64,
    paired: bool,
    limiter: bool,
    eq_db: f64,
) -> ActiveChain {
    let a = load(ohm, measured, key);
    chain_with(a, paired.then_some(a), eq_db, |cfg| {
        if limiter {
            cfg.limiter.mode = LimiterMode::Limit;
            cfg.limiter.lookahead_ms = 20.0;
        }
    })
}

fn chain_with(
    a: Load,
    b: Option<Load>,
    eq_db: f64,
    configure: impl Fn(&mut ChainConfig),
) -> ActiveChain {
    chain_with_level(a, b, eq_db, AbLevel::fixed(0.0), configure)
}

fn chain_with_level(
    a: Load,
    b: Option<Load>,
    eq_db: f64,
    level: AbLevel,
    configure: impl Fn(&mut ChainConfig),
) -> ActiveChain {
    let spec = |load: Load, db| {
        let mut cfg = ChainConfig::neutral();
        cfg.output.dither = DitherKind::None;
        cfg.output.bits = 32;
        cfg.harmonics = Some(harmonics(load.ohm));
        if db != 0.0 {
            cfg.eq = Some(EqProfile {
                preamp_db: db,
                ..EqProfile::default()
            });
        }
        configure(&mut cfg);
        ChainSpec {
            config: cfg,
            sample_rate: RATE,
            channels: 2,
            max_block: BLOCK,
            irs: None,
        }
    };
    if let Some(b) = b {
        let mut ab = AbChain::new(spec(a, eq_db), spec(b, eq_db + 3.0), level).unwrap();
        ab.set_load_calibration_info([a.cal, b.cal]);
        ActiveChain::Ab(Box::new(ab))
    } else {
        let mut chain = Chain::new(spec(a, eq_db));
        chain.set_load_calibration_info(a.cal);
        ActiveChain::Single(Box::new(chain))
    }
}

struct Rig {
    proc: DaemonProcessor,
    tx: rtrb::Producer<PendingSwap>,
    cmd_tx: rtrb::Producer<RtDspCmd>,
    recycled: rtrb::Consumer<ActiveChain>,
    requested: Arc<AtomicU64>,
    meters: Arc<MeterBank>,
    pos: u64,
}

impl Rig {
    fn new(initial: ActiveChain) -> Self {
        let (cmd_tx, cmd_rx) = rtrb::RingBuffer::new(8);
        let (tx, swap_rx) = rtrb::RingBuffer::new(8);
        let (recycle_tx, recycled) = rtrb::RingBuffer::new(8);
        let requested = Arc::new(AtomicU64::new(0));
        let meters = MeterBank::new(2);
        let mut proc = DaemonProcessor::new(
            initial,
            true,
            2,
            BLOCK,
            32,
            RATE,
            Arc::new(AtomicU8::new(0)),
            Arc::clone(&meters),
            cmd_rx,
            swap_rx,
            recycle_tx,
        )
        .with_requested_swap_seq(Arc::clone(&requested));
        proc.note_processing_load(0.15);
        Self {
            proc,
            tx,
            cmd_tx,
            recycled,
            requested,
            meters,
            pos: 0,
        }
    }

    fn request(&self, seq: u64) {
        self.requested.store(seq, Ordering::Release);
    }

    fn push(&mut self, chain: ActiveChain, generation: u64) {
        self.request(generation);
        self.tx
            .push(PendingSwap {
                chain,
                crossfade: true,
                generation,
                swap_seq: generation,
            })
            .unwrap();
    }

    fn block(&mut self) -> f64 {
        self.block_at(0.05)
    }

    fn block_at(&mut self, amplitude: f32) -> f64 {
        let input: [f32; BLOCK * 2] = std::array::from_fn(|i| {
            amplitude * (std::f32::consts::TAU * (i / 2 % 48) as f32 / 48.0).sin()
        });
        let mut out = [0; BLOCK * 2];
        self.proc
            .poll_updates(SinkChoice::Dsp, RATE, RateRatio::ONE, true);
        self.proc.process_block(
            SinkChoice::Dsp,
            &input,
            &input,
            &mut out,
            2,
            RateRatio::ONE,
            RATE,
            self.pos,
        );
        self.pos += BLOCK as u64;
        while self.recycled.pop().is_ok() {}
        let max = out.iter().map(|&s| f64::from(s).abs()).fold(0.0, f64::max);
        20.0 * (max / 2_147_483_648.0).log10()
    }

    fn select(&mut self, side: AbSide) {
        assert!(
            self.cmd_tx
                .push(RtDspCmd::AbSelect {
                    side,
                    crossfade_ms: 10.0
                })
                .is_ok()
        );
    }

    fn blocks(&mut self, n: usize) -> Vec<f64> {
        (0..n).map(|_| self.block()).collect()
    }
}

fn assert_rise(heard: &[f64], initial: f64, target: f64) -> f64 {
    let mut max_excess: f64 = 0.0;
    for (i, &level) in heard.iter().take(RISE_BLOCKS).enumerate() {
        // One block for the start convention and one for the peak window.
        let t = ((i + 2) as f64 / RISE_BLOCKS as f64).min(1.0);
        let limit = initial + (target - initial) * (0.5 - 0.5 * (std::f64::consts::PI * t).cos());
        assert!(
            level <= limit + 0.25,
            "block {i}: {level:.2} > {limit:.2} dBFS"
        );
        max_excess = max_excess.max(level - limit);
    }
    max_excess
}

#[test]
fn aligned_load_releases_stay_audible_and_rise_from_the_playing_level() {
    for paired in [false, true] {
        for measured in [false, true] {
            // With lookahead, unity-gain samples rendered during warm-up
            // must also stay out of the crossfade.
            let limiter = measured;
            let mut rig = Rig::new(chain(50.0, true, 1, paired, limiter, 0.0));
            let old = rig.blocks(80)[79];
            let load = if measured { 600.0 } else { 100_000.0 };
            rig.push(chain(load, measured, 2, paired, limiter, 0.0), 2);

            let mut heard = Vec::new();
            let mut installed = None;
            for i in 0..550 {
                heard.push(rig.block());
                if rig.proc.active_generation() == 2 && installed.is_none() {
                    installed = Some(i);
                    if paired {
                        rig.meters.set_ab_measure_epoch(7);
                    }
                }
                if paired && installed.is_some_and(|start| i == start + 100) {
                    let mut hops = Vec::new();
                    rig.meters.take_ab_hops(&mut hops);
                    assert!(hops.is_empty(), "metered while the new level was rising");
                }
            }
            let install = installed.unwrap();
            let settled = *heard.last().unwrap();
            let floor = heard.iter().copied().fold(f64::INFINITY, f64::min);
            assert!(
                floor >= old - 3.0,
                "pair={paired}, measured={measured}, floor {floor:.2}, old {old:.2}"
            );
            assert!(settled - old > 17.0);
            assert_rise(&heard[install..], old, settled);
            if paired {
                let mut hops = Vec::new();
                rig.meters.take_ab_hops(&mut hops);
                assert!(!hops.is_empty());
                assert!(hops.iter().all(|(seq, hop)| *seq == 2 && hop.epoch == 7));
            }
            eprintln!(
                "pair={paired}, measured={measured}: {old:.2} to {settled:.2} dBFS, floor {floor:.2}, +100 ms {:.2}",
                heard[install + 50]
            );
        }
    }
}

#[test]
fn a_coalesced_eq_rebuild_keeps_the_load_handover_rise() {
    let mut rig = Rig::new(chain(50.0, true, 1, true, false, 0.0));
    let old = rig.blocks(80)[79];
    rig.push(chain(51.0, true, 2, true, false, 0.0), 2);
    rig.blocks(40);
    rig.push(chain(600.0, true, 3, true, false, 0.0), 3);
    rig.blocks(3);
    rig.push(chain(600.0, true, 3, true, false, 0.25), 4);
    let mut heard = Vec::new();
    let mut installed = None;
    for i in 0..340 {
        heard.push(rig.block());
        let generation = rig.proc.active_generation();
        assert_ne!(generation, 3, "coalesced build became audible");
        if generation == 4 {
            installed.get_or_insert(i);
        }
    }
    let settled = *heard.last().unwrap();
    assert!(settled > old + 17.0);
    assert_rise(&heard[installed.unwrap()..], old + 0.25, settled);
}

#[test]
fn reverting_freezes_the_obsolete_rise_and_hands_over_from_the_audible_gain() {
    let mut rig = Rig::new(chain(50.0, true, 1, true, false, 0.0));
    let old = rig.blocks(80)[79];
    rig.push(chain(600.0, true, 2, true, false, 0.0), 2);
    let cancel = rig.blocks(50)[49];
    assert_eq!(rig.proc.active_generation(), 2);
    assert!(cancel > old + 0.1 && cancel < old + 6.0);

    // Builder accepts the revert before its replacement is queued.
    rig.request(3);
    let held = rig.blocks(90);
    assert!(held.iter().all(|&v| (v - cancel).abs() < 0.15));
    rig.push(chain(50.0, true, 1, true, false, 0.0), 3);
    let mut installed = None;
    let heard: Vec<_> = (0..280)
        .map(|i| {
            let db = rig.block();
            if rig.proc.active_generation() == 3 {
                installed.get_or_insert(i);
            }
            db
        })
        .collect();
    let installed = installed.unwrap();
    let peak = heard.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let floor = heard.iter().copied().fold(f64::INFINITY, f64::min);
    assert!(peak < cancel + 0.15 && floor > old - 1.0);
    assert!((heard[installed + 25] - (old + cancel) / 2.0).abs() < 0.2);
    assert_eq!(rig.proc.active_generation(), 3);
    assert!((heard.last().unwrap() - old).abs() < 0.1);
    eprintln!("old {old:.2}, frozen at {cancel:.2}, revert peak {peak:.2} dBFS");

    // A sequential handover can also be superseded before it installs.
    let mut rig = Rig::new(chain(50.0, true, 1, true, false, 0.0));
    let old = rig.blocks(80)[79];
    rig.proc.note_processing_load(0.9);
    rig.push(chain(600.0, true, 2, true, false, 0.0), 2);
    rig.block();
    rig.request(3);
    for _ in 0..40 {
        rig.block();
        assert_eq!(
            rig.proc.active_generation(),
            0,
            "an obsolete load installed"
        );
    }
    assert!((rig.block() - old).abs() < 0.1);
}

#[test]
fn a_sequential_handover_keeps_the_slow_rise_after_its_short_dip() {
    for affordable in [true, false] {
        let mut rig = Rig::new(chain(50.0, true, 1, false, false, 0.0));
        let old = rig.blocks(80)[79];
        if !affordable {
            rig.proc.note_processing_load(0.9);
        }
        // Affordable overlap, but the replacement's limiter changes latency.
        rig.push(chain(600.0, true, 2, false, affordable, 0.0), 2);
        let heard = rig.blocks(360);
        let dip = heard.iter().position(|&x| x < old - 3.0).unwrap();
        let resumes = heard
            .iter()
            .enumerate()
            .skip(dip)
            .find(|&(_, &x)| x > old - 4.0)
            .unwrap()
            .0;
        let settled = *heard.last().unwrap();
        assert_eq!(rig.proc.active_generation(), 2);
        assert!(resumes - dip < 25, "long gap: {} ms", 2 * (resumes - dip));
        assert_rise(&heard[resumes..], old, settled);
        eprintln!(
            "affordable={affordable}: dip {} ms, at resume {:.2}, settled {settled:.2} dBFS",
            2 * (resumes - dip),
            heard[resumes]
        );
    }
}

#[test]
fn serial_similar_load_recovers_promptly_and_its_replacement_rises_from_there() {
    let mut rig = Rig::new(chain(50.0, true, 1, false, false, 0.0));
    rig.proc.note_processing_load(0.9);
    let old = rig.blocks(80)[79];
    rig.push(chain(51.0, true, 2, false, false, 0.0), 2);
    let similar = rig.blocks(100);
    assert_eq!(rig.proc.active_generation(), 2);
    let dip = similar.iter().filter(|&&db| db < old - 3.0).count();
    assert!(dip < 25, "50 to 51 ohms dipped for {} ms", 2 * dip);
    let live = similar[99];
    assert!(
        (live - old).abs() < 0.4,
        "similar load: {old:.2} to {live:.2}"
    );

    rig.push(chain(600.0, true, 3, false, false, 0.0), 3);
    let heard = rig.blocks(350);
    assert_eq!(rig.proc.active_generation(), 3);
    let target = heard[349];
    assert!(target - live > 17.0);
    assert_rise(&heard, live, target);
    eprintln!(
        "similar load dipped {} ms, settled {live:.2} dBFS, successor at +70 ms {:.2} dBFS",
        dip * 2,
        heard[34]
    );
}

#[test]
fn limiter_lookahead_does_not_change_the_load_entry_gain() {
    let mut rig = Rig::new(chain(50.0, true, 1, false, true, 0.0));
    let old = rig.blocks(150)[149];
    rig.push(chain(600.0, true, 2, false, true, 0.0), 2);
    let mut installed = None;
    let mut heard = Vec::new();
    for i in 0..350 {
        // Exercise the former misaligned comparison with a burst shorter
        // than the measurement window and a quiet gap before music resumes.
        let amplitude = if (10..20).contains(&i) || i >= 34 {
            0.05
        } else {
            0.0005
        };
        heard.push(rig.block_at(amplitude));
        if rig.proc.active_generation() == 2 {
            installed.get_or_insert(i);
        }
    }
    let target = heard[349];
    assert!(target - old > 17.0);
    let excess = assert_rise(&heard[installed.unwrap()..], old, target);
    eprintln!("20 ms lookahead, maximum above the rise envelope {excess:.2} dB");
}

#[test]
fn inactive_b_load_edit_rises_on_the_same_clock_before_selection() {
    let a = load(50.0, true, 1);
    let mut rig = Rig::new(chain_with(a, Some(a), 0.0, |_| {}));
    let old_a = rig.blocks(80)[79];
    rig.select(AbSide::B);
    let old_b = rig.blocks(20)[19];
    rig.select(AbSide::A);
    rig.blocks(20);

    let b = load(600.0, true, 2);
    rig.push(chain_with(a, Some(b), 0.0, |_| {}), 2);
    for _ in 0..150 {
        if rig.proc.active_generation() == 2 {
            break;
        }
        rig.block();
    }
    assert_eq!(rig.proc.active_generation(), 2);
    let a = rig.blocks(50);
    assert!(a.iter().all(|&db| (db - old_a).abs() < 0.1));

    rig.select(AbSide::B);
    let heard = rig.blocks(300);
    let target = heard[299];
    assert!(target - old_b > 17.0);
    assert!(heard[5] > old_b + 0.5, "B did not ramp while inactive");
    eprintln!(
        "B was at {old_b:.2} dBFS, reached {:.2} after its side fade, and settled at {target:.2}",
        heard[5]
    );
    let reference = [vec![old_b; 50], heard].concat();
    assert_rise(&reference, old_b, target);

    // Analytic match takes the load difference back out of B's trim.
    // Its calibration seed must account for that trim too.
    let level = AbLevel {
        offset: AbOffset::Analytic(Weighting::K),
        headroom: AbHeadroom::Fixed { db: 0.0 },
    };
    let a = load(50.0, true, 1);
    let mut rig = Rig::new(chain_with_level(a, Some(a), 0.0, level, |_| {}));
    rig.select(AbSide::B);
    let old_b = rig.blocks(80)[79];
    rig.push(chain_with_level(a, Some(b), 0.0, level, |_| {}), 2);
    let heard = rig.blocks(320);
    assert_eq!(rig.proc.active_generation(), 2);
    assert!(heard.iter().all(|&db| (db - old_b).abs() < 0.5));
}

#[test]
fn a_plain_side_ramps_when_the_inactive_sides_load_removes_its_match_trim() {
    let pair = |load: Load, selected| {
        let mut cfg = ChainConfig::neutral();
        cfg.output.dither = DitherKind::None;
        cfg.output.bits = 32;
        let plain = ChainSpec {
            config: cfg.clone(),
            sample_rate: RATE,
            channels: 2,
            max_block: BLOCK,
            irs: None,
        };
        cfg.harmonics = Some(harmonics(load.ohm));
        let tube = ChainSpec {
            config: cfg,
            ..plain.clone()
        };
        let none = LoadCalibration::default();
        let (a, b, cal) = match selected {
            AbSide::A => (plain, tube, [none, load.cal]),
            AbSide::B => (tube, plain, [load.cal, none]),
        };
        let level = AbLevel {
            offset: AbOffset::Analytic(Weighting::K),
            headroom: AbHeadroom::Fixed { db: 0.0 },
        };
        let mut ab = AbChain::new(a, b, level).unwrap();
        ab.set_load_calibration_info(cal);
        ActiveChain::Ab(Box::new(ab))
    };

    for side in [AbSide::A, AbSide::B] {
        let mut rig = Rig::new(pair(load(50.0, true, 1), side));
        rig.select(side);
        let old = rig.blocks(80)[79];
        rig.push(pair(load(600.0, true, 2), side), 2);

        let mut installed = None;
        let heard: Vec<_> = (0..350)
            .map(|i| {
                let db = rig.block();
                if rig.proc.active_generation() == 2 {
                    installed.get_or_insert(i + 1);
                }
                db
            })
            .collect();
        let after_install = &heard[installed.unwrap()..];
        let target = heard[349];
        assert!(
            target - old > 17.0,
            "{side:?} did not release its match trim"
        );
        assert_rise(after_install, old, target);
        let halfway = after_install[RISE_BLOCKS / 2];
        assert!((halfway - (old + target) / 2.0).abs() < 0.25);
    }
}

#[test]
fn a_load_result_during_warm_up_uses_one_audible_ramp() {
    let configure = |cfg: &mut ChainConfig| {
        cfg.pitch.enabled = true;
        cfg.pitch.cents = 100.0;
        cfg.pitch.quality = PitchQuality::Max;
        cfg.limiter.mode = LimiterMode::Limit;
        cfg.limiter.lookahead_ms = 20.0;
    };
    let mut rig = Rig::new(chain_with(load(50.0, true, 1), None, 0.0, configure));
    let old = rig.blocks(400)[399];
    let pending = load(600.0, false, 2);
    rig.push(chain_with(pending, None, 0.0, configure), 2);
    rig.blocks(3);
    assert_eq!(rig.proc.active_generation(), 0);
    assert!(
        rig.cmd_tx
            .push(RtDspCmd::LoadCalibration {
                key: pending.cal.key,
                required_db: load(600.0, true, 2).cal.required_db,
            })
            .is_ok()
    );

    let mut heard = Vec::new();
    let mut installed = None;
    for i in 0..650 {
        heard.push(rig.block());
        if rig.proc.active_generation() == 2 {
            installed.get_or_insert(i);
        }
    }
    let target = heard[649];
    assert!(target - old > 17.0, "late measurement stayed attenuated");
    let excess = assert_rise(&heard[installed.unwrap()..], old, target);
    eprintln!("calibration during warm-up, maximum above the rise envelope {excess:.2} dB");
}

#[test]
fn a_cached_system_change_uses_only_the_ordinary_rebuild_fades() {
    let old = load(600.0, true, 1);
    let mut rig = Rig::new(chain_with(old, None, 0.0, |_| {}));
    rig.proc.note_processing_load(0.45);
    let old_db = rig.blocks(100)[99];
    let mut new = load(600.0, true, 2);
    new.cal.system = 2;
    rig.push(chain_with(new, None, 0.0, |_| {}), 2);
    let heard = rig.blocks(300);
    assert_eq!(rig.proc.active_generation(), 2);
    let dip = heard.iter().filter(|&&db| db < old_db - 3.0).count();
    assert!(dip < 25, "cached preset dipped for {} ms", 2 * dip);
    assert!((heard[299] - old_db).abs() < 0.1);
    eprintln!(
        "cached preset dipped {} ms, steady at {:.2} dBFS",
        dip * 2,
        heard[299]
    );
}
