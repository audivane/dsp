//! Tests for the engine driver.

use super::pw::session::record_connection_loss;
use super::rt::graph::{CyclePacer, drain_ring, start_cushion_frames, take_block_input};
use super::*;
use crate::error::PwError;
use crate::lifecycle::{DeviceBackend, DeviceLifecycle, OpenedDevice};
use audivane_protocol::RateRatio;
use audivane_protocol::ipc::{EngineState, SinkChoice};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};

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
fn core_loss_invalidates_the_driver_session_once_and_waits_for_the_right_stream() {
    let shared = SharedEngineState::new(&EngineDriverConfig::default());
    shared.dsp_node_id.store(12, Ordering::Release);
    shared.direct_node_id.store(13, Ordering::Release);
    shared.driving.store(true, Ordering::Release);
    shared.set_error("PipeWire sink error: disconnected");
    let dead = std::cell::Cell::new(false);
    let core = pipewire::core::PW_ID_CORE;

    assert!(!record_connection_loss(&shared, &dead, 12, -libc::EPIPE));
    assert!(!shared.pipewire_reconnecting());
    assert!(record_connection_loss(&shared, &dead, core, -libc::EPIPE));
    assert!(!record_connection_loss(&shared, &dead, core, -libc::EPIPE));
    assert_eq!(shared.pipewire_loss.load(Ordering::Acquire), 1);
    assert_eq!(
        shared.dsp_node_id.load(Ordering::Acquire),
        pipewire::constants::ID_ANY
    );
    assert_eq!(
        shared.direct_node_id.load(Ordering::Acquire),
        pipewire::constants::ID_ANY
    );
    assert!(!shared.driving.load(Ordering::Acquire));
    assert!(shared.effective_error().is_none());
    assert!(shared.pipewire_reconnecting());

    // A second connection can fail before the RT thread takes its stream.
    assert!(record_connection_loss(
        &shared,
        &std::cell::Cell::new(false),
        core,
        -libc::EPIPE
    ));
    shared.pipewire_ready.store(1, Ordering::Release);
    assert!(shared.pipewire_reconnecting());
    shared.pipewire_ready.store(2, Ordering::Release);
    assert!(!shared.pipewire_reconnecting());
}

#[test]
fn queue_depth_changes_across_a_same_rate_reopen() {
    use crate::lifecycle::{NegotiatedKey, Rungs};
    let shared = SharedEngineState::new(&EngineDriverConfig::default());
    let key = NegotiatedKey {
        graph_rate: 48000,
        period_out: None,
        buffer_out: None,
        rates: None,
        refused: Rungs::EMPTY,
        transient: Rungs::EMPTY,
        generation: 1,
        session: 0,
    };
    shared.graph_rate.store(48000, Ordering::Release);
    shared.output_rate.store(48000, Ordering::Release);
    shared.set_open_key(key.with_alsa_buffer(256, 768));
    shared.alsa_delay_frames.store(512, Ordering::Relaxed);
    shared.set_state(EngineState::Playing);
    let old = shared.output_timing();
    shared.set_state(EngineState::Switching);
    shared.set_open_key(
        NegotiatedKey {
            generation: 2,
            ..key
        }
        .with_alsa_buffer(256, 512),
    );
    assert_eq!(shared.output_timing().state, EngineState::Switching);
    shared.set_state(EngineState::Playing);
    assert_eq!(shared.output_timing().delay, 0);
    shared.alsa_delay_frames.store(256, Ordering::Relaxed);
    let new = shared.output_timing();
    assert_eq!(old.output_rate, new.output_rate);
    assert_eq!((old.key.unwrap().buffer_out, old.delay), (Some(768), 512));
    assert_eq!((new.key.unwrap().buffer_out, new.delay), (Some(512), 256));
}
