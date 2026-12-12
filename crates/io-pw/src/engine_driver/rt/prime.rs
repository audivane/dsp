//! PCM prefill, the graph cushion and the first device start.

use super::graph::{
    RtGraph, drain_ring, next_prime_deadline_ns, pop_f32_zero_pad, start_cushion_frames,
};
use super::*;
use std::sync::atomic::AtomicU64;

/// The prefill and start of a device that is not running yet: the plan of
/// one start, from its first priming period to the moment it plays.
struct PrimeRun {
    period_out: u32,
    period_in: u32,
    n_prefill_periods: u32,
    period_ns: u64,
    cycle_ns: u64,
    /// Never fire the next priming cycle sooner than one nominal period
    /// after this instant.
    prime_deadline_ns: u64,
    cur_rate: u32,
    cur_q: u64,
    /// The stage primes on its own schedule (no prefill cycles of ours).
    vs_prime: bool,
}

impl<P: EngineAudioProcessor> RtThread<P> {
    /// The device is not running yet and the streams feed the graph: prefill
    /// it, cushion its ring and start the DAC.
    pub(super) fn prime_device(
        &mut self,
        target_sink: SinkChoice,
        live_key: Option<NegotiatedKey>,
    ) -> RtStep {
        let (cur_rate, cur_q) = self.reset_for_prime();
        if self.reopen_before_prime(target_sink, live_key, cur_rate, cur_q) {
            return RtStep::Continue;
        }
        self.active_sink = target_sink;

        let Some(alsa) = self.alsa_opt.as_mut() else {
            return RtStep::Continue;
        };
        let unplugged = self.shared.device_gone.load(Ordering::Relaxed);
        if unplugged || alsa.prepare().is_err() {
            // Gone (usually unplugged): the control thread opens it
            // again, or waits for it with the graph on our own clock.
            if hand_back_failed_device(
                &mut self.alsa_opt,
                &mut self.alsa_fds,
                &self.shared,
                &mut self.handle_xruns,
                &mut self.reopen_gate,
                &mut self.event_stash,
                &mut self.rt_to_ctrl_tx,
                &self.ctrl_efd,
                (
                    self.active_graph_rate,
                    self.shared.target_quantum_at(self.active_graph_rate),
                ),
                self.active_sink,
            ) {
                self.inflight_reopen = Some((self.active_graph_rate, self.active_sink));
                self.aborted_reopen = None;
                self.suspended = true;
                self.resume.cancel_chain_wait();
                self.pending_reopen = None;
                self.vs.stop();
                self.vs.publish(&self.shared.varispeed);
                return RtStep::Continue;
            }
            let _ = self.event_stash.push_or_stash(
                RtEvent::FatalError {
                    msg: "ALSA prepare failed",
                },
                &mut self.rt_to_ctrl_tx,
                &self.ctrl_efd,
            );
            return RtStep::Break;
        }
        // No rounded-period remainder from the old queue may enter prime.
        self.carry.clear();
        self.processor.stream_prepared();

        let mut run = self.begin_prime(target_sink, cur_rate, cur_q);
        let step = self.prefill(&mut run);
        if matches!(step, RtStep::Break) {
            return step;
        }
        if self.shared.pipewire_loss.load(Ordering::Acquire) != self.pipewire_loss {
            return RtStep::Continue;
        }
        self.start_cushion(&run);
        if self.shared.pipewire_loss.load(Ordering::Acquire) != self.pipewire_loss {
            return RtStep::Continue;
        }
        self.start_device(&run)
    }

