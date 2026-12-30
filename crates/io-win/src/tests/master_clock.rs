//! The master clock as the processor sees it: every DAC reading reaches
//! `dac_read` with the frames still staged for the next write counted
//! once, and anything a follower cannot follow (a clock gap, a new
//! underrun, a lost device) reaches `output_gap(0)` before the next
//! reading does.

use super::*;

/// [`TestProcessor`] that counts the frames it renders (and the silence
/// the driver inserts) and logs what the clock tells it.
struct ClockProc {
    inner: TestProcessor,
    rendered: u64,
}

fn log(ev: ClockEv) {
    world().clock.lock().unwrap().push(ev);
}

impl EngineAudioProcessor for ClockProc {
    fn process_block(
        &mut self,
        active_sink: SinkChoice,
        dsp_in: &[f32],
        direct_in: &[f32],
        out: &mut [i32],
        channels: usize,
        ratio: RateRatio,
        graph_rate: u32,
        in_pos: u64,
    ) {
        self.rendered += (out.len() / channels) as u64;
        self.inner.process_block(
            active_sink,
            dsp_in,
            direct_in,
            out,
            channels,
            ratio,
            graph_rate,
            in_pos,
        );
    }

    fn run_selftest_direct(&mut self, input: &[f32], out: &mut [i32]) {
        self.inner.run_selftest_direct(input, out);
    }

    fn poll_updates(&mut self, sink: SinkChoice, rate: u32, ratio: RateRatio, b: bool) {
        self.inner.poll_updates(sink, rate, ratio, b);
    }

    fn latency_out_frames(&self, sink: SinkChoice) -> usize {
        self.inner.latency_out_frames(sink)
    }

    fn reset_dsp_state(&mut self) {
        self.inner.reset_dsp_state();
    }

    fn dac_read(&mut self, delay: i64, _time_ns: u64) {
        log(ClockEv::Read {
            rendered: self.rendered,
            delay,
        });
    }

    fn output_gap(&mut self, frames: usize) {
        self.rendered += frames as u64;
        log(ClockEv::Gap(frames));
    }
}

fn spawn_clock(cfg: EngineDriverConfig) -> Driver<FakeSystem> {
    let neg: RatioNegotiator = Arc::new(|_, _, _, _, _, _| NegotiatedChain::default());
    let p = ClockProc {
        inner: TestProcessor {
            tail: 0,
            resets: Arc::default(),
            measurement_route: None,
        },
        rendered: 0,
    };
    let eps = FakeSystem::endpoints(2).unwrap();
    Driver::<FakeSystem>::spawn_with(cfg, p, Some(neg), None, eps).unwrap()
}

/// One reading and the `dac_read` it produced.
#[derive(Clone, Copy, Debug)]
struct Pair {
    open: usize,
    written: u64,
    raw: i64,
    gap: bool,
    rendered: u64,
    delay: i64,
    /// An `output_gap(0)` since the previous `dac_read`.
    invalidated: bool,
}

/// Pair each reading with its `dac_read`, checking the order: nothing
/// else comes between them except the `output_gap(0)` a clock gap causes.
fn pairs(log: &[ClockEv]) -> Vec<Pair> {
    let mut out = Vec::new();
    let mut pending: Option<Pair> = None;
    let mut invalidated = false;
    for (i, ev) in log.iter().enumerate() {
        match *ev {
            ClockEv::Reading {
                open,
                written,
                delay,
                gap,
            } => {
                assert!(pending.is_none(), "event {i}: a reading never read");
                pending = Some(Pair {
                    open,
                    written,
                    raw: delay,
                    gap,
                    rendered: 0,
                    delay: 0,
                    invalidated: false,
                });
            }
            ClockEv::Gap(frames) => {
                if let Some(p) = &pending {
                    assert!(p.gap && frames == 0, "event {i}: {ev:?} within {p:?}");
                }
                invalidated |= frames == 0;
            }
            ClockEv::Read { rendered, delay } => {
                let mut p = pending.take().expect("dac_read without a reading");
                p.rendered = rendered;
                p.delay = delay;
                p.invalidated = invalidated;
                invalidated = false;
                out.push(p);
            }
        }
    }
    out
}

fn snapshot() -> Vec<ClockEv> {
    world().clock.lock().unwrap().clone()
}

fn readings() -> usize {
    snapshot()
        .iter()
        .filter(|e| matches!(e, ClockEv::Reading { .. }))
        .count()
}

