//! Tests for the engine driver.

use super::*;
use crate::error::PwError;
use crate::lifecycle::{DeviceBackend, DeviceLifecycle, OpenedDevice};
use audivane_protocol::RateRatio;
use audivane_protocol::ipc::{EngineState, SinkChoice};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};

/// A device buffer of `capacity` frames with auto-start off: before
/// `start` nothing frees room; afterwards each `play` frees frames, and
/// a write waits while the device plays.
struct FakePcm {
    capacity: usize,
    filled: usize,
    channels: usize,
    running: bool,
    received: Vec<i32>,
    timeouts: usize,
    /// The next write underruns: recovery prepares the device and
    /// the write returns 0.
    underrun_next: bool,
    restart: bool,
}

impl FakePcm {
    fn play(&mut self, frames: usize) {
        self.filled = self.filled.saturating_sub(frames);
    }
}

impl PcmSink for FakePcm {
    fn room(&mut self) -> Option<usize> {
        Some(self.capacity - self.filled)
    }

    fn needs_restart(&self) -> bool {
        self.restart
    }

    fn write_silence(&mut self, frames: usize) -> Option<usize> {
        self.write_all(&vec![0; frames * self.channels], &|| false)
    }

    fn write_all(&mut self, samples: &[i32], _stop: &dyn Fn() -> bool) -> Option<usize> {
        if self.underrun_next {
            self.underrun_next = false;
            self.restart = true;
            self.running = false;
            self.filled = 0;
            return Some(0);
        }
        let frames = samples.len() / self.channels;
        if self.running {
            // Waiting while the device plays frees what is missing.
            self.play((self.filled + frames).saturating_sub(self.capacity));
        }
        let n = frames.min(self.capacity - self.filled);
        self.received
            .extend_from_slice(&samples[..n * self.channels]);
        self.filled += n;
        if n < frames {
            // `write_i32_all_until` waits for room that never comes
            // (about 200 ms) and gives up: the rest is lost.
            self.timeouts += 1;
            return None;
        }
        Some(n)
    }
}

#[test]
fn input_across_a_rate_change_never_reaches_the_old_chain() {
    // Playing 44.1 kHz at 160/147; the graph switched to 48 kHz and the
    // reopen fades out. The ring now holds 48 kHz samples: none of them
    // may go through the 44.1 kHz open (a 1 kHz tone would play at
    // 918.75 Hz). They are discarded and the block is silence.
    let (mut prod, mut cons) = rtrb::RingBuffer::<f32>::new(64);
    for i in 0..32 {
        prod.push(1.0 + i as f32).unwrap();
    }
    let mut dst = [7.0_f32; 16];
    assert_eq!(
        take_block_input(&mut cons, &mut dst, 48_000, 44_100),
        (0, 32)
    );
    assert!(dst.iter().all(|&v| v == 0.0));
    assert_eq!(cons.slots(), 0);
    // At the opened rate the samples play.
    for i in 0..8 {
        prod.push(1.0 + i as f32).unwrap();
    }
    assert_eq!(
        take_block_input(&mut cons, &mut dst, 44_100, 44_100),
        (8, 0)
    );
    assert_eq!(dst[..8], [1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0]);
    assert!(dst[8..].iter().all(|&v| v == 0.0));
}

#[test]
fn a_paused_direct_client_never_silences_a_playing_dsp_one() {
    // A player paused on Direct but still linked, a second one playing
    // on the DSP sink; the driver group runs both nodes. The DSP sink
    // drives the DAC (and a failed open recovers onto it).
    let shared = SharedEngineState::new(&EngineDriverConfig::default());
    let set = |flag: &AtomicBool, on| flag.store(on, Ordering::Release);
    set(&shared.direct_streaming, true);
    set(&shared.direct_has_links, true);
    set(&shared.dsp_streaming, true);
    set(&shared.dsp_has_links, true);
    set(&shared.dsp_client_running, true);
    assert_eq!(shared.pick_sink(), Some(SinkChoice::Dsp));
    // The Direct player resumes: Direct takes the DAC.
    set(&shared.direct_client_running, true);
    assert_eq!(shared.pick_sink(), Some(SinkChoice::Direct));
    // Nothing streams.
    for f in [&shared.direct_streaming, &shared.dsp_streaming] {
        set(f, false);
    }
    assert_eq!(shared.pick_sink(), None);
}