    /// A device that is not running starts from a fresh clock: drain what
    /// plays no more, then publish the rate the graph runs at now.
    fn reset_for_prime(&mut self) -> (u32, u64) {
        let n_dsp = drain_ring(&mut self.dsp_cons) / self.channels;
        let n_dir = drain_ring(&mut self.direct_cons) / self.channels;
        self.shared
            .dsp_drained_prime
            .fetch_add(n_dsp as u64, Ordering::Relaxed);
        self.shared
            .direct_drained_prime
            .fetch_add(n_dir as u64, Ordering::Relaxed);
        self.data_efd.drain();
        self.pacer.reset();
        self.clock_state.reset();

        let default_q = self
            .active_ratio
            .scale_to_input(self.params.period_frames)
            .max(32) as u64;
        let (cur_rate, cur_q) =
            read_target_clock(&self.shared.io, self.active_graph_rate, default_q);
        self.shared.graph_rate.store(cur_rate, Ordering::Release);
        self.shared.quantum.store(cur_q as u32, Ordering::Release);
        note_landing(
            &self.shared,
            &mut self.landed,
            cur_rate,
            self.active_graph_rate,
        );
        (cur_rate, cur_q)
    }

    /// Plan one start: its periods, its pace and whether the stage primes
    /// on its own schedule.
    fn begin_prime(&mut self, target_sink: SinkChoice, cur_rate: u32, cur_q: u64) -> PrimeRun {
        let period_out = self.params.period_frames.max(1);
        // Nominal input frames per period (the exact count varies by
        // one on a rational frame grid; see `PeriodPlanner`).
        let period_in = self.planner.plan(self.active_ratio, period_out).0 as u32;
        let n_prefill_periods = prefill_periods(self.params.buffer_frames, period_out);
        // Prime at the nominal graph rate instead of as fast as the graph
        // can complete: consuming several quanta in a burst outruns the
        // source client's converter, which then fills a cycle with silence
        // (an audible dropout right after playback starts).
        let period_ns = (u64::from(period_in) * 1_000_000_000) / u64::from(cur_rate.max(8_000));
        let cycle_ns = (cur_q.max(1) * 1_000_000_000) / u64::from(cur_rate.max(8_000));
        let prime_deadline_ns = mono_now_ns();
        // The clock delay's geometry is this open's, also when the
        // stage only starts later (a live handover).
        self.vs_delay
            .set_geometry(self.active_ratio, self.active_graph_rate);
        // Varispeed primes on its own schedule: the ring flushed, the
        // scheduler reset, cycles paced at the target speed until each
        // prime period's pull and then the watermark are in.
        let vs_prime = cur_rate == self.active_graph_rate
            && match self.processor.varispeed(
                self.active_sink,
                self.active_ratio,
                self.active_graph_rate,
                self.channels,
            ) {
                Some(port) => {
                    let timing = Timing::new(
                        self.active_graph_rate,
                        vs_period_frames(self.active_ratio, period_out),
                        cur_q as u32,
                    );
                    // The latest command and the new cap first: the
                    // stage resets at the capped target, so the first
                    // prime block plays at it.
                    self.vs
                        .start_priming(timing, port, &self.shared.varispeed_cmd);
                    self.vs_delay = VsDelay::new(self.active_ratio, self.active_graph_rate);
                    self.vs_delay.dac_read(mono_now_ns(), 0, false);
                    self.vs_wake = None;
                    self.pace_q = cur_q;
                    self.pace_rate = cur_rate;
                    true
                }
                None => {
                    self.vs.stop();
                    false
                }
            };
        if vs_prime {
            self.vs_delay
                .set_latency(self.processor.latency_out_frames(target_sink));
        }
        self.vs.publish(&self.shared.varispeed);
        PrimeRun {
            period_out,
            period_in,
            n_prefill_periods,
            period_ns,
            cycle_ns,
            prime_deadline_ns,
            cur_rate,
            cur_q,
            vs_prime,
        }
    }

