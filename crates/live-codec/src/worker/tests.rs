use super::*;

const LATENCY: usize = 4096;

#[test]
fn latency_rounds_up_only_after_adding_the_period() {
    for (kind, rate, pending) in [
        (1, 128, 3072),
        (2, 64, 8145),
        (2, 96, 6993),
        (2, 128, 5841),
        (2, 160, 5841),
        (2, 192, 4689),
        (2, 256, 4689),
        (2, 320, 4689),
        (3, 128, 1761),
        (4, 128, 3776),
    ] {
        for period in 1..=4096 {
            let delay = latency_frames(kind, rate, period).unwrap();
            let minimum = pending - 1 + period.max(512) + period;
            assert!(delay.is_multiple_of(BLOCK));
            assert!((minimum..minimum + BLOCK).contains(&delay));
            assert!(delay <= BACKLOG_BLOCKS * BLOCK);
        }
    }
}

#[test]
fn empty_resets_wake_the_worker_even_during_reopen() {
    let (opened, events) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let caller = thread::current().id();
    let initial = std::cell::Cell::new(true);
    let mut worker = Worker::start(LATENCY, move || {
        assert_ne!(thread::current().id(), caller);
        if !initial.replace(false) {
            opened.send(()).unwrap();
            gate.recv_timeout(OFFLINE_TIMEOUT).unwrap();
        }
        Ok(Echo)
    })
    .unwrap();
    worker.reset();
    for _ in 0..32 {
        events.recv_timeout(OFFLINE_TIMEOUT).unwrap();
        worker.reset();
        release.send(()).unwrap();
    }
    events.recv_timeout(OFFLINE_TIMEOUT).unwrap();
    release.send(()).unwrap();
}

#[path = "../../../../test-support/no_alloc.rs"]
mod no_alloc;

#[global_allocator]
static ALLOCATOR: no_alloc::Counting = no_alloc::Counting::new(None);

#[derive(Default)]
struct Buffered {
    samples: Vec<f32>,
}

impl Codec for Buffered {
    fn push(&mut self, input: &[f32; BLOCK * 2], output: &mut [f32]) -> i32 {
        self.samples.extend_from_slice(input);
        // Alternate zero and non-block-aligned bursts as a real decoder does.
        if self.samples.len() < 3 * BLOCK * 2 {
            return 0;
        }
        let n = self.samples.len() - 14;
        output[..n].copy_from_slice(&self.samples[..n]);
        self.samples.drain(..n);
        (n / 2) as i32
    }
}

#[test]
fn offline_timeline_is_sample_exact_across_partitions_and_seeks() {
    let mut worker = Worker::start(LATENCY, || Ok(Buffered::default())).unwrap();
    worker.set_offline();
    for size in [1, 127, 512, 65536] {
        let mut left: Vec<_> = (0..70003)
            .map(|i| ((i * 173 % 1024) as f64 - 512.) / 256.)
            .collect();
        let mut right: Vec<_> = left.iter().map(|x| -x * 0.5).collect();
        let original = [left.clone(), right.clone()];
        worker.reset();
        for (l, r) in left.chunks_mut(size).zip(right.chunks_mut(size)) {
            assert!(worker.process(l, r));
        }
        for (got, input) in [left, right].iter().zip(original) {
            assert!(got[..LATENCY].iter().all(|&x| x == 0.));
            for (&sample, expected) in got[LATENCY..].iter().zip(input) {
                assert_eq!(sample, expected.clamp(-1., 1.));
            }
        }
    }
}

struct Echo;

impl Codec for Echo {
    fn push(&mut self, input: &[f32; BLOCK * 2], output: &mut [f32]) -> i32 {
        output[..input.len()].copy_from_slice(input);
        BLOCK as i32
    }
}

#[test]
fn live_deadlines_and_reset_do_not_allocate() {
    let mut worker = Worker::start(LATENCY, || Ok(Echo)).unwrap();
    // Request a completion signal for deterministic interleaving. Only the
    // test harness waits on it, process still uses the live path.
    worker.shared.offline.store(true, Ordering::Release);
    for i in 0..=LATENCY / BLOCK {
        let mut left = [0.5; BLOCK];
        let mut right = [-0.25; BLOCK];
        no_alloc::arm();
        let ok = worker.process(&mut left, &mut right);
        let calls = no_alloc::disarm();
        assert!(ok);
        assert_eq!(calls, 0);
        let audible = i == LATENCY / BLOCK;
        assert_eq!(left, [if audible { 0.5 } else { 0. }; BLOCK]);
        assert_eq!(right, [if audible { -0.25 } else { 0. }; BLOCK]);
        worker.progress.recv_timeout(OFFLINE_TIMEOUT).unwrap();
    }
    no_alloc::arm();
    worker.reset();
    let ok = worker.process(&mut [0.7; 1], &mut [0.2; 1]);
    let calls = no_alloc::disarm();
    assert!(ok);
    assert_eq!(calls, 0);
}

struct Broken(i32);
impl Codec for Broken {
    fn push(&mut self, _: &[f32; BLOCK * 2], output: &mut [f32]) -> i32 {
        output[0] = f32::NAN;
        self.0
    }
}

