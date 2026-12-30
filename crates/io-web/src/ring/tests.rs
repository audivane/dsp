use super::*;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

fn quantum_buffers() -> ([f32; QUANTUM_FRAMES], [f32; QUANTUM_FRAMES]) {
    ([0.0; QUANTUM_FRAMES], [0.0; QUANTUM_FRAMES])
}

#[test]
fn header_is_initialized_and_documented() {
    let ring = Ring::new(256, 2, 48_000, 256, 128).unwrap();
    assert_eq!(ring.word(H_MAGIC).load(Ordering::Relaxed), MAGIC);
    assert_eq!(ring.word(H_CAP).load(Ordering::Relaxed), 256);
    assert_eq!(ring.word(H_CHANNELS).load(Ordering::Relaxed), 2);
    assert_eq!(ring.word(H_RATE).load(Ordering::Relaxed), 48_000);
    assert_eq!(
        ring.word(H_DATA_OFFSET).load(Ordering::Relaxed),
        HEADER_BYTES as u32
    );
    assert_eq!(ring.word(H_LEAD).load(Ordering::Relaxed), 256);
    assert_eq!(ring.word(H_PERIOD).load(Ordering::Relaxed), 128);
    assert_eq!(
        ring.word(H_QUANTUM).load(Ordering::Relaxed),
        QUANTUM_FRAMES as u32
    );
    assert_eq!(ring.word(H_ACTIVE).load(Ordering::Relaxed), 0);
    assert_eq!(ring.word(H_STOP).load(Ordering::Relaxed), 0);
    assert_eq!(ring.word(H_STOP_ACK).load(Ordering::Relaxed), 0);
    assert_ne!(ring.word(H_GEN).load(Ordering::Relaxed), 0);
    assert_eq!(ring.word(H_EPOCH).load(Ordering::Relaxed), 0);
    assert_eq!(ring.word(H_PRIMED).load(Ordering::Relaxed), 0);
    assert_eq!(ring.word(H_WAITERS).load(Ordering::Relaxed), 0);
    assert_eq!(ring.fill(), 0);
    assert_eq!(ring.played_frames(), 0);
    assert_eq!(ring.underruns(), 0);
    assert_eq!(ring.total_underruns(), 0);
}

#[test]
fn worklet_copies_frames_and_wraps() {
    let ring = Ring::new(128, 2, 48_000, 128, 128).unwrap();
    ring.start();
    let a: Vec<f32> = (0..128).flat_map(|i| [i as f32, -(i as f32)]).collect();
    ring.write_f32(&a).unwrap();
    let (mut l, mut r) = quantum_buffers();
    assert_eq!(ring.worklet_process(&mut l, &mut r), Quantum::Copied);
    for i in 0..128 {
        assert_eq!(l[i], i as f32);
        assert_eq!(r[i], -(i as f32));
    }
    assert_eq!(ring.fill(), 0);
    assert_eq!(ring.played_frames(), 128);
    assert_eq!(ring.delay_frames(), 0);
    // The second quantum reuses the slots from frame 128 (write wraps).
    let b: Vec<f32> = (0..128)
        .flat_map(|i| [1000.0 + i as f32, 2000.0 + i as f32])
        .collect();
    ring.write_f32(&b).unwrap();
    assert_eq!(ring.write_frames(), 256);
    let (mut l2, mut r2) = quantum_buffers();
    assert_eq!(ring.worklet_process(&mut l2, &mut r2), Quantum::Copied);
    for i in 0..128 {
        assert_eq!(l2[i], 1000.0 + i as f32);
        assert_eq!(r2[i], 2000.0 + i as f32);
    }
    assert_eq!(ring.played_frames(), 256);
    assert_eq!(ring.write_frames(), 256);
}