#[test]
fn rational_prefill_fits_the_buffer_and_loses_no_frame() {
    // 44.1 -> 96 kHz, 512-frame periods, a 1536-frame buffer: the three
    // prefill periods plan 512 + 512 + 513 frames.
    let ratio = RateRatio::from_rates(44_100, 96_000);
    let (period_out, ch) = (512u32, 2usize);
    let mut pcm = FakePcm {
        capacity: 1536,
        filled: 0,
        channels: ch,
        running: false,
        received: Vec::new(),
        timeouts: 0,
        underrun_next: false,
        restart: false,
    };
    let mut carry = OutCarry::with_capacity(ratio.max_frames_out(4096) * ch);
    let mut planner = PeriodPlanner::default();
    let mut sent = Vec::new();
    let mut frame = 0i32;
    let mut period = |planner: &mut PeriodPlanner, sent: &mut Vec<i32>| {
        let (n_in, n_out) = planner.plan(ratio, period_out);
        let out: Vec<i32> = (0..n_out)
            .flat_map(|_| {
                frame += 1;
                [frame, -frame]
            })
            .collect();
        planner.commit(n_in, n_out, period_out);
        sent.extend_from_slice(&out);
        out
    };
    let stop = || false;
    let mut planned = 0;
    for _ in 0..3 {
        let out = period(&mut planner, &mut sent);
        planned += out.len() / ch;
        carry.prime_write(&mut pcm, &out, ch, &stop);
    }
    assert_eq!(planned, 1537);
    assert_eq!(pcm.timeouts, 0, "a prefill write waited for room");
    assert_eq!(pcm.filled, 1536);
    // Started: each period played frees room; the carried frame goes
    // out first.
    pcm.running = true;
    for _ in 0..4 {
        pcm.play(period_out as usize);
        let out = period(&mut planner, &mut sent);
        assert_eq!(carry.write_ahead(&mut pcm, ch, &stop).1, CarryNext::Block);
        pcm.write_all(&out, &stop).unwrap();
    }
    assert_eq!(pcm.timeouts, 0);
    assert!(carry.is_empty());
    assert_eq!(pcm.received, sent, "frames lost or reordered");
}

/// Prefill `periods` periods of `period_out` planned frames at `ratio`
/// into a stopped device of `buffer` frames through a carry of the
/// RT thread's size, then run it: `(frames dropped, whether the
/// prefill left frames carried, whether every frame played in order)`.
fn prefill_and_run(ratio: RateRatio, period_out: u32, buffer: usize) -> (usize, bool, bool) {
    prefill_and_run_after_silence(ratio, period_out, buffer, 0)
}