    /// Fill the device's buffer before starting it: whole periods, on the
    /// plan's pace (or through the stage, on its own).
    fn prefill(&mut self, run: &mut PrimeRun) -> RtStep {
        let Some(alsa) = self.alsa_opt.as_mut() else {
            return RtStep::Continue;
        };
        for p in 0..run.n_prefill_periods {
            if self.shared.pipewire_loss.load(Ordering::Acquire) != self.pipewire_loss {
                return RtStep::Continue;
            }
            if self.shared.stop.load(Ordering::Acquire) {
                return RtStep::Break;
            }
            // A prefill with the source already buffered runs period
            // after period without the RT loop's own checkpoint.
            self.rt_guard.on_iteration(
                &self.shared.rt,
                self.processor.running_generation(),
                self.vs.hold_seq(),
            );
            if !run.vs_prime {
                pace_until(&self.shared, &self.cmd_efd, run.prime_deadline_ns);
            }
            let (prime_in, prime_out) = self.planner.plan(self.active_ratio, run.period_out);
            let prime_timeout_ms = if self.first_prime_after_reopen && p == 0 {
                80
            } else {
                60
            };
            if run.vs_prime {
                // Varispeed: each stage call's planned source frames,
                // on the schedule's priming pace.
                let out_slice = &mut self.out_buf[..prime_out * self.channels];
                let ran = {
                    let mut graph = RtGraph {
                        clock_state: &mut self.clock_state,
                        shared: &self.shared,
                        raw_stream: self.raw_stream,
                        data_efd: &self.data_efd,
                        other: Some(&mut self.direct_cons),
                        channels: self.channels,
                        guard: &mut self.rt_guard,
                        mark: (self.processor.running_generation(), self.vs.hold_seq()),
                    };
                    vsl::run_period(
                        &mut self.vs,
                        &mut graph,
                        &mut self.processor,
                        PeriodBufs {
                            ring: &mut self.dsp_cons,
                            dsp_in: &mut self.dsp_in_buf,
                            direct_in: &self.direct_in_buf,
                            out: out_slice,
                        },
                        &self.shared.varispeed_cmd,
                        PeriodPlan {
                            sink: self.active_sink,
                            ratio: self.active_ratio,
                            graph_rate: self.active_graph_rate,
                            channels: self.channels,
                            pos: self.planner.pos,
                            n_in: prime_in,
                            n_out: prime_out,
                            kind: PullKind::Play,
                            source_limit: None,
                            prime_wait_ns: Some(prime_timeout_ms as u64 * 1_000_000),
                            poll: false,
                            quantum: run.cur_q,
                        },
                        &mut self.vs_delay,
                    )
                };
                match ran {
                    Some(played) => {
                        self.shared
                            .dsp_popped_frames
                            .fetch_add(played.taken as u64, Ordering::Relaxed);
                        self.planner.commit(prime_in, prime_out, run.period_out);
                        self.fade_ramp.apply_interleaved(out_slice, self.channels);
                        let (w, _) =
                            self.carry
                                .prime_write(&mut **alsa, out_slice, self.channels, &|| {
                                    self.shared.stop.load(Ordering::Acquire)
                                        || self.shared.release_requested.load(Ordering::Acquire)
                                });
                        self.shared
                            .frames_out
                            .fetch_add(w as u64, Ordering::Relaxed);
                        self.vs_delay.wrote(w, prime_in);
                    }
                    None => {
                        self.vs_delay.clear_pending();
                        if self.carry.is_empty()
                            && let Some(w) = prime_silence(
                                &mut **alsa,
                                &mut self.planner,
                                prime_out,
                                run.period_out,
                            )
                        {
                            self.shared
                                .prime_silence_periods
                                .fetch_add(1, Ordering::Relaxed);
                            self.shared
                                .frames_out
                                .fetch_add(w as u64, Ordering::Relaxed);
                            self.vs_delay.wrote(w, 0);
                        }
                    }
                }
                continue;
            }
            let sample_len_in = prime_in * self.channels;
            let cons_slots = match self.active_sink {
                SinkChoice::Direct => self.direct_cons.slots(),
                _ => self.dsp_cons.slots(),
            };
            let mut completion_ns = None;
            if cons_slots < sample_len_in {
                let completed = self
                    .shared
                    .cycle_counter(self.active_sink == SinkChoice::Direct);
                // A period may need more than one graph cycle when the
                // quantum PipeWire runs is smaller than the period; space
                // them like the steady loop does.
                let max_cycles = (prime_in as u32).div_ceil(run.cur_q.max(1) as u32).max(1);
                for c in 0..max_cycles {
                    if c > 0 {
                        let slots = match self.active_sink {
                            SinkChoice::Direct => self.direct_cons.slots(),
                            _ => self.dsp_cons.slots(),
                        };
                        if slots >= sample_len_in || self.shared.stop.load(Ordering::Acquire) {
                            break;
                        }
                        pace_until(
                            &self.shared,
                            &self.cmd_efd,
                            mono_now_ns().saturating_add(run.cycle_ns / 2),
                        );
                    }
                    trigger_and_wait(
                        &mut self.clock_state,
                        &self.shared,
                        &self.data_efd,
                        self.raw_stream,
                        run.cur_rate,
                        run.cur_q,
                        (p as i64) * (run.period_in as i64),
                        prime_timeout_ms,
                        completed,
                    );
                    completion_ns = Some(mono_now_ns());
                }
            }
            // Never fire the next cycle sooner than one nominal period
            // after either the previous deadline or the previous cycle's
            // completion. A slow first cycle (client startup, chain load)
            // must not turn the remaining primes into a catch-up burst.
            run.prime_deadline_ns =
                next_prime_deadline_ns(run.prime_deadline_ns, completion_ns, run.period_ns);
            let have_data = match self.active_sink {
                SinkChoice::Direct => {
                    let n = drain_ring(&mut self.dsp_cons) / self.channels;
                    self.shared
                        .dsp_drained_unused
                        .fetch_add(n as u64, Ordering::Relaxed);
                    self.direct_cons.slots() >= sample_len_in
                }
                _ => {
                    let n = drain_ring(&mut self.direct_cons) / self.channels;
                    self.shared
                        .direct_drained_unused
                        .fetch_add(n as u64, Ordering::Relaxed);
                    self.dsp_cons.slots() >= sample_len_in
                }
            };
            if have_data {
                match self.active_sink {
                    SinkChoice::Direct => {
                        let n = pop_f32_zero_pad(
                            &mut self.direct_cons,
                            &mut self.direct_in_buf[..sample_len_in],
                        );
                        self.shared
                            .direct_popped_frames
                            .fetch_add((n / self.channels) as u64, Ordering::Relaxed);
                    }
                    _ => {
                        let n = pop_f32_zero_pad(
                            &mut self.dsp_cons,
                            &mut self.dsp_in_buf[..sample_len_in],
                        );
                        self.shared
                            .dsp_popped_frames
                            .fetch_add((n / self.channels) as u64, Ordering::Relaxed);
                    }
                }
                let out_slice = &mut self.out_buf[..prime_out * self.channels];
                let (device, pair) = alsa.output_route();
                self.processor.note_output_route(device, pair);
                self.processor.process_block(
                    self.active_sink,
                    &self.dsp_in_buf[..sample_len_in],
                    &self.direct_in_buf[..sample_len_in],
                    out_slice,
                    self.channels,
                    self.active_ratio,
                    self.active_graph_rate,
                    self.planner.pos,
                );
                self.planner.commit(prime_in, prime_out, run.period_out);
                self.fade_ramp.apply_interleaved(out_slice, self.channels);
                // Auto-start is off: a write that does not fit would
                // wait for room that only `start()` frees.
                let (w, _) = self
                    .carry
                    .prime_write(&mut **alsa, out_slice, self.channels, &|| {
                        self.shared.stop.load(Ordering::Acquire)
                            || self.shared.release_requested.load(Ordering::Acquire)
                    });
                self.shared
                    .frames_out
                    .fetch_add(w as u64, Ordering::Relaxed);
            } else if self.carry.is_empty()
                && let Some(w) =
                    prime_silence(&mut **alsa, &mut self.planner, prime_out, run.period_out)
            {
                self.shared
                    .prime_silence_periods
                    .fetch_add(1, Ordering::Relaxed);
                self.shared
                    .frames_out
                    .fetch_add(w as u64, Ordering::Relaxed);
            }
        }
        self.first_prime_after_reopen = false;

        if self.shared.stop.load(Ordering::Acquire) {
            return RtStep::Break;
        }
        RtStep::Continue
    }