#[test]
fn short_read_outputs_zeros_and_counts_one_underrun() {
    let ring = Ring::new(128, 2, 48_000, 128, 128).unwrap();
    ring.start();
    // Before the first copied quantum a short read is priming silence.
    let (mut l0, mut r0) = quantum_buffers();
    assert_eq!(ring.worklet_process(&mut l0, &mut r0), Quantum::Priming);
    assert_eq!(ring.underruns(), 0);
    assert_eq!(ring.total_underruns(), 0);
    // Half a quantum: still priming, zeros, no underrun, nothing consumed.
    let half: Vec<f32> = (0..64).flat_map(|i| [i as f32, i as f32]).collect();
    ring.write_f32(&half).unwrap();
    let (mut l, mut r) = quantum_buffers();
    assert_eq!(ring.worklet_process(&mut l, &mut r), Quantum::Priming);
    assert!(l.iter().all(|&s| s == 0.0));
    assert!(r.iter().all(|&s| s == 0.0));
    assert_eq!(ring.underruns(), 0);
    assert_eq!(ring.total_underruns(), 0);
    assert_eq!(ring.fill(), 64);
    assert_eq!(ring.played_frames(), 0);
    assert_eq!(ring.delay_frames(), 64);
    // Complete the quantum: the 64 waiting frames play first, in order.
    ring.write_f32(&half).unwrap();
    let (mut l2, mut r2) = quantum_buffers();
    assert_eq!(ring.worklet_process(&mut l2, &mut r2), Quantum::Copied);
    for i in 0..64 {
        assert_eq!(l2[i], i as f32);
        assert_eq!(r2[i], i as f32);
        assert_eq!(l2[64 + i], i as f32);
        assert_eq!(r2[64 + i], i as f32);
    }
    assert_eq!(ring.underruns(), 0);
    assert_eq!(ring.played_frames(), 128);
    // Once primed, an empty quantum while playing counts one underrun.
    let (mut l3, mut r3) = quantum_buffers();
    assert_eq!(ring.worklet_process(&mut l3, &mut r3), Quantum::Underrun);
    assert_eq!(ring.underruns(), 1);
    assert_eq!(ring.total_underruns(), 1);
    // While inactive: zeros and no underrun.
    ring.word(H_ACTIVE).store(0, Ordering::Release);
    let (mut l4, mut r4) = quantum_buffers();
    assert_eq!(ring.worklet_process(&mut l4, &mut r4), Quantum::Inactive);
    assert_eq!(ring.underruns(), 1);
    assert_eq!(ring.total_underruns(), 1);
}

#[test]
fn stop_drops_queued_frames_and_resets_stream_counters() {
    let ring = Ring::new(128, 2, 48_000, 128, 128).unwrap();
    ring.start();
    let data: Vec<f32> = (0..64).flat_map(|i| [i as f32, -(i as f32)]).collect();
    ring.write_f32(&data).unwrap();
    let (mut l, mut r) = quantum_buffers();
    assert_eq!(ring.worklet_process(&mut l, &mut r), Quantum::Priming);
    assert_eq!(ring.underruns(), 0);
    ring.write_f32(&data).unwrap();
    assert_eq!(ring.fill(), 128);
    // Stop resets the stream: queued frames and stream counters are gone.
    ring.stop_reset();
    assert!(!ring.active());
    assert_eq!(ring.fill(), 0);
    assert_eq!(ring.underruns(), 0);
    assert_eq!(ring.total_underruns(), 0);
    let (mut l2, mut r2) = quantum_buffers();
    assert_eq!(ring.worklet_process(&mut l2, &mut r2), Quantum::Inactive);
    assert!(l2.iter().all(|&s| s == 0.0));
    assert_eq!(ring.underruns(), 0);
    // Next stream starts fresh and plays from frame 0.
    ring.start();
    let next: Vec<f32> = (0..128).flat_map(|i| [i as f32, 2.0 * i as f32]).collect();
    ring.write_f32(&next).unwrap();
    assert_eq!(ring.worklet_process(&mut l2, &mut r2), Quantum::Copied);
    assert_eq!(l2[0], 0.0);
    assert_eq!(l2[127], 127.0);
    assert_eq!(r2[127], 254.0);
    assert_eq!(ring.played_frames(), 128);
    // Closing sets STOP; the worklet outputs silence without consuming.
    ring.shutdown();
    assert!(ring.stopped());
    let (mut l3, mut r3) = quantum_buffers();
    assert_eq!(ring.worklet_process(&mut l3, &mut r3), Quantum::Stopped);
    assert!(l3.iter().all(|&s| s == 0.0));
    assert_eq!(ring.played_frames(), 128);
    assert_eq!(ring.underruns(), 0);
}