/// [`prefill_and_run`] whose first `silent` primes find no source data
/// and write silence, as the RT thread does ([`prime_silence`]).
fn prefill_and_run_after_silence(
    ratio: RateRatio,
    period_out: u32,
    buffer: usize,
    silent: usize,
) -> (usize, bool, bool) {
    let ch = 2usize;
    let mut pcm = FakePcm {
        capacity: buffer,
        filled: 0,
        channels: ch,
        running: false,
        received: Vec::new(),
        timeouts: 0,
        underrun_next: false,
        restart: false,
    };
    let mut carry = OutCarry::with_capacity(CARRY_MAX_FRAMES * ch);
    let mut planner = PeriodPlanner::default();
    let mut sent = Vec::new();
    let mut frame = 0i32;
    let mut period = |planner: &mut PeriodPlanner, sent: &mut Vec<i32>| {
        let (n_in, n_out) = planner.plan(ratio, period_out);
        let out: Vec<i32> = (0..n_out)
            .flat_map(|_| {
                frame += 1;
                [frame, -frame]
            })
            .collect();
        planner.commit(n_in, n_out, period_out);
        sent.extend_from_slice(&out);
        out
    };
    let stop = || false;
    let mut dropped = 0;
    for p in 0..prefill_periods(buffer as u32, period_out) as usize {
        if p < silent {
            let (_, prime_out) = planner.plan(ratio, period_out);
            assert!(carry.is_empty());
            let n = prime_silence(&mut pcm, &mut planner, prime_out, period_out).unwrap();
            sent.extend(std::iter::repeat_n(0, n * ch));
            continue;
        }
        let out = period(&mut planner, &mut sent);
        dropped += carry.prime_write(&mut pcm, &out, ch, &stop).1;
    }
    assert_eq!(pcm.timeouts, 0, "a prefill write waited for room");
    assert!(pcm.filled <= buffer);
    let carried = !carry.is_empty();
    pcm.running = true;
    for _ in 0..4 {
        pcm.play(period_out as usize);
        let out = period(&mut planner, &mut sent);
        assert_eq!(carry.write_ahead(&mut pcm, ch, &stop).1, CarryNext::Block);
        pcm.write_all(&out, &stop).unwrap();
    }
    (dropped, carried, pcm.received == sent)
}

#[test]
fn a_prefill_never_writes_more_periods_than_the_buffer_holds() {
    // x64: a 65,536-frame period in a 98,304-frame buffer (1.5
    // periods, as a byte-capped USB buffer gives at 3.072 MHz). Two
    // prefill periods lost 32,704 frames to the carry; one fits.
    let x64 = RateRatio::integer(64);
    assert_eq!(prefill_periods(98_304, 65_536), 1);
    assert_eq!(prefill_and_run(x64, 65_536, 98_304), (0, false, true));
    // The same short buffer at any rate (44.1 -> 96 kHz, 512-frame
    // periods, a 928-frame buffer), and a rational x64-range pair.
    let r96 = RateRatio::from_rates(44_100, 96_000);
    assert_eq!(prefill_and_run(r96, 512, 928).0, 0);
    let r2822 = RateRatio::from_rates(48_000, 2_822_400);
    assert_eq!(prefill_and_run(r2822, 60_211, 98_304).0, 0);
    // Buffers of whole periods keep their prefill depth: as many
    // periods as fit, the rational overshoot carried, never dropped.
    assert_eq!(prefill_periods(3 * 512, 512), 3);
    assert_eq!(prefill_periods(2 * 65_536, 65_536), 2);
    assert_eq!(prefill_periods(65_536, 65_536), 1);
    assert_eq!(prefill_and_run(r96, 512, 1536).0, 0);
    assert_eq!(prefill_and_run(r2822, 60_211, 2 * 60_211).0, 0);
}

#[test]
fn the_carry_bound_covers_every_rational_pair() {
    // The prefill carries fewer than ceil(up / down) frames, for any
    // graph rate and any output rate the driver opens: at most 59
    // (48 kHz -> 2.8224 MHz is 294/5).
    let mut worst = 0;
    for &from in audivane_protocol::ALLOWED_RATES {
        for to in crate::lifecycle::MASK_OUTPUT_RATES {
            let r = RateRatio::from_rates(from, to);
            let limit = crate::lifecycle::MAX_RATIONAL_TERM;
            // Pairs past the term limit (44.1 kHz -> 3.072 MHz is
            // 10240/147) are never opened.
            if !r.is_integer() && r.up <= limit && r.down <= limit {
                let bound = (r.up as usize).div_ceil(r.down as usize);
                assert!(bound <= CARRY_MAX_FRAMES, "{from} -> {to}: {bound}");
                worst = worst.max(bound);
                // Silent primes (no source data yet) followed by audio
                // stay within it too, in whole and short buffers.
                for buffer in [3 * 4096, 4096 * 3 / 2] {
                    for silent in 0..=3 {
                        let (dropped, _, in_order) =
                            prefill_and_run_after_silence(r, 4096, buffer, silent);
                        assert!(
                            dropped == 0 && in_order,
                            "{from} -> {to}, buffer {buffer}, {silent} silent: {dropped} dropped"
                        );
                    }
                }
            }
        }
    }
    assert_eq!(worst, 59);
}

