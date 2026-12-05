//! Cost of the harmonics drive follow on tilted sag/bias layers: eight
//! biased H8/H9 layers with a tilt on every order, stereo at 768 kHz, the
//! harmonics stage alone, with the follow off, held at the reference and
//! with the volume moving (share of the real-time budget, best of several
//! runs on music-level noise, the three cases interleaved so a busy machine
//! weighs on each alike). The layers sit at drive 0 dB (`DRIVE=-6`: lower,
//! every order the drive reaches carrying a term); `TILT=0` drops the tilt,
//! `BIAS=0` swaps the bias for sag, `LOAD=1` makes them load-following
//! layers into the single-ended triode amp's output stage. Pin it to one
//! core:
//!
//! ```text
//! cargo build --release -p audivane-dsp-core --example bench_harmonics_follow
//! taskset -c 2 target/release/examples/bench_harmonics_follow
//! ```

use audivane_dsp_core::Stage;
use audivane_dsp_core::harmonics::Harmonics;
use audivane_dsp_core::harmonics::HarmonicsAnalysisConfig;
use audivane_protocol::{DriveFollow, HarmonicsBias, HarmonicsLayer, HarmonicsTilt, TiltShelf};
use std::hint::black_box;
use std::time::Instant;

const RATE: f64 = 768_000.0;
const BLOCK: usize = 512;
const RUNS: usize = 15;

fn noise(n: usize, seed: u64) -> Vec<f64> {
    let mut s = seed;
    let mut lp = 0.0;
    (0..n)
        .map(|_| {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            let w = (s >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0;
            lp = 0.8 * lp + 0.3 * w;
            lp
        })
        .collect()
}

fn config(follow: bool) -> HarmonicsAnalysisConfig {
    let mut base = HarmonicsAnalysisConfig::from_preset("se_triode_high_mu").unwrap();
    let HarmonicsLayer::Chebyshev(mut l) = base.layers.remove(0) else {
        panic!("a Chebyshev preset")
    };
    l.levels_db = [None, None, None, None, None, None, Some(-60.0), Some(-62.0)];
    l.drive_db = std::env::var("DRIVE")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0.0);
    l.amount = 1.0;
    l.sag = None;
    l.bias = Some(HarmonicsBias::default());
    let tilt = std::env::var("TILT").map_or(true, |v| v != "0");
    l.tilt = tilt.then(|| {
        Box::new(HarmonicsTilt {
            low: TiltShelf::new(100.0, 6.0),
            high: TiltShelf::new(2_000.0, -3.0),
            low_even: true,
            orders: [None; 8],
        })
    });
    let bias = std::env::var("BIAS").map_or(true, |v| v != "0");
    if !bias {
        l.bias = None;
        l.sag = Some(audivane_protocol::HarmonicsSag::default());
    }
    let load = std::env::var("LOAD").is_ok_and(|v| v == "1");
    if load {
        l.load_law = Some(audivane_protocol::HarmonicsLoadLaw::new(0.5));
        base.output_stage = Some(
            audivane_protocol::output_stage::output_stage_preset("set_triode")
                .unwrap()
                .to_stage(None),
        );
    }
    HarmonicsAnalysisConfig {
        layers: vec![HarmonicsLayer::Chebyshev(l); 8],
        drive_follows_volume: follow.then(|| DriveFollow::new(-20.0)),
        volume_position: None,
        ..base
    }
}

/// One case: its stage and whether the volume moves.
struct Case {
    stage: Harmonics,
    moving: bool,
    best: f64,
}

impl Case {
    fn new(cfg: &HarmonicsAnalysisConfig, moving: bool) -> Self {
        let mut stage = Harmonics::try_analysis(cfg, RATE, 2).unwrap();
        stage.set_master_volume_db(-20.0);
        Self {
            stage,
            moving,
            best: f64::INFINITY,
        }
    }

    /// One pass over `l0`/`r0`: its share of the real-time budget kept if
    /// best (1.0: one second of stereo takes one second); `moving` swings
    /// the volume between -30 and -10 dB.
    fn run(&mut self, l0: &[f64], r0: &[f64]) {
        let (mut l, mut r) = (l0.to_vec(), r0.to_vec());
        let t = Instant::now();
        for (i, (a, b)) in l.chunks_mut(BLOCK).zip(r.chunks_mut(BLOCK)).enumerate() {
            if self.moving {
                // A slow swing: the offset ramps on every block.
                let ph = (i % 256) as f64 / 256.0 * std::f64::consts::TAU;
                self.stage.set_master_volume_db(-20.0 + 10.0 * ph.sin());
            }
            self.stage.process(&mut [a, b]);
        }
        let share = t.elapsed().as_secs_f64() / (l0.len() as f64 / RATE);
        self.best = self.best.min(share);
        black_box(&l);
    }
}

fn main() {
    let n = 1 << 18;
    let (l0, r0) = (
        noise(n, 0x9E37_79B9_7F4A_7C15),
        noise(n, 0x2545_F491_4F6C_DD1D),
    );
    let mut cases = [
        ("follow off", Case::new(&config(false), false)),
        ("follow held", Case::new(&config(true), false)),
        ("follow moving", Case::new(&config(true), true)),
    ];
    // Interleaved, so a busy machine weighs on every case alike.
    for _ in 0..RUNS {
        for (_, c) in &mut cases {
            c.run(&l0, &r0);
        }
    }
    println!("eight biased tilted H8/H9 layers, stereo 768 kHz, harmonics stage alone");
    if std::env::var("LOAD").is_ok_and(|v| v == "1") {
        println!("(load-following, into an output stage)");
    }
    for (name, c) in &cases {
        println!("{name:14} {:6.1} % of real time", c.best * 100.0);
    }
}
