use super::*;
use audivane_dsp_core::Stage;
use audivane_dsp_core::harmonics::Harmonics;
use audivane_protocol::HarmonicsConfig;

/// One block of `chans` (one or two channels) through `stage`, tapped
/// as the chain does (mono sum, channels 0 and 1; the input as
/// `delayed`, `chans` delayed by the stage's latency).
pub(super) fn push_block(
    rt: &mut HarmonicsLiveRt,
    stage: &mut Harmonics,
    chans: &[&[f64]],
    delayed: &[Vec<f64>],
    rate: u32,
    side: u8,
    config: Option<&Arc<ChainConfig>>,
) {
    let n = chans[0].len();
    let mut ys: Vec<Vec<f64>> = chans.iter().map(|c| c.to_vec()).collect();
    {
        let mut refs: Vec<&mut [f64]> = ys.iter_mut().map(|v| &mut v[..]).collect();
        stage.process(&mut refs);
    }
    let k = chans.len() as f64;
    let mono = |v: &[Vec<f64>], i: usize| (v.iter().map(|c| c[i]).sum::<f64>() / k) as f32;
    let xs = delayed;
    let xi: Vec<f32> = (0..n).map(|i| mono(xs, i)).collect();
    let yi: Vec<f32> = (0..n).map(|i| mono(&ys, i)).collect();
    let x0: Vec<f32> = xs[0].iter().map(|&v| v as f32).collect();
    let x1: Vec<f32> = xs[xs.len().min(2) - 1].iter().map(|&v| v as f32).collect();
    let mut layers = [LiveLayer::default(); HARMONICS_TAP_LAYERS];
    let n_layers = stage.live_layers(&mut layers);
    rt.push(
        Some(HarmonicsTap {
            input: &xi,
            output: &yi,
            input0: &x0,
            input1: &x1,
            channels: chans.len(),
            side,
            linear_gain: stage.linear_gain(),
            drive_offset_db: stage.drive_offset_db(),
            volume_db: f64::NAN,
            load_gain: stage.load_calibration_gain(),
            source_cut_db: stage.source_headroom_db(),
            ramping: stage.level_ramping(),
            layers: &layers[..n_layers],
            dc: stage
                .live_dc(0)
                .zip(stage.live_dc(chans.len().min(2) - 1))
                .map(|(a, b)| [a, b]),
        }),
        true,
        rate,
        config,
    );
}

/// Both ends of fresh rings, watched, and an analyser, without the
/// thread: the tests drive it by hand.
pub(super) struct Harness {
    pub rt: HarmonicsLiveRt,
    pub rx: Rx,
    pub an: Analyzer,
    /// The last input samples per channel, for the tap's delay.
    history: Vec<Vec<f64>>,
    /// The chain config the blocks carry (`None`: none, so no quiet
    /// reference).
    pub config: Option<Arc<ChainConfig>>,
}

pub(super) fn harness() -> Harness {
    let (sample_tx, sample_rx) = rtrb::RingBuffer::<TapFrame>::new(SAMPLE_RING);
    let (header_tx, header_rx) = rtrb::RingBuffer::<Header>::new(HEADER_RING);
    Harness {
        rt: HarmonicsLiveRt {
            samples: sample_tx,
            headers: header_tx,
            enabled: Arc::new(AtomicBool::new(true)),
            epoch: 1,
            gap: false,
            written: 0,
            master_volume_db: f64::NAN,
        },
        rx: Rx {
            samples: sample_rx,
            headers: header_rx,
            consumed: 0,
        },
        an: Analyzer::new(Instant::now()),
        history: Vec::new(),
        config: None,
    }
}

impl Harness {
    /// One block of `chans` (one or two channels) through `stage`,
    /// tapped as the chain does (mono sum, channels 0 and 1).
    pub fn block(&mut self, stage: &mut Harmonics, chans: &[&[f64]], rate: u32, side: u8) {
        let lat = stage.latency_frames();
        self.history.resize_with(chans.len(), Vec::new);
        let delayed: Vec<Vec<f64>> = chans
            .iter()
            .zip(&mut self.history)
            .map(|(c, h)| {
                h.resize(lat.max(h.len()), 0.0);
                let all: Vec<f64> = h[h.len() - lat..].iter().chain(c.iter()).copied().collect();
                *h = all[all.len() - lat..].to_vec();
                all[..c.len()].to_vec()
            })
            .collect();
        push_block(
            &mut self.rt,
            stage,
            chans,
            &delayed,
            rate,
            side,
            self.config.as_ref(),
        );
    }