use std::sync::atomic::AtomicUsize;

/// Simulate the DAC's period wakeups and graph timeout triggers. A client
/// that gets a trigger too soon delivers silence. The active sink pulls
/// its period through the same input ring helper as the driver.
fn simulate_pacing(
    sink: SinkChoice,
    rate: u32,
    period_in: u32,
    quantum: u32,
    seconds: u64,
) -> (u64, u64, u64) {
    let ns = |frames: u64| frames * 1_000_000_000 / u64::from(rate);
    let q = u64::from(quantum);
    let min_gap_ns = ns(q) / 4;
    let ring_frames = 16 * 1024;
    let (mut dsp_prod, mut dsp_cons) = rtrb::RingBuffer::<f32>::new(ring_frames);
    let (mut direct_prod, mut direct_cons) = rtrb::RingBuffer::<f32>::new(ring_frames);
    let (prod, cons, unused) = match sink {
        SinkChoice::Dsp | SinkChoice::Default => (&mut dsp_prod, &mut dsp_cons, &mut direct_cons),
        SinkChoice::Direct => (&mut direct_prod, &mut direct_cons, &mut dsp_cons),
    };
    for _ in 0..start_cushion_frames(period_in, quantum, ring_frames) {
        prod.push(1.0).unwrap();
    }
    let mut input = vec![0.0; period_in as usize];
    let mut pacer = CyclePacer::default();
    let (mut zero_frames, mut silent_cycles, mut max_triggers) = (0, 0, 0);
    let mut last_cycle_ns: Option<u64> = None;
    let mut fire = |now: u64| {
        let silent = last_cycle_ns.is_some_and(|t| now - t < min_gap_ns);
        silent_cycles += u64::from(silent);
        for _ in 0..quantum {
            prod.push(f32::from(u8::from(!silent))).unwrap();
        }
        last_cycle_ns = Some(now);
    };
    let period_ns = ns(u64::from(period_in));
    let mut wake = period_ns;
    while wake < seconds * 1_000_000_000 {
        drain_ring(unused);
        let (taken, _) = take_block_input(cons, &mut input, rate, rate);
        zero_frames += u64::from(period_in) - taken as u64;

        pacer.consumed(u64::from(period_in), q);
        let mut triggers = 0;
        if pacer.take_due(wake, q, rate) {
            fire(wake);
            triggers += 1;
        }
        let next_wake = wake + period_ns;
        while let Some(due) = pacer.next_due_ns() {
            if due >= next_wake || !pacer.take_due(due, q, rate) {
                break;
            }
            fire(due);
            triggers += 1;
        }
        max_triggers = max_triggers.max(triggers);
        wake = next_wake;
    }
    (zero_frames, silent_cycles, max_triggers)
}

#[test]
fn period_quantum_mismatch_never_zero_fills() {
    for (rate, period_in, quantum) in [
        (88_200, 1881, 1024), // the bug: 1024 scaled linearly vs PipeWire
        (176_400, 3763, 2048),
        (48_000, 1024, 256),  // a client forcing a lower latency
        (48_000, 1024, 1500), // quantum larger than the period
        (44_100, 1024, 512),  // another client requests less than the new default
        (44_100, 1024, 2048), // a server minimum above the new default
        (44_100, 1024, 1024),
        (96_000, 2048, 2048),
        (88_200, 1024, 1024),
    ] {
        let (zeros, silent, _) = simulate_pacing(SinkChoice::Dsp, rate, period_in, quantum, 20);
        assert_eq!(
            (zeros, silent),
            (0, 0),
            "{rate} Hz period {period_in} quantum {quantum}"
        );
    }
}