    /// Trigger one extra PipeWire cycle and wait for its completion before
    /// starting ALSA DMA so the ring holds one period ahead of the first
    /// hardware IRQ (avoids a startup race with PipeWire graph wakeup).
    /// When the period and the quantum differ, the cushion also covers the
    /// cycles still owed to a period when it is written.
    fn start_cushion(&mut self, run: &PrimeRun) {
        let ring_frames = self.dsp_cons.buffer().capacity() / self.channels;
        let cushion_slots =
            start_cushion_frames(run.period_in, run.cur_q as u32, ring_frames) * self.channels;
        let max_cushion_cycles = if run.vs_prime {
            // Varispeed's start cushion is the low watermark,
            // on the scheduler's priming pace.
            let want = self.vs.scheduler().watermark();
            let speed = self
                .processor
                .varispeed(
                    self.active_sink,
                    self.active_ratio,
                    self.active_graph_rate,
                    self.channels,
                )
                .map_or(1.0, |port| port.speed());
            let cycles = want.div_ceil(run.cur_q.max(1) as usize) as u64 + 2;
            let timeout_ns = cycles * run.cycle_ns.max(1_000_000) * 2 + 60_000_000;
            let mut graph = RtGraph {
                clock_state: &mut self.clock_state,
                shared: &self.shared,
                raw_stream: self.raw_stream,
                data_efd: &self.data_efd,
                other: Some(&mut self.direct_cons),
                channels: self.channels,
                guard: &mut self.rt_guard,
                mark: (self.processor.running_generation(), self.vs.hold_seq()),
            };
            vsl::fill_until(
                &mut self.vs,
                &mut graph,
                &self.dsp_cons,
                self.channels,
                run.cur_rate,
                run.cur_q,
                &self.vs_delay,
                speed,
                want,
                timeout_ns,
            );
            0
        } else {
            (cushion_slots / self.channels)
                .div_ceil(run.cur_q.max(1) as usize)
                .max(1)
        };
        for c in 0..max_cushion_cycles {
            self.rt_guard.on_iteration(
                &self.shared.rt,
                self.processor.running_generation(),
                self.vs.hold_seq(),
            );
            let have_cushion = match self.active_sink {
                SinkChoice::Direct => self.direct_cons.slots() >= cushion_slots,
                _ => self.dsp_cons.slots() >= cushion_slots,
            };
            if have_cushion || self.shared.stop.load(Ordering::Acquire) {
                break;
            }
            if c == 0 {
                pace_until(&self.shared, &self.cmd_efd, run.prime_deadline_ns);
            } else {
                pace_until(
                    &self.shared,
                    &self.cmd_efd,
                    mono_now_ns().saturating_add(run.cycle_ns / 2),
                );
            }
            let completed = self
                .shared
                .cycle_counter(self.active_sink == SinkChoice::Direct);
            trigger_and_wait(
                &mut self.clock_state,
                &self.shared,
                &self.data_efd,
                self.raw_stream,
                run.cur_rate,
                run.cur_q,
                i64::from(self.active_ratio.scale_to_input(self.params.buffer_frames)),
                60,
                completed,
            );
            // The inactive sink's ring fills too; keep it from overflowing.
            match self.active_sink {
                SinkChoice::Direct => {
                    let n = drain_ring(&mut self.dsp_cons) / self.channels;
                    self.shared
                        .dsp_drained_unused
                        .fetch_add(n as u64, Ordering::Relaxed);
                }
                _ => {
                    let n = drain_ring(&mut self.direct_cons) / self.channels;
                    self.shared
                        .direct_drained_unused
                        .fetch_add(n as u64, Ordering::Relaxed);
                }
            }
        }
    }