/// 44.1 kHz at x4 on a 441-frame period: each period's input renders
/// 444 or 440 frames, leaving 3, 2, 1 or 0 for the next write. The
/// processor's position (frames rendered less the delay it is told) moves
/// exactly with the DAC's (frames written less its raw delay).
#[test]
fn staged_frames_count_once_in_the_master_position() {
    let _l = serial();
    let core = reset_world(&[176_400, 192_000]);
    world().period_frames.store(441, Ordering::SeqCst);
    let d = spawn_clock(config(RateTarget::Ratio(4)));
    let (f, _) = sequence(4410, 21);
    play(&core, EP_DSP, 44_100, &f);
    wait_for("the stream to stop", 10, || {
        world().stops.load(Ordering::SeqCst) >= 1
    });
    d.stop();
    let open = world()
        .opens
        .lock()
        .unwrap()
        .iter()
        .position(|&rate| rate == 176_400)
        .expect("an open at 176.4 kHz");
    let pairs: Vec<Pair> = pairs(&snapshot())
        .into_iter()
        .filter(|p| p.open == open)
        .collect();
    assert!(pairs.len() >= 8, "{} readings", pairs.len());
    let staged: Vec<i64> = pairs.iter().map(|p| p.delay - p.raw).collect();
    assert!(staged.iter().all(|s| (0..=3).contains(s)), "{staged:?}");
    let mut kinds = staged.clone();
    kinds.sort_unstable();
    kinds.dedup();
    assert!(kinds.len() >= 2, "staging not exercised: {staged:?}");
    let offset = |p: &Pair| p.rendered as i64 - p.delay - (p.written as i64 - p.raw);
    let first = offset(&pairs[0]);
    for (i, p) in pairs.iter().enumerate() {
        assert_eq!(offset(p), first, "reading {i}: {p:?}, staged {staged:?}");
    }
}

/// Startup readings that report a clock gap, then one mid-stream: each
/// invalidates the position before it reaches `dac_read`, and no other
/// reading does.
#[test]
fn clock_gaps_invalidate_before_the_reading_is_used() {
    let _l = serial();
    let core = reset_world(&[48_000]);
    world().clock_gaps.store(3, Ordering::SeqCst);
    let d = spawn_clock(config(RateTarget::Off));
    let c = Arc::clone(&core);
    let client = std::thread::spawn(move || {
        let (f, _) = sequence(24_000, 23);
        play(&c, EP_DSP, 48_000, &f);
    });
    wait_for("steady readings", 5, || readings() >= 10);
    world().clock_gaps.store(1, Ordering::SeqCst);
    let r0 = readings();
    wait_for("readings after the gap", 5, || readings() >= r0 + 5);
    let log = snapshot();
    client.join().unwrap();
    d.stop();
    let pairs = pairs(&log);
    for (i, p) in pairs.iter().enumerate() {
        assert_eq!(p.invalidated, p.gap, "reading {i}: {p:?}");
    }
    let gaps: Vec<usize> = (0..pairs.len()).filter(|&i| pairs[i].gap).collect();
    assert_eq!(gaps.len(), 4, "{gaps:?}");
    assert_eq!(&gaps[..3], &[0, 1, 2]);
    assert!(gaps[3] >= 10, "{gaps:?}");
}

/// A new underrun invalidates the position once, before the first
/// reading after it, and later periods with no new underrun do not.
#[test]
fn a_new_underrun_invalidates_once_before_the_next_reading() {
    let _l = serial();
    let core = reset_world(&[48_000]);
    let d = spawn_clock(config(RateTarget::Off));
    let c = Arc::clone(&core);
    let client = std::thread::spawn(move || {
        let (f, _) = sequence(24_000, 29);
        play(&c, EP_DSP, 48_000, &f);
    });
    wait_for("steady readings", 5, || readings() >= 10);
    let i0 = snapshot().len();
    world().underruns.store(1, Ordering::SeqCst);
    let r0 = readings();
    wait_for("readings after the underrun", 5, || readings() >= r0 + 6);
    let log = snapshot();
    client.join().unwrap();
    d.stop();
    assert!(!pairs(&log).iter().any(|p| p.gap));
    let after = &log[i0..];
    let at: Vec<usize> = (0..after.len())
        .filter(|&i| after[i] == ClockEv::Gap(0))
        .collect();
    assert_eq!(at.len(), 1, "{after:?}");
    // The underrun may land after one period's reading; it is counted at
    // the end of that period, before the next wakeup reads the clock.
    let before = after[..at[0]]
        .iter()
        .filter(|e| matches!(e, ClockEv::Reading { .. }))
        .count();
    assert!(before <= 1, "{after:?}");
}

/// A lost device: the old stream's position is invalidated before the
/// reopened device's first reading reaches the processor.
#[test]
fn a_lost_device_invalidates_before_the_reopened_device_reads() {
    let _l = serial();
    let core = reset_world(&[48_000]);
    let d = spawn_clock(config(RateTarget::Off));
    let c = Arc::clone(&core);
    let client = std::thread::spawn(move || {
        let (f, _) = sequence(48_000, 31);
        play(&c, EP_DSP, 48_000, &f);
    });
    wait_for("steady readings", 5, || readings() >= 10);
    let lost_open = pairs(&snapshot()).last().expect("readings").open;
    world().lose.store(true, Ordering::SeqCst);
    wait_for("a reading on the reopened device", 5, || {
        pairs(&snapshot()).iter().any(|p| p.open > lost_open)
    });
    let log = snapshot();
    client.join().unwrap();
    d.stop();
    let pairs = pairs(&log);
    let first = pairs
        .iter()
        .position(|p| p.open > lost_open)
        .expect("a reopened device");
    assert!(first > 0);
    assert_eq!(pairs[first - 1].open, lost_open);
    assert!(pairs[first].invalidated, "{:?}", &pairs[first - 1..=first]);
}