#[test]
fn small_graph_quanta_keep_both_sinks_fed() {
    for sink in [SinkChoice::Dsp, SinkChoice::Direct] {
        for rate in [44_100, 48_000] {
            for period in [1024, 2048] {
                for quantum in [64, 32] {
                    assert_eq!(
                        simulate_pacing(sink, rate, period, quantum, 20),
                        (0, 0, u64::from(period / quantum)),
                        "{sink:?} at {rate} Hz, period {period}, quantum {quantum}"
                    );
                }
            }
        }
    }
}

#[test]
fn stalled_cycles_cannot_accumulate_more_than_one_period_and_the_carry_limit() {
    let rate = 44_100;
    let (period, quantum) = (2048, 32);
    let mut pacer = CyclePacer::default();
    for _ in 0..100 {
        // No timeouts run while the graph is stalled.
        pacer.consumed(period, quantum);
    }
    let spacing = CyclePacer::spacing_ns(quantum, rate);
    let allowance = period / quantum + CyclePacer::MAX_CARRIED_CYCLES;
    for cycle in 0..allowance {
        let now = cycle * spacing;
        assert!(pacer.take_due(now, quantum, rate));
        assert!(!pacer.take_due(now, quantum, rate));
    }
    assert_eq!(pacer.next_due_ns(), None);
}

#[test]
fn dropping_the_quantum_caps_cycles_earned_from_prior_credit() {
    let mut pacer = CyclePacer::default();
    pacer.consumed(2048, 4096);
    assert_eq!(pacer.next_due_ns(), None);
    pacer.consumed(2048, 32);
    assert_eq!(pacer.owed, 64 + CyclePacer::MAX_CARRIED_CYCLES);

    // Preserve the fractional part and share the cap with already owed work.
    pacer.reset();
    pacer.consumed(147, 4096);
    pacer.owe(7);
    pacer.consumed(2048, 32);
    assert_eq!(pacer.owed, 64 + CyclePacer::MAX_CARRIED_CYCLES);
    assert_eq!(pacer.credit, 19);
}

struct StubBackend {
    released_reservations: usize,
    closed_outputs: usize,
    /// Release hook runs so far, and what it was at the close and at
    /// the reservation release.
    hook_runs: Arc<AtomicUsize>,
    runs_at_close: Option<usize>,
    runs_at_release: Option<usize>,
}

impl DeviceBackend for StubBackend {
    type Reservation = ();
    type Output = ();

    fn card_index(&mut self, _device: &str) -> std::result::Result<u32, String> {
        Ok(0)
    }

    fn reserve(
        &mut self,
        _device: &str,
        _card: u32,
        _priority: i32,
    ) -> std::result::Result<Self::Reservation, String> {
        Ok(())
    }

    fn is_release_requested(&self, _res: &Self::Reservation) -> bool {
        false
    }

    fn release_reservation(&mut self, _res: Self::Reservation) {
        self.released_reservations += 1;
        self.runs_at_release = Some(self.hook_runs.load(Ordering::SeqCst));
    }

    fn open_and_prepare(
        &mut self,
        _device: &str,
        _graph_rate: u32,
        ladder: &[RateRatio],
        _quantum: u32,
    ) -> std::result::Result<OpenedDevice<Self::Output>, String> {
        let desired_ratio = ladder.first().copied().unwrap_or(RateRatio::ONE);
        Ok(OpenedDevice {
            output: (),
            actual_ratio: desired_ratio,
            output_rate: desired_ratio.output_rate(48_000).unwrap_or(48_000),
            graph_rate: 48_000,
            quantum: 1024,
            plan: audivane_io_alsa::RatioOpen::at(desired_ratio),
            session: 0,
        })
    }

    fn close_output(&mut self, _out: Self::Output) {
        self.closed_outputs += 1;
        self.runs_at_close = Some(self.hook_runs.load(Ordering::SeqCst));
    }
}