    /// Start the DAC; a failed start is handed back, or ends the thread.
    fn start_device(&mut self, run: &PrimeRun) -> RtStep {
        let started = match self.alsa_opt.as_mut() {
            Some(alsa) => alsa.start(),
            None => return RtStep::Continue,
        };
        if started.is_err() {
            if hand_back_failed_device(
                &mut self.alsa_opt,
                &mut self.alsa_fds,
                &self.shared,
                &mut self.handle_xruns,
                &mut self.reopen_gate,
                &mut self.event_stash,
                &mut self.rt_to_ctrl_tx,
                &self.ctrl_efd,
                (
                    self.active_graph_rate,
                    self.shared.target_quantum_at(self.active_graph_rate),
                ),
                self.active_sink,
            ) {
                self.inflight_reopen = Some((self.active_graph_rate, self.active_sink));
                self.aborted_reopen = None;
                self.suspended = true;
                self.resume.cancel_chain_wait();
                self.pending_reopen = None;
                self.planner.reset();
                self.carry.clear();
                self.vs.stop();
                self.vs.publish(&self.shared.varispeed);
                return RtStep::Continue;
            }
            let _ = self.event_stash.push_or_stash(
                RtEvent::FatalError {
                    msg: "ALSA start failed",
                },
                &mut self.rt_to_ctrl_tx,
                &self.ctrl_efd,
            );
            return RtStep::Break;
        }
        self.alsa_running = true;
        if run.vs_prime {
            self.vs.finish_priming();
            self.vs.publish(&self.shared.varispeed);
            let queued = self
                .alsa_opt
                .as_mut()
                .and_then(|alsa| alsa.delay().ok())
                .unwrap_or(0);
            self.vs_delay.dac_read(mono_now_ns(), queued, true);
        }
        self.on_device_started();
        if let Some(alsa) = self.alsa_opt.as_mut()
            && let Ok(d) = alsa.delay()
        {
            self.shared.alsa_delay_frames.store(d, Ordering::Relaxed);
        }
        RtStep::Continue
    }
}