#[test]
fn wait_parks_until_fill_is_at_most_lead_minus_period() {
    let ring = Arc::new(Ring::new(256, 2, 48_000, 256, 128).unwrap());
    ring.start();
    let data: Vec<f32> = vec![0.25; 128 * 2];
    ring.write_f32(&data).unwrap();
    ring.write_f32(&data).unwrap();
    assert_eq!(ring.fill(), 256);
    // threshold = lead - period = 128; fill 256 is over it.
    let consumer = Arc::clone(&ring);
    let handle = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(30));
        let mut l = [0.0f32; QUANTUM_FRAMES];
        let mut r = [0.0f32; QUANTUM_FRAMES];
        consumer.worklet_process(&mut l, &mut r);
    });
    let t0 = Instant::now();
    let outcome = ring.wait_for_space(|| false, 1000);
    let waited = t0.elapsed();
    assert_eq!(outcome, WaitOutcome::Buffer);
    assert!(waited >= Duration::from_millis(20), "waited {waited:?}");
    assert_eq!(ring.fill(), 128);
    handle.join().unwrap();

    // Fill again over the threshold; a command wakes the wait early.
    ring.write_f32(&data).unwrap();
    assert_eq!(ring.fill(), 256);
    let cmd = Arc::new(AtomicBool::new(false));
    let c = Arc::clone(&cmd);
    let setter = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(20));
        c.store(true, Ordering::Release);
    });
    let outcome = ring.wait_for_space(|| cmd.load(Ordering::Acquire), 1000);
    assert_eq!(outcome, WaitOutcome::Command);
    setter.join().unwrap();

    // No consumer and a short timeout.
    let outcome = ring.wait_for_space(|| false, 25);
    assert_eq!(outcome, WaitOutcome::Timeout);
}

#[test]
fn wait_for_space_arms_waiter_word_while_parked_and_clears_it_on_wake() {
    let ring = Arc::new(Ring::new(256, 2, 48_000, 256, 128).unwrap());
    ring.start();
    let data: Vec<f32> = vec![0.25; 128 * 2];
    ring.write_f32(&data).unwrap();
    ring.write_f32(&data).unwrap();
    assert_eq!(ring.fill(), 256);
    let waiter = {
        let ring = Arc::clone(&ring);
        std::thread::spawn(move || ring.wait_for_space(|| false, 1000))
    };
    let deadline = Instant::now() + Duration::from_millis(500);
    while ring.word(H_WAITERS).load(Ordering::Acquire) == 0 {
        assert!(Instant::now() < deadline, "waiter never armed H_WAITERS");
        std::thread::sleep(Duration::from_millis(1));
    }
    // A worklet quantum that frees space sees the armed waiter, bumps
    // STATE and wakes the producer; the waiter clears the word on exit.
    let mut l = [0.0f32; QUANTUM_FRAMES];
    let mut r = [0.0f32; QUANTUM_FRAMES];
    assert_eq!(ring.worklet_process(&mut l, &mut r), Quantum::Copied);
    assert_eq!(waiter.join().unwrap(), WaitOutcome::Buffer);
    assert_eq!(ring.word(H_WAITERS).load(Ordering::Acquire), 0);
    assert_eq!(ring.fill(), 128);
    // Timeout and immediate paths leave WAITERS cleared as well.
    ring.write_f32(&data).unwrap();
    assert_eq!(ring.wait_for_space(|| false, 25), WaitOutcome::Timeout);
    assert_eq!(ring.word(H_WAITERS).load(Ordering::Acquire), 0);
    assert_eq!(ring.wait_for_space(|| true, 1000), WaitOutcome::Command);
    assert_eq!(ring.word(H_WAITERS).load(Ordering::Acquire), 0);
}

#[test]
fn fill_at_threshold_returns_buffer_without_waiting() {
    let ring = Ring::new(256, 2, 48_000, 256, 128).unwrap();
    let data = vec![0.0f32; 128 * 2];
    ring.write_f32(&data).unwrap();
    assert_eq!(ring.fill(), 128);
    let t0 = Instant::now();
    assert_eq!(ring.wait_for_space(|| false, 1000), WaitOutcome::Buffer);
    assert!(t0.elapsed() < Duration::from_millis(20));
    // One more period: over the threshold, command wins immediately.
    ring.write_f32(&data).unwrap();
    assert_eq!(ring.wait_for_space(|| true, 1000), WaitOutcome::Command);
}