#[test]
fn negotiated_rebuild_failure_surfaces_error_and_fails_acquire_waiters() {
    let cfg = EngineDriverConfig::default();
    let shared = SharedEngineState::new(&cfg);

    // Recovered failure: the fallback chain resumes playback, but the
    // rebuild error shows in the snapshot and waiters get it right away
    // instead of timing out in `acquire_device`.
    let (acq_tx, acq_rx) = mpsc::sync_channel(1);
    let mut waiters = vec![acq_tx];
    let (seq, hold) = apply_negotiated_chain(
        NegotiatedChain {
            required_chain_seq: Some(7),
            error: Some("failed to open IR 'room.wav'".into()),
            fatal: false,
            generation: 1,
            superseded: false,
            bypass_unbuildable: false,
            bypass_pending: false,
            bypass_epoch: 0,
        },
        &shared,
        &mut waiters,
    );
    assert_eq!(seq, Some(7));
    assert!(!hold, "a fallback chain must not hold playback suspended");
    assert!(waiters.is_empty());
    assert_ne!(shared.state(), EngineState::Error);
    assert!(
        shared
            .effective_error()
            .unwrap_or_default()
            .contains("room.wav")
    );
    assert!(acq_rx.recv().unwrap().is_err());

    // Fatal failure: even the fallback could not be built. The engine
    // reports `Error` and the RT thread must stay suspended.
    let (acq_tx, acq_rx) = mpsc::sync_channel(1);
    let mut waiters = vec![acq_tx];
    let (seq, hold) = apply_negotiated_chain(
        NegotiatedChain {
            required_chain_seq: None,
            error: Some("no chain could be built".into()),
            fatal: true,
            generation: 2,
            superseded: false,
            bypass_unbuildable: false,
            bypass_pending: false,
            bypass_epoch: 0,
        },
        &shared,
        &mut waiters,
    );
    assert_eq!(seq, None);
    assert!(hold);
    assert_eq!(shared.state(), EngineState::Error);
    assert!(
        shared
            .effective_error()
            .unwrap_or_default()
            .contains("no chain")
    );
    assert!(acq_rx.recv().unwrap().is_err());

    // A later successful negotiation clears both the error and the warning.
    let (_, hold) = apply_negotiated_chain(
        NegotiatedChain {
            required_chain_seq: Some(8),
            error: None,
            fatal: false,
            generation: 3,
            superseded: false,
            bypass_unbuildable: false,
            bypass_pending: false,
            bypass_epoch: 0,
        },
        &shared,
        &mut Vec::new(),
    );
    assert!(!hold);
    shared.clear_error();
    assert!(shared.effective_error().is_none());
}

/// The release hook (the engine's safe hardware volume) runs before the
/// ALSA output is closed and the reservation handed over, on an
/// external ReserveDevice1 release as on an explicit one.
#[test]
fn release_hook_runs_before_the_device_is_handed_over() {
    for external in [true, false] {
        let cfg = EngineDriverConfig::default();
        let shared = SharedEngineState::new(&cfg);
        let ran = Arc::new(AtomicUsize::new(0));
        let ran_cb = Arc::clone(&ran);
        *shared.before_release.lock().unwrap() = Some(Arc::new(move |kind, device: &str| {
            assert_eq!(kind, ReleaseKind::HandOver);
            assert_eq!(device, "hw:Loopback,0,0", "the card let go of");
            ran_cb.fetch_add(1, Ordering::SeqCst);
        }));
        let mut backend = StubBackend {
            released_reservations: 0,
            closed_outputs: 0,
            hook_runs: Arc::clone(&ran),
            runs_at_close: None,
            runs_at_release: None,
        };
        let mut lifecycle = DeviceLifecycle {
            state: EngineState::Switching,
            last_error: None,
            reservation: Some((0, ())),
            active_device: Some("hw:Loopback,0,0".into()),
            active_graph_rate: 48_000,
            active_ratio: RateRatio::ONE,
            active_sink: SinkChoice::Dsp,
            output_held: true,
        };
        let mut awaiting = true;
        let mut release_waiters = Vec::new();
        let mut acquire_waiters = Vec::new();
        complete_release_teardown(
            &mut backend,
            &mut lifecycle,
            &shared,
            Some(()),
            &mut awaiting,
            external,
            &mut release_waiters,
            &mut acquire_waiters,
            || Ok(()),
        );
        assert_eq!(ran.load(Ordering::SeqCst), 1, "external={external}");
        assert_eq!(backend.runs_at_close, Some(1), "hook after the close");
        assert_eq!(backend.runs_at_release, Some(1), "hook after the handover");
        assert_eq!(backend.closed_outputs, 1);
        assert_eq!(backend.released_reservations, 1);
        assert_eq!(shared.state(), EngineState::Idle);
    }
}