#[test]
fn missing_output_invalid_results_and_bad_input_latch_until_reset() {
    for result in [0, -1, CAPACITY as i32 + 1, 1] {
        let mut worker = Worker::start(LATENCY, move || Ok(Broken(result))).unwrap();
        worker.shared.offline.store(true, Ordering::Release);
        let mut l = [1.; LATENCY + 1];
        let mut r = [-1.; LATENCY + 1];
        if result != 0 {
            let _ = worker.process(&mut l[..BLOCK], &mut r[..BLOCK]);
            worker.progress.recv_timeout(OFFLINE_TIMEOUT).unwrap();
        }
        assert!(!worker.process(&mut l, &mut r));
        assert!(l.into_iter().chain(r).all(|s| s == 0.));
        assert!(!worker.process(&mut [1.], &mut [-1.]));
        worker.reset();
        assert!(worker.process(&mut [1.], &mut [-1.]));
        assert!(!worker.process(&mut [1., f64::INFINITY], &mut [1., 1.]));
        worker.reset();
        assert!(!worker.process(&mut [1.], &mut []));
    }
}

#[test]
fn reset_with_full_input_and_an_in_flight_packet_starts_cleanly() {
    struct Paused(Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>);
    impl Codec for Paused {
        fn push(&mut self, input: &[f32; BLOCK * 2], output: &mut [f32]) -> i32 {
            if let Some((entered, gate)) = self.0.take() {
                entered.send(()).unwrap();
                gate.recv_timeout(OFFLINE_TIMEOUT).unwrap();
                return -1;
            }
            Echo.push(input, output)
        }
    }
    let (release, gate) = mpsc::channel();
    let (enter, entered) = mpsc::channel();
    let gate = std::cell::RefCell::new(Some((enter, gate)));
    let mut worker = Worker::start(LATENCY, move || Ok(Paused(gate.take()))).unwrap();
    let mut l = [0.; LATENCY];
    let mut r = [0.; LATENCY];
    assert!(worker.process(&mut l[..BLOCK], &mut r[..BLOCK]));
    entered.recv_timeout(OFFLINE_TIMEOUT).unwrap();
    worker.reset();
    for _ in 0..(2 * BACKLOG_BLOCKS * BLOCK / LATENCY + 1) {
        l.fill(0.75);
        r.fill(0.5);
        no_alloc::arm();
        let ok = worker.process(&mut l, &mut r);
        worker.reset();
        let calls = no_alloc::disarm();
        assert!(ok);
        assert_eq!(calls, 0);
    }
    release.send(()).unwrap();
    worker.set_offline();
    l.fill(-0.25);
    r.fill(0.125);
    assert!(worker.process(&mut l, &mut r));
    assert!(l.iter().chain(&r).all(|s| *s == 0.));
    assert!(worker.process(&mut l, &mut r));
    assert_eq!(l, [-0.25; LATENCY]);
    assert_eq!(r, [0.125; LATENCY]);
}

#[test]
fn late_publication_straddling_the_ring_end_skips_only_stale_frames() {
    let mut worker = Worker::start(LATENCY, || Ok(Echo)).unwrap();
    let (mut tx, rx) = RingBuffer::new(8);
    worker.output = rx;
    let old = || Frame {
        generation: 1,
        stereo: [1., 1.],
    };
    for _ in 0..5 {
        assert!(tx.push(old()).is_ok());
    }
    worker.reset();
    for _ in 0..5 {
        assert!(tx.push(old()).is_ok());
    }
    for n in [0.25, 0.5] {
        assert!(
            tx.push(Frame {
                generation: 2,
                stereo: [n, -n]
            })
            .is_ok()
        );
    }
    worker.silence = 0;
    let mut left = [0.; 2];
    let mut right = [0.; 2];
    no_alloc::arm();
    let ok = worker.process(&mut left, &mut right);
    let calls = no_alloc::disarm();
    assert!(ok);
    assert_eq!(left, [0.25, 0.5]);
    assert_eq!(right, [-0.25, -0.5]);
    assert_eq!(calls, 0);
}

#[test]
fn live_underrun_before_packet_completion_mutes_without_submitting_early() {
    let mut worker = Worker::start(LATENCY, || Ok(Echo)).unwrap();
    let (input, queued) = RingBuffer::new(1);
    worker.input = input;
    let (mut output, frames) = RingBuffer::new(BLOCK);
    worker.output = frames;
    worker.silence = 0;
    for _ in 0..BLOCK - 2 {
        assert!(
            output
                .push(Frame {
                    generation: 1,
                    stereo: [0.25, -0.25],
                })
                .is_ok()
        );
    }
    let mut left = [1.; BLOCK];
    let mut right = [-1.; BLOCK];
    no_alloc::arm();
    let ok = worker.process(&mut left, &mut right);
    let calls = no_alloc::disarm();
    assert!(!ok);
    assert_eq!(calls, 0);
    assert!(queued.is_empty());
    assert!(left.iter().chain(&right).all(|&s| s == 0.));
}

#[test]
fn initialization_failure_and_failed_reopen_are_reported() {
    assert!(Worker::start::<Echo>(LATENCY, || Err("open failed".into())).is_err());
    let opens = std::cell::Cell::new(0);
    let mut worker = Worker::start(LATENCY, move || {
        opens.set(opens.get() + 1);
        if opens.get() == 2 {
            Err("reopen failed".into())
        } else {
            Ok(Echo)
        }
    })
    .unwrap();
    worker.set_offline();
    worker.reset();
    worker.progress.recv_timeout(OFFLINE_TIMEOUT).unwrap();
    assert!(worker.faulted());
    let mut l = [1.; LATENCY + 1];
    let mut r = [-1.; LATENCY + 1];
    assert!(!worker.process(&mut l, &mut r));
    assert!(l.iter().chain(&r).all(|s| *s == 0.));
    assert!(!worker.process(&mut l, &mut r));
    worker.reset();
    l[0] = 0.5;
    assert!(worker.process(&mut l, &mut r));
    assert_eq!(l[LATENCY], 0.5);
}