#[test]
fn no_start_underrun_before_first_copied_quantum() {
    let ring = Ring::new(256, 2, 48_000, 256, 128).unwrap();
    ring.start();
    // A stream starts with an empty ring: zeros, but no underrun counted.
    let (mut l, mut r) = quantum_buffers();
    assert_eq!(ring.worklet_process(&mut l, &mut r), Quantum::Priming);
    assert!(l.iter().all(|&s| s == 0.0));
    assert_eq!(ring.underruns(), 0);
    assert_eq!(ring.total_underruns(), 0);
    // One full quantum starts the stream; a later empty quantum counts.
    let full: Vec<f32> = (0..128).flat_map(|i| [i as f32, -i as f32]).collect();
    ring.write_f32(&full).unwrap();
    assert_eq!(ring.worklet_process(&mut l, &mut r), Quantum::Copied);
    assert_eq!(ring.underruns(), 0);
    assert_eq!(ring.worklet_process(&mut l, &mut r), Quantum::Underrun);
    assert_eq!(ring.underruns(), 1);
    assert_eq!(ring.total_underruns(), 1);
    // stop_reset clears primed: the next stream again primes silently.
    ring.stop_reset();
    ring.start();
    assert_eq!(ring.worklet_process(&mut l, &mut r), Quantum::Priming);
    assert_eq!(ring.underruns(), 0);
    assert_eq!(ring.total_underruns(), 1);
}

#[test]
fn shutdown_waits_for_stop_ack_not_state_change() {
    let ring = Arc::new(Ring::new(256, 2, 48_000, 256, 128).unwrap());
    ring.mark_attached();
    // Bump STATE immediately (an old shutdown waiting on STATE would
    // return at once), then write the ack after a delay.
    let helper = {
        let ring = Arc::clone(&ring);
        std::thread::spawn(move || {
            ring.bump_state();
            std::thread::sleep(Duration::from_millis(8));
            let ack = ring.word(H_STOP_ACK);
            ack.store(1, Ordering::Release);
            notify_word(ack);
        })
    };
    let t0 = Instant::now();
    ring.shutdown();
    let elapsed = t0.elapsed();
    helper.join().unwrap();
    assert!(
        elapsed >= Duration::from_millis(5),
        "shutdown returned before STOP_ACK: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_millis(200),
        "shutdown not bounded: {elapsed:?}"
    );
    assert_eq!(ring.word(H_STOP).load(Ordering::Acquire), 1);
    assert_eq!(ring.word(H_STOP_ACK).load(Ordering::Acquire), 1);
    assert_eq!(ring.word(H_MAGIC).load(Ordering::Acquire), 0);
    assert!(ring.stopped());
}

#[test]
fn close_then_reopen_at_the_same_address_rejects_old_worklet() {
    let ring = Ring::new(256, 2, 48_000, 256, 128).unwrap();
    let addr = ring.header_ptr();
    let old_gen = ring.generation();
    let mut old = NativeWorklet::attach(addr, old_gen);
    ring.start();
    ring.write_f32(&vec![0.5f32; 128 * 2]).unwrap();
    let (mut l, mut r) = quantum_buffers();
    assert_eq!(old.process(&mut l, &mut r), Quantum::Copied);
    ring.shutdown();
    assert_eq!(ring.word(H_MAGIC).load(Ordering::Acquire), 0);
    drop(ring);

    let ring2 = Ring::new(256, 2, 48_000, 256, 128).unwrap();
    assert_eq!(
        ring2.header_ptr(),
        addr,
        "same-size allocation should reuse the freed address"
    );
    assert_ne!(ring2.generation(), old_gen);
    // A late-constructed worklet given the old generation rejects it
    // stickily without writing to the new ring.
    let mut late = NativeWorklet::attach(addr, old_gen);
    {
        let (mut l3, mut r3) = quantum_buffers();
        let state_before_late = ring2.state();
        assert_eq!(late.process(&mut l3, &mut r3), Quantum::Stopped);
        assert!(l3.iter().all(|&s| s == 0.0));
        assert_eq!(ring2.state(), state_before_late);
        assert_eq!(ring2.word(H_STARTED).load(Ordering::Acquire), 0);
    }
    ring2.start();
    ring2.write_f32(&vec![0.25f32; 128 * 2]).unwrap();
    let state_before = ring2.state();
    let fill_before = ring2.fill();
    let (mut l2, mut r2) = quantum_buffers();
    // The old processor still holds views at `addr` with `old_gen`.
    assert_eq!(old.process(&mut l2, &mut r2), Quantum::Stopped);
    assert!(l2.iter().all(|&s| s == 0.0));
    assert!(r2.iter().all(|&s| s == 0.0));
    assert_eq!(ring2.word(H_STARTED).load(Ordering::Acquire), 0);
    assert_eq!(ring2.fill(), fill_before);
    assert_eq!(ring2.played_frames(), 0);
    assert_eq!(ring2.state(), state_before);
    assert_eq!(ring2.underruns(), 0);
    // Sticky ok=false: another call never touches the new ring.
    assert_eq!(old.process(&mut l2, &mut r2), Quantum::Stopped);
    assert_eq!(ring2.state(), state_before);
}