#[test]
fn release_teardown_timeout_releases_resources_sets_error_and_fails_waiters() {
    let cfg = EngineDriverConfig::default();
    let shared = SharedEngineState::new(&cfg);
    let mut backend = StubBackend {
        released_reservations: 0,
        closed_outputs: 0,
        hook_runs: Arc::default(),
        runs_at_close: None,
        runs_at_release: None,
    };
    let mut lifecycle = DeviceLifecycle {
        state: EngineState::Switching,
        last_error: None,
        reservation: Some((0, ())),
        active_device: Some("hw:Loopback,0,0".into()),
        active_graph_rate: 48_000,
        active_ratio: RateRatio::ONE,
        active_sink: SinkChoice::Dsp,
        output_held: true,
    };

    let mut awaiting = true;
    let (rel_tx, rel_rx) = mpsc::sync_channel(1);
    let (acq_tx, acq_rx) = mpsc::sync_channel(1);
    let mut release_waiters = vec![rel_tx];
    let mut acquire_waiters = vec![acq_tx];

    let should_acquire = complete_release_teardown(
        &mut backend,
        &mut lifecycle,
        &shared,
        Some(()),
        &mut awaiting,
        false,
        &mut release_waiters,
        &mut acquire_waiters,
        || {
            Err(PwError::Init(
                "PipeWire teardown acknowledgement timed out".into(),
            ))
        },
    );

    assert!(
        !should_acquire,
        "failed release teardown must not trigger acquire"
    );
    assert!(!awaiting);
    assert_eq!(backend.closed_outputs, 1);
    assert_eq!(backend.released_reservations, 1);
    assert!(!lifecycle.output_held);
    assert_eq!(shared.state(), EngineState::Error);
    assert!(
        shared
            .effective_error()
            .unwrap_or_default()
            .contains("timed out")
    );
    assert!(rel_rx.recv().unwrap().is_err());
    assert!(acq_rx.recv().unwrap().is_err());
}

#[test]
fn period_planner_fills_every_period_at_the_exact_rate() {
    for (ratio, period) in [
        (RateRatio::from_rates(44_100, 48_000), 1024u32),
        (RateRatio::from_rates(48_000, 44_100), 1024),
        (RateRatio::from_rates(96_000, 48_000), 512),
        (RateRatio::from_rates(192_000, 44_100), 441),
        (RateRatio::from_rates(44_100, 192_000), 4096),
        (RateRatio::integer(4), 4096),
    ] {
        let mut p = PeriodPlanner::default();
        let (mut total_in, mut total_out) = (0u64, 0u64);
        for _ in 0..2_000 {
            let (n_in, n_out) = p.plan(ratio, period);
            assert_eq!(n_out, ratio.frames_out(p.pos, n_in), "{ratio}");
            // Each period is filled; the overshoot stays below one
            // input frame's worth of output frames.
            assert!(p.credit + n_out >= period as usize, "{ratio} underrun");
            p.commit(n_in, n_out, period);
            assert!(
                p.credit < (ratio.up as usize).div_ceil(ratio.down as usize).max(1),
                "{ratio} credit {}",
                p.credit
            );
            total_in += n_in as u64;
            total_out += n_out as u64;
        }
        assert_eq!(total_out, ratio.frames_out_total(total_in), "{ratio}");
        if ratio.is_integer() {
            assert_eq!(p.credit, 0);
        }
        p.reset();
        assert_eq!(p, PeriodPlanner::default());
    }
}