/// Fire a graph cycle and wait for its completion (or the timeout), the
/// device's wakeup `data_efd` drained meanwhile.
#[allow(clippy::too_many_arguments)]
fn trigger_and_wait(
    clock_state: &mut DriverClockState,
    shared: &SharedEngineState,
    data_efd: &EventFd,
    stream: SendRawStream,
    cur_rate: u32,
    cur_q: u64,
    delay_graph: i64,
    timeout_ms: i32,
    completed: &AtomicU64,
) {
    if shared.pipewire_loss.load(Ordering::Acquire) != stream.1 {
        return;
    }
    let before = completed.load(Ordering::Acquire);
    clock_state.advance_and_trigger(&shared.io, stream.0.as_ptr(), cur_rate, cur_q, delay_graph);
    let mut pfd = [libc::pollfd {
        fd: data_efd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    }];
    let start_wait_ns = mono_now_ns();
    let timeout_ns = (timeout_ms.max(0) as u64) * 1_000_000;
    while completed.load(Ordering::Acquire) == before
        && !shared.stop.load(Ordering::Acquire)
        && shared.pipewire_loss.load(Ordering::Acquire) == stream.1
    {
        let elapsed_ns = mono_now_ns().saturating_sub(start_wait_ns);
        if elapsed_ns >= timeout_ns {
            break;
        }
        let rem_ms = ((timeout_ns - elapsed_ns) / 1_000_000).max(1) as i32;
        unsafe {
            libc::poll(pfd.as_mut_ptr(), 1, rem_ms);
        }
        data_efd.drain();
    }
}

/// Wait until `deadline_ns` or a stop, draining control commands meanwhile.
fn pace_until(shared: &SharedEngineState, cmd_efd: &EventFd, deadline_ns: u64) {
    loop {
        let now = mono_now_ns();
        if now >= deadline_ns || shared.stop.load(Ordering::Acquire) {
            break;
        }
        let rem_ms = ((deadline_ns - now) / 1_000_000).max(1) as i32;
        let mut fds = [libc::pollfd {
            fd: cmd_efd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        }];
        unsafe {
            libc::poll(fds.as_mut_ptr(), 1, rem_ms);
        }
        cmd_efd.drain();
    }
}