    /// `chans` in blocks of 1024, the analyser draining after each.
    pub fn feed(&mut self, stage: &mut Harmonics, chans: &[&[f64]], rate: u32) {
        let n = chans[0].len();
        let mut at = 0;
        while at < n {
            let end = (at + 1024).min(n);
            let block: Vec<&[f64]> = chans.iter().map(|c| &c[at..end]).collect();
            self.block(stage, &block, rate, 0);
            self.an.drain(&mut self.rx, Instant::now());
            at = end;
        }
    }

    pub fn frame(&mut self) -> HarmonicsLive {
        self.an.due = Instant::now();
        self.an.step(Instant::now()).unwrap()
    }
}

pub(super) fn sines(n: usize, rate: f64, f: &[(f64, f64)]) -> Vec<f64> {
    (0..n)
        .map(|i| {
            f.iter()
                .map(|(hz, a)| a * (2.0 * std::f64::consts::PI * hz * i as f64 / rate).sin())
                .sum()
        })
        .collect()
}

/// A stage with H2 alone at `db` (no DC blocker: the measured level is
/// the steady one).
fn h2_only(db: f64) -> HarmonicsConfig {
    let mut cfg = HarmonicsConfig::from_preset("se_triode_high_mu").unwrap();
    let audivane_protocol::HarmonicsLayer::Chebyshev(l) =
        &mut crate::harmonics_test_wiring::layers(&mut cfg)[0]
    else {
        panic!("a Chebyshev preset");
    };
    l.levels_db = [Some(db), None, None, None, None, None, None, None];
    l.drive_db = 0.0;
    l.amount = 1.0;
    cfg
}

/// The knob sits before the stage's devices: the split is the stage's
/// at the volume now, not at full volume.
#[test]
fn the_split_follows_the_volume() {
    let rate = 96_000;
    let cfg = HarmonicsConfig::from_preset("se_triode_high_mu").unwrap();
    let at = audivane_dsp_core::harmonics::at_wiring_volume(&cfg, -12.0);
    let readout = audivane_dsp_core::harmonics::wiring_readout(&at, f64::from(rate), None).unwrap();
    let want_h2 = readout.points[0].harmonics_db[0];
    let reference = audivane_dsp_core::harmonics::wiring_readout(&cfg, f64::from(rate), None)
        .unwrap()
        .points[0]
        .harmonics_db[0];
    assert!(reference - want_h2 > 6.0, "{reference} vs {want_h2}");
    let x = sines(rate as usize, f64::from(rate), &[(1000.0, 1.0)]);
    let mut analyzer = response_tests::render_playback(&cfg, &x, Some(-12.0));
    let f = analyzer.step(Instant::now()).unwrap();
    assert_eq!(f.split, HarmonicsLiveSplit::Orders, "{:?}", f.split_note);
    let h2 = f.parts.iter().find(|p| p.key == "h2").unwrap();
    assert!(
        (h2.level_db - want_h2).abs() < 0.3,
        "h2 {} vs readout {want_h2}",
        h2.level_db
    );
}