#[test]
fn timed_out_stop_ack_quarantines_allocation_until_later_ack() {
    // A started worklet that never acks STOP: shutdown clears MAGIC but
    // must not free the allocation under a possibly preempted quantum.
    let before = quarantined_count();
    let ring = Ring::new(256, 2, 48_000, 256, 128).unwrap();
    let addr = ring.header_ptr();
    let generation = ring.generation();
    ring.mark_attached();
    ring.word(H_STARTED).store(1, Ordering::Release);
    let t0 = Instant::now();
    ring.shutdown();
    assert!(t0.elapsed() >= STOP_ACK_TIMEOUT);
    assert_eq!(ring.word(H_STOP).load(Ordering::Acquire), 1);
    assert_eq!(ring.word(H_MAGIC).load(Ordering::Acquire), 0);
    assert!(ring.quarantine.load(Ordering::Acquire));
    drop(ring);
    assert_eq!(quarantined_count(), before + 1);
    // The quarantined memory is still mapped: a stale quantum that passed
    // alive() before MAGIC was cleared can safely finish its stores.
    let (mut l, mut r) = quantum_buffers();
    // SAFETY: the address is quarantined and stays allocated.
    let stale = unsafe { worklet_process_captured(addr, generation, &mut l, &mut r) };
    assert_eq!(stale, Quantum::Stopped);
    assert!(l.iter().all(|&s| s == 0.0));

    // A later confirmed STOP ack frees the quarantine.
    let ring2 = Arc::new(Ring::new(256, 2, 48_000, 256, 128).unwrap());
    ring2.mark_attached();
    let helper = {
        let ring2 = Arc::clone(&ring2);
        std::thread::spawn(move || {
            ring2.bump_state();
            std::thread::sleep(Duration::from_millis(5));
            let ack = ring2.word(H_STOP_ACK);
            ack.store(1, Ordering::Release);
            notify_word(ack);
        })
    };
    ring2.shutdown();
    helper.join().unwrap();
    assert_eq!(quarantined_count(), 0);
    drop(ring2);

    // abort_open with a started worklet that times out quarantines too.
    let ring3 = Ring::new(256, 2, 48_000, 256, 128).unwrap();
    ring3.word(H_STARTED).store(1, Ordering::Release);
    ring3.abort_open();
    assert_eq!(ring3.word(H_STOP).load(Ordering::Acquire), 1);
    assert_eq!(ring3.word(H_MAGIC).load(Ordering::Acquire), 0);
    assert!(ring3.quarantine.load(Ordering::Acquire));
    drop(ring3);
    assert_eq!(quarantined_count(), 1);
    flush_quarantine();
    assert_eq!(quarantined_count(), 0);
}

#[test]
fn jitter_lead_growth_is_bounded_by_max_and_capacity() {
    let ring = Ring::new_with_max_lead(4096, 2, 48_000, 2880, 3000, 1024).unwrap();
    assert_eq!(ring.lead(), 2880);
    assert_eq!(ring.word(H_LEAD).load(Ordering::Relaxed), 2880);
    assert_eq!(ring.grow_lead(100), 2980);
    assert_eq!(ring.lead(), 2980);
    assert_eq!(ring.word(H_LEAD).load(Ordering::Relaxed), 2980);
    // Bounded by max_lead.
    assert_eq!(ring.grow_lead(1000), 3000);
    assert_eq!(ring.grow_lead(1000), 3000);
    // A ring opened without extra headroom cannot grow past its lead.
    let fixed = Ring::new(4096, 2, 48_000, 2880, 1024).unwrap();
    assert_eq!(fixed.grow_lead(100), 2880);
}