/// A sine through a stage of known harmonics: the added level is the
/// stage's THD at that level, the per-order parts its harmonics, and no
/// level change at full drive.
#[test]
fn a_sine_reads_the_stage_harmonics() {
    let rate = 96_000;
    let cfg = HarmonicsConfig::from_preset("se_triode_high_mu").unwrap();
    let readout =
        audivane_dsp_core::harmonics::wiring_readout(&cfg, f64::from(rate), None).unwrap();
    let p0 = &readout.points[0];
    // A full-scale 1 kHz sine (the readout's first point).
    let x = sines(rate as usize, f64::from(rate), &[(1000.0, 1.0)]);
    let mut analyzer = response_tests::render_playback(&cfg, &x, None);
    let f = analyzer.step(Instant::now()).unwrap();
    assert_eq!(f.state, HarmonicsLiveState::Playing);
    assert_eq!(f.split, HarmonicsLiveSplit::Orders);
    let (_, dc) = analyzer
        .dc_seed()
        .expect("callback supplies the blocker state");
    assert!(dc[0].abs() > 1e-3);
    assert_eq!(dc[0], dc[1]);
    let h2 = f.parts.iter().find(|p| p.key == "h2").unwrap();
    let want_h2 = p0.harmonics_db[0];
    assert!(
        (h2.level_db - want_h2).abs() < 0.3,
        "h2 {} vs readout {want_h2}",
        h2.level_db
    );
    assert!(
        (f.added_db - p0.thd_db).abs() < 0.3,
        "{} vs {}",
        f.added_db,
        p0.thd_db
    );
    assert!((f.music_level_dbfs - 0.0).abs() < 0.05);
    assert!(f.music.len() > 200 && f.music.len() == f.added.len());
}

#[test]
fn an_empty_fitted_curve_keeps_the_live_analyzer_running() {
    let mut cfg = HarmonicsConfig::from_preset("se_triode_high_mu").unwrap();
    crate::harmonics_test_wiring::layers(&mut cfg).clear();
    let x = sines(96_000, 96_000.0, &[(1000.0, 0.5)]);
    let mut analyzer = response_tests::render_playback(&cfg, &x, None);
    let frame = analyzer.step(Instant::now()).unwrap();
    assert_eq!(frame.state, HarmonicsLiveState::Playing);
}

/// The interleaving that desynchronized the rings: a block lands while
/// a new subscription discards the queued headers, so its frames stay
/// queued without one. The analyser skips them by count and reads the
/// next block's own frames under its own header.
#[test]
fn a_header_lost_at_subscription_never_shifts_the_stream() {
    let mut h = harness();
    let cfg = h2_only(-30.0);
    // A 48 kHz block queued, then (the race) its header discarded.
    let mut s48 = Harmonics::try_new(&cfg, 48_000.0, 1).unwrap();
    let old = vec![0.25; 700];
    h.block(&mut s48, &[&old], 48_000, 0);
    h.rx.discard_headers();
    // The music at 96 kHz: distinct values, so a shifted read shows.
    let mut s96 = Harmonics::try_new(&cfg, 96_000.0, 1).unwrap();
    let ramp: Vec<f64> = (0..fft_size(96_000))
        .map(|i| (i % 1000) as f64 * 1e-4)
        .collect();
    for block in ramp.chunks(1024) {
        h.block(&mut s96, &[block], 96_000, 0);
        h.an.drain(&mut h.rx, Instant::now());
    }
    assert_eq!(h.an.rate, 96_000);
    assert_eq!(h.an.filled, ramp.len());
    let [x, ..] = h.an.window();
    for (i, (&got, &want)) in x.iter().zip(&ramp).enumerate() {
        assert!((got - want).abs() < 1e-6, "frame {i}: {got} vs {want}");
    }
    assert_eq!(h.rx.consumed, h.rt.written);
}

/// A sample ring full of frames whose headers were discarded (a reopen
/// mid-subscription) does not wedge the analysis: the analyser discards
/// them and resyncs.
#[test]
fn a_full_ring_without_headers_recovers() {
    let mut h = harness();
    let cfg = h2_only(-30.0);
    let mut stage = Harmonics::try_new(&cfg, 96_000.0, 1).unwrap();
    let x = sines(1024, 96_000.0, &[(1000.0, 0.5)]);
    while h.rt.samples.slots() >= x.len() {
        h.block(&mut stage, &[&x], 96_000, 0);
    }
    h.block(&mut stage, &[&x], 96_000, 0);
    assert!(h.rt.gap, "the ring is full");
    h.rx.discard_headers();
    let sines = sines(fft_size(96_000) * 2, 96_000.0, &[(1000.0, 0.5)]);
    h.feed(&mut stage, &[&sines], 96_000);
    assert_eq!(h.an.filled, fft_size(96_000));
    let f = h.frame();
    assert_eq!(f.state, HarmonicsLiveState::Playing);
    assert_eq!(h.rx.consumed, h.rt.written);
}
