//! Keep the owned PCM fed while PipeWire has no playback cycles.

use super::graph::{RtGraph, drain_alsa_tail, drain_ring, start_cushion_frames};
use super::*;

impl<P: EngineAudioProcessor> RtThread<P> {
    pub(super) fn finish_playback(&mut self, keep_running: bool) {
        let was_playing = self.shared.state() == EngineState::Playing;
        if self.alsa_running || (keep_running && was_playing) {
            if !keep_running {
                self.shared.idle_stops.fetch_add(1, Ordering::Relaxed);
            }
            if keep_running {
                let unused = if self.active_sink == SinkChoice::Direct {
                    &mut self.dsp_cons
                } else {
                    &mut self.direct_cons
                };
                drain_ring(unused);
            }
            if let Some(alsa) = self.alsa_opt.as_mut() {
                if self.alsa_running && !self.shared.stop.load(Ordering::Acquire) {
                    drain_alsa_tail(
                        alsa,
                        self.active_sink,
                        &mut self.dsp_cons,
                        &mut self.direct_cons,
                        &mut self.processor,
                        &mut self.fade_ramp,
                        &mut self.dsp_in_buf,
                        &mut self.direct_in_buf,
                        &mut self.out_buf,
                        self.params,
                        self.channels,
                        self.active_ratio,
                        self.active_graph_rate,
                        &mut self.planner,
                        &mut self.carry,
                        &mut self.vs,
                        self.pipewire_loss,
                        &self.shared,
                        &mut self.rt_guard,
                        keep_running,
                    );
                } else if keep_running {
                    let outgoing = if self.active_sink == SinkChoice::Direct {
                        &mut self.direct_cons
                    } else {
                        &mut self.dsp_cons
                    };
                    drain_ring(outgoing);
                }
                if keep_running {
                    self.alsa_running = alsa.is_running() && !alsa.needs_restart();
                } else {
                    let _ = alsa.drop_frames();
                    self.alsa_running = false;
                }
                // An idle handle may stay open a long time: count an
                // underrun in the drain now, not at the close.
                note_xruns(&self.shared, alsa.xruns(), &mut self.handle_xruns);
            }
            self.processor.reset_dsp_state();
            self.planner.reset();
            self.carry.clear();
            self.pacer.reset();
            if keep_running {
                self.pending_reopen = None;
                self.fade_ramp = FadeRamp::unity();
                self.clock_state = DriverClockState::new();
            }
            self.vs.stop();
            self.vs.publish(&self.shared.varispeed);
            self.shared.alsa_delay_frames.store(0, Ordering::Relaxed);
            self.shared
                .dsp_load_bits
                .store(0.0_f64.to_bits(), Ordering::Relaxed);
            if self.shared.state() == EngineState::Playing
                || (keep_running
                    && self.shared.state() == EngineState::Switching
                    && !self.shared.reopen_requested.load(Ordering::Acquire)
                    && !self.shared.release_requested.load(Ordering::Acquire))
            {
                self.shared.set_state(EngineState::Ready);
            }
        }
    }

    fn hand_back_idle_fault(&mut self) {
        if !self.suspended
            && hand_back_failed_device(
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
            )
        {
            self.inflight_reopen = Some((self.active_graph_rate, self.active_sink));
            self.aborted_reopen = None;
            self.suspended = true;
            self.resume.cancel_chain_wait();
            self.pending_reopen = None;
            self.alsa_running = false;
            self.idle_pcm = false;
            self.idle_prefill = 0;
        }
    }

    /// Nothing drives the DAC: end a running stream, or wait for one.
    pub(super) fn stop_idle_device(&mut self) {
        if std::mem::take(&mut self.idle_pcm) {
            if let Some(alsa) = &mut self.alsa_opt {
                let _ = alsa.drop_frames();
                alsa.set_suspend_recovery(true);
            }
            self.idle_prefill = 0;
            self.alsa_running = false;
        } else {
            self.finish_playback(false);
        }
        if self.shared.device_gone.load(Ordering::Acquire) {
            self.hand_back_idle_fault();
            if self.suspended {
                return;
            }
        }
        self.ack_idle_resume();
        self.wait_idle_command(200);
    }

    fn wait_idle_command(&self, timeout_ms: i32) {
        let mut fds = [libc::pollfd {
            fd: self.cmd_efd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        }];
        unsafe {
            libc::poll(fds.as_mut_ptr(), 1, timeout_ms);
        }
        self.cmd_efd.drain();
    }

    pub(super) fn keep_device_awake(
        &mut self,
        sink: Option<SinkChoice>,
        live_key: Option<NegotiatedKey>,
    ) -> RtStep {
        if self.shared.release_requested.load(Ordering::Acquire) {
            self.wait_idle_command(20);
            return RtStep::Continue;
        }
        if self.shared.device_gone.load(Ordering::Acquire) {
            self.hand_back_idle_fault();
            return RtStep::Continue;
        }
        if !self.alsa_running {
            // Recover the PCM on silence. The graph's cushion may already
            // contain the next stream's first samples.
            self.prime_idle_pcm();
            return RtStep::Continue;
        }

        let period_out = self.params.period_frames.max(1);
        let fallback_q = self.active_ratio.scale_to_input(period_out).max(32);
        let (cur_rate, cur_q) = read_target_clock(
            &self.shared.io,
            self.active_graph_rate,
            u64::from(fallback_q),
        );
        if let Some(sink) = sink {
            if self.reopen_before_prime(sink, live_key, cur_rate, cur_q) {
                return RtStep::Continue;
            }
        } else {
            if self.vs.is_active() || self.clock_state.prev_duration != 0 {
                // Playback went away while the graph was filling its cushion.
                drain_ring(&mut self.dsp_cons);
                drain_ring(&mut self.direct_cons);
            }
            self.clock_state = DriverClockState::new();
            self.ack_idle_resume();
        }
        let speed = self.prepare_idle_varispeed(sink, cur_q as u32, period_out);
        let wake = if speed.is_some() {
            self.vs_wake
        } else {
            sink.map(|_| self.clock_state.next_time_ns)
        };
        let timeout_ns = wake.map_or(200_000_000, |due| {
            due.saturating_sub(mono_now_ns()).min(200_000_000)
        });
        if !self.poll_idle_pcm(timeout_ns, speed.is_some()) {
            return RtStep::Continue;
        }

        let Some(alsa) = self.alsa_opt.as_mut() else {
            return RtStep::Continue;
        };
        let queue = alsa.avail_and_delay();
        note_xruns(&self.shared, alsa.xruns(), &mut self.handle_xruns);
        let Ok((avail, delay)) = queue else {
            self.hand_back_idle_fault();
            return RtStep::Continue;
        };
        if alsa.needs_restart() || !alsa.is_running() {
            self.alsa_running = false;
            return RtStep::Continue;
        }
        self.shared
            .alsa_delay_frames
            .store(delay, Ordering::Relaxed);
        let (chunk_in, chunk_out) = self.planner.plan(self.active_ratio, period_out);
        if let Some(sink) = sink {
            let ring = match sink {
                SinkChoice::Dsp | SinkChoice::Default => &self.dsp_cons,
                SinkChoice::Direct => &self.direct_cons,
            };
            let cushion = self.idle_cushion_frames(
                chunk_in as u32,
                cur_q as u32,
                ring.buffer().capacity() / self.channels,
            );
            if ring.slots() / self.channels >= cushion {
                if avail as usize >= chunk_out {
                    return self.play_on_running_pcm(
                        sink,
                        SteadyRun {
                            delay,
                            cur_rate,
                            cur_q,
                            chunk_in,
                            chunk_out,
                            period_out,
                        },
                    );
                }
                self.wait_for_idle_room(avail, period_out);
                return RtStep::Continue;
            }
            if let Some(speed) = speed {
                self.poll_idle_varispeed(cur_rate, cur_q, delay, speed);
            } else if mono_now_ns() >= self.clock_state.next_time_ns {
                let queued = self
                    .active_ratio
                    .scale_to_input(delay.clamp(0, i64::from(u32::MAX)) as u32);
                self.clock_state.advance_and_trigger(
                    &self.shared.io,
                    self.raw_stream.0.as_ptr(),
                    cur_rate,
                    cur_q,
                    i64::from(queued) + self.processor.alignment_frames(sink) as i64,
                );
            }
        }

        if avail >= period_out
            && let Some(alsa) = self.alsa_opt.as_mut()
        {
            let written = alsa.write_silence(period_out);
            note_xruns(&self.shared, alsa.xruns(), &mut self.handle_xruns);
            match written {
                Ok(n) => {
                    self.shared
                        .frames_out
                        .fetch_add(n as u64, Ordering::Relaxed);
                    self.alsa_running = !alsa.needs_restart() && alsa.is_running();
                }
                Err(_) => self.hand_back_idle_fault(),
            }
            self.rt_guard.period_done(&self.shared.rt);
        }
        RtStep::Continue
    }

    fn prepare_idle_varispeed(
        &mut self,
        sink: Option<SinkChoice>,
        quantum: u32,
        period_out: u32,
    ) -> Option<f64> {
        let rate = self.active_graph_rate;
        let ratio = self.active_ratio;
        let channels = self.channels;
        if let Some(sink) = sink {
            if !self.vs.is_active()
                && self
                    .processor
                    .varispeed(sink, ratio, rate, channels)
                    .is_some()
            {
                self.processor.stream_prepared();
                self.vs_delay = VsDelay::new(ratio, rate);
            }
            if let Some(port) = self.processor.varispeed(sink, ratio, rate, channels) {
                let period = vs_period_frames(ratio, period_out);
                if !self.vs.is_active() || !self.vs.runs(rate, period, quantum) {
                    self.vs.start_priming(
                        Timing::new(rate, period, quantum),
                        port,
                        &self.shared.varispeed_cmd,
                    );
                    self.vs_wake = Some(0);
                }
                return Some(port.speed());
            }
        }
        if self.vs.is_active() {
            self.vs.stop();
            self.vs.publish(&self.shared.varispeed);
        }
        self.vs_wake = None;
        None
    }

    fn idle_cushion_frames(&self, period_in: u32, quantum: u32, ring_frames: usize) -> usize {
        if self.vs.is_active() {
            self.vs.scheduler().watermark()
        } else {
            start_cushion_frames(period_in, quantum, ring_frames)
        }
    }

    fn poll_idle_varispeed(&mut self, rate: u32, quantum: u64, delay: i64, speed: f64) {
        self.vs_delay.dac_read(mono_now_ns(), delay, true);
        self.vs_delay
            .set_latency(self.processor.latency_out_frames(SinkChoice::Dsp));
        let mut graph = RtGraph {
            clock_state: &mut self.clock_state,
            shared: &self.shared,
            raw_stream: self.raw_stream,
            data_efd: &self.data_efd,
            other: None,
            channels: self.channels,
            guard: &mut self.rt_guard,
            mark: (self.processor.running_generation(), self.vs.hold_seq()),
        };
        self.vs_wake = vsl::poll_trigger(
            &mut self.vs,
            &mut graph,
            &self.dsp_cons,
            self.channels,
            rate,
            quantum,
            &self.vs_delay,
            speed,
        );
    }

    fn wait_for_idle_room(&mut self, avail: u32, period_out: u32) {
        // The cushion is full. A varispeed retune can leave an immediate
        // graph wake queued, but only more ALSA room can start playback.
        self.vs_wake = None;
        if avail < period_out {
            self.poll_idle_pcm(200_000_000, false);
        } else {
            // The rational output block can need more than a period.
            // ALSA can already report writable before those frames fit.
            self.wait_idle_command(1);
        }
    }

    fn poll_idle_pcm(&mut self, timeout_ns: u64, watch_cycles: bool) -> bool {
        let count = self.alsa_fds.len();
        // The usual path uses the preallocated steady-state poll array.
        // Larger ALSA descriptor sets can still wait without growing it.
        let nfds = count + 1 + usize::from(watch_cycles);
        if count == 0 || nfds > self.pollfds.capacity() {
            let timeout_ms = timeout_ns.div_ceil(1_000_000).min(20) as u32;
            let Some(alsa) = self.alsa_opt.as_mut() else {
                return false;
            };
            if alsa.wait_for_period(timeout_ms).is_err() {
                self.hand_back_idle_fault();
                return false;
            }
            return !self.shared.stop.load(Ordering::Acquire)
                && !self.shared.release_requested.load(Ordering::Acquire)
                && !self.shared.pipewire_generation_lost(self.pipewire_loss);
        }
        self.pollfds.clear();
        self.pollfds.extend_from_slice(&self.alsa_fds);
        self.pollfds.push(libc::pollfd {
            fd: self.cmd_efd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
        if watch_cycles {
            self.pollfds.push(libc::pollfd {
                fd: self.data_efd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
        }
        let timeout = libc::timespec {
            tv_sec: 0,
            tv_nsec: timeout_ns as libc::c_long,
        };
        let ready = unsafe {
            libc::ppoll(
                self.pollfds.as_mut_ptr(),
                self.pollfds.len() as libc::nfds_t,
                &timeout,
                std::ptr::null(),
            )
        };
        if self.pollfds[count].revents != 0 {
            self.cmd_efd.drain();
            return false;
        }
        if watch_cycles && self.pollfds[count + 1].revents != 0 {
            self.data_efd.drain();
        }
        if ready < 0
            || self.shared.stop.load(Ordering::Acquire)
            || self.shared.release_requested.load(Ordering::Acquire)
            || self.shared.pipewire_generation_lost(self.pipewire_loss)
        {
            return false;
        }
        if let Some(alsa) = &mut self.alsa_opt {
            let _ = alsa.poll_revents(&self.pollfds[..count]);
        }
        true
    }

    fn prime_idle_pcm(&mut self) {
        let Some(alsa) = self.alsa_opt.as_mut() else {
            return;
        };
        let wanted = self.params.buffer_frames.max(1);
        let prime = (|| {
            if self.idle_prefill == 0 {
                alsa.prepare()?;
            }
            let written = alsa.write_silence(wanted - self.idle_prefill)?;
            self.idle_prefill += written as u32;
            self.shared
                .frames_out
                .fetch_add(written as u64, Ordering::Relaxed);
            if alsa.needs_restart() {
                self.idle_prefill = 0;
            }
            if self.idle_prefill == wanted {
                alsa.start()?;
                self.alsa_running = true;
                self.idle_prefill = 0;
            }
            Ok::<_, audivane_io_alsa::AlsaError>(written)
        })();
        note_xruns(&self.shared, alsa.xruns(), &mut self.handle_xruns);
        match prime {
            Err(_) => self.hand_back_idle_fault(),
            Ok(0) => self.wait_idle_command(1),
            Ok(_) => {}
        }
    }

    fn play_on_running_pcm(&mut self, sink: SinkChoice, run: SteadyRun) -> RtStep {
        self.active_sink = sink;
        self.idle_pcm = false;
        self.first_prime_after_reopen = false;
        if self.vs.is_active() {
            self.vs.finish_priming();
        } else {
            self.processor.stream_prepared();
        }
        self.shared
            .graph_rate
            .store(run.cur_rate, Ordering::Release);
        self.shared
            .quantum
            .store(run.cur_q as u32, Ordering::Release);
        note_landing(
            &self.shared,
            &mut self.landed,
            run.cur_rate,
            self.active_graph_rate,
        );
        self.vs_delay
            .set_geometry(self.active_ratio, self.active_graph_rate);
        self.vs_delay.dac_read(mono_now_ns(), run.delay, true);
        self.vs_delay.clear_pending();
        let step = self.steady_period(run);
        if self.alsa_running {
            self.on_device_started();
        }
        step
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use audivane_io_alsa::AlsaConfig;
    use audivane_io_core::varispeed::rt::VarispeedPort;
    use pipewire::spa;
    use std::cell::RefCell;

    struct Speed {
        requested: f64,
        limit: f64,
    }

    impl VarispeedPort for Speed {
        fn plan(&mut self, frames: usize) -> usize {
            (frames as f64 * self.speed()).ceil() as usize
        }
        fn set_fill(&mut self, _: usize, _: bool) {}
        fn set_speed_limit(&mut self, max: f64) {
            self.limit = max;
        }
        fn set_speed(&mut self, speed: f64, _: f64) {
            self.requested = speed;
        }
        fn peak_until_settled(&self) -> f64 {
            self.speed()
        }
        fn speed(&self) -> f64 {
            self.requested.min(self.limit)
        }
        fn latency_frames(&self) -> f64 {
            0.0
        }
        fn reset(&mut self) {}
    }

    #[derive(Default)]
    struct Processor {
        first_sample: Option<f32>,
        chain_seq: Option<u64>,
        speed: Option<Speed>,
        on_process: Option<Box<dyn FnOnce() + Send>>,
        on_tail: RefCell<Option<Box<dyn FnOnce() + Send>>>,
    }

    impl EngineAudioProcessor for Processor {
        fn process_block(
            &mut self,
            _: SinkChoice,
            input: &[f32],
            _: &[f32],
            out: &mut [i32],
            _: usize,
            _: RateRatio,
            _: u32,
            _: u64,
        ) {
            self.first_sample.get_or_insert(input[0]);
            if let Some(on_process) = self.on_process.take() {
                on_process();
            }
            out.fill(0);
        }

        fn run_selftest_direct(&mut self, _: &[f32], _: &mut [i32]) {}
        fn poll_updates(&mut self, _: SinkChoice, _: u32, _: RateRatio, _: bool) {}
        fn latency_out_frames(&self, _: SinkChoice) -> usize {
            0
        }
        fn reset_dsp_state(&mut self) {}
        fn is_chain_ready(&self, _: SinkChoice, _: RateRatio, required_seq: Option<u64>) -> bool {
            self.chain_seq
                .is_some_and(|seq| required_seq.is_none_or(|required| seq >= required))
        }
        fn chain_tail_frames(&self, _: SinkChoice) -> usize {
            if let Some(on_tail) = self.on_tail.take() {
                on_tail();
            }
            0
        }
        fn varispeed(
            &mut self,
            sink: SinkChoice,
            _: RateRatio,
            _: u32,
            _: usize,
        ) -> Option<&mut dyn VarispeedPort> {
            self.speed
                .as_mut()
                .filter(|_| sink == SinkChoice::Dsp)
                .map(|speed| speed as &mut dyn VarispeedPort)
        }
    }

    struct NullPcm {
        rt: RtThread<Processor>,
        input: rtrb::Producer<f32>,
        commands: rtrb::Producer<RtControlCmd>,
        events: rtrb::Consumer<RtEvent>,
    }

    impl NullPcm {
        fn open(keep_awake: bool) -> Self {
            Self::open_with_period(keep_awake, 64)
        }

        fn open_with_period(keep_awake: bool, period_frames: u32) -> Self {
            let config = EngineDriverConfig {
                keep_dac_awake: keep_awake,
                rt_priority: 0,
                ..EngineDriverConfig::default()
            };
            let alsa = AlsaOutput::open(&AlsaConfig {
                device: "null".into(),
                period_frames,
                ..AlsaConfig::default()
            })
            .unwrap();
            let params = alsa.params();
            let fds = alsa.poll_descriptors().unwrap();
            let shared = Arc::new(SharedEngineState::new(&config));
            let eventfd = || Arc::new(EventFd::new().unwrap());
            let (input, dsp) = rtrb::RingBuffer::new(8192);
            let (_, direct) = rtrb::RingBuffer::new(8192);
            let (commands, command_rx) = rtrb::RingBuffer::new(8);
            let (tx, events) = rtrb::RingBuffer::new(8);
            let desired = config.desired_dsp(0);
            let rt = RtThread::new(
                config,
                params.rate,
                RateRatio::ONE,
                desired,
                None,
                Some(Box::new(alsa)),
                params,
                fds,
                // The tests supply graph buffers and avoid triggering PipeWire.
                SendRawStream(std::ptr::NonNull::dangling(), 0),
                shared,
                eventfd(),
                eventfd(),
                eventfd(),
                dsp,
                direct,
                command_rx,
                tx,
                Processor::default(),
            );
            Self {
                rt,
                input,
                commands,
                events,
            }
        }

        fn reacquire(&mut self, required_chain_seq: Option<u64>) {
            self.commands.push(RtControlCmd::SuspendForRelease).unwrap();
            self.rt.drain_control_commands();
            let Ok(RtEvent::ReleasedIdle {
                old_alsa: Some(alsa),
                old_fds: alsa_fds,
            }) = self.events.pop()
            else {
                panic!("release did not return the PCM");
            };
            self.resume(alsa, alsa_fds, required_chain_seq);
        }

        fn resume(
            &mut self,
            alsa: Box<AlsaOutput>,
            alsa_fds: Vec<libc::pollfd>,
            required_chain_seq: Option<u64>,
        ) {
            let graph_rate = self.rt.active_graph_rate;
            let desired_dsp = self.rt.rt_dsp_cfg;
            let negotiated_key = NegotiatedKey {
                graph_rate,
                period_out: Some(self.rt.params.period_frames),
                rates: None,
                refused: crate::lifecycle::Rungs::EMPTY,
                transient: crate::lifecycle::Rungs::EMPTY,
                generation: desired_dsp.generation,
                session: 0,
            };
            self.commands
                .push(RtControlCmd::Resume {
                    alsa,
                    alsa_fds,
                    params: self.rt.params,
                    graph_rate,
                    actual_ratio: RateRatio::ONE,
                    target_sink: SinkChoice::Dsp,
                    desired_dsp,
                    negotiated_key,
                    required_chain_seq,
                    new_driver_stream: None,
                    new_dsp_cons: None,
                    new_direct_cons: None,
                    dsp_in_buf: None,
                    direct_in_buf: None,
                    out_buf: None,
                    fade_in_frames: 0,
                    hold_error: false,
                })
                .unwrap();

            self.rt.drain_control_commands();
        }

        fn start_carrier(&mut self, rate: u32) {
            self.drive_carrier(rate, self.rt.params.period_frames * 4);
        }

        fn drive_carrier(&mut self, rate: u32, quantum: u32) {
            self.rt.shared.driving.store(true, Ordering::Release);
            self.rt.shared.dsp_streaming.store(true, Ordering::Release);
            self.rt
                .shared
                .dsp_client_running
                .store(true, Ordering::Release);
            // The measurement carrier drives the DSP node even without a
            // rate-arbitrated source. Keep the graph clock live for this test call.
            let mut clock: spa::sys::spa_io_clock = unsafe { std::mem::zeroed() };
            clock.target_rate.num = 1;
            clock.target_rate.denom = rate;
            clock.target_duration = u64::from(quantum);
            self.rt.shared.io.store_clock(&mut clock);
            self.rt.iteration();
            self.rt.shared.io.clear_all();
        }
    }

    #[test]
    fn an_idle_resume_without_a_sequence_still_waits_for_the_chain() {
        let mut rig = NullPcm::open(false);
        rig.reacquire(None);
        assert!(rig.rt.suspended);
        assert_eq!(rig.rt.shared.state(), EngineState::Switching);
        assert!(rig.events.pop().is_err());

        rig.rt.processor.chain_seq = Some(0);
        rig.rt.poll_processor();
        assert!(!rig.rt.suspended);
        assert!(!rig.rt.alsa_running);
        assert_eq!(rig.rt.shared.state(), EngineState::Ready);
        assert!(matches!(rig.events.pop(), Ok(RtEvent::Resumed)));
    }

    #[test]
    fn an_idle_reopen_replaces_the_deferred_streaming_acknowledgment() {
        let mut rig = NullPcm::open(false);
        rig.rt.shared.dsp_streaming.store(true, Ordering::Release);
        rig.rt.processor.chain_seq = Some(1);
        rig.reacquire(Some(1));
        assert_eq!(rig.rt.shared.state(), EngineState::Switching);
        assert!(rig.events.pop().is_err());

        rig.rt.suspend_for_reopen();
        let Ok(RtEvent::NeedReopen {
            old_alsa: Some(alsa),
            old_fds,
            ..
        }) = rig.events.pop()
        else {
            panic!("reopen did not return the PCM");
        };
        rig.rt.shared.dsp_streaming.store(false, Ordering::Release);
        rig.resume(alsa, old_fds, Some(1));
        assert_eq!(rig.rt.shared.state(), EngineState::Ready);
        assert!(matches!(rig.events.pop(), Ok(RtEvent::Resumed)));

        rig.rt.cmd_efd.signal();
        rig.rt.iteration();
        assert!(rig.events.pop().is_err(), "duplicate Resumed after reopen");
    }

    #[test]
    fn a_streaming_resume_waits_for_the_requested_chain_and_the_first_pcm_write() {
        let mut rig = NullPcm::open(true);
        rig.rt.shared.dsp_streaming.store(true, Ordering::Release);
        rig.rt.processor.chain_seq = Some(1);
        rig.reacquire(Some(2));
        assert!(rig.rt.suspended);
        assert_eq!(rig.rt.shared.state(), EngineState::Switching);
        assert!(rig.events.pop().is_err());

        rig.rt.processor.chain_seq = Some(2);
        rig.rt.poll_processor();
        assert!(!rig.rt.suspended);
        assert_eq!(rig.rt.shared.state(), EngineState::Switching);
        assert!(rig.events.pop().is_err());

        // The keep-awake PCM starts on silence before the graph can play.
        rig.rt.iteration();
        assert!(rig.rt.idle_pcm && rig.rt.alsa_running);
        assert!(rig.events.pop().is_err());

        for _ in 0..24 * rig.rt.params.period_frames {
            rig.input.push(0.25).unwrap();
        }
        let shared = Arc::clone(&rig.rt.shared);
        rig.rt.processor.on_process = Some(Box::new(move || {
            shared.release_requested.store(true, Ordering::Release);
        }));
        let before = rig.rt.shared.frames_out.load(Ordering::Relaxed);
        rig.start_carrier(rig.rt.active_graph_rate);
        assert_eq!(rig.rt.processor.first_sample, Some(0.25));
        assert_eq!(rig.rt.shared.frames_out.load(Ordering::Relaxed), before);
        assert_eq!(rig.rt.shared.state(), EngineState::Switching);
        assert!(rig.events.pop().is_err());

        // Reprime on silence without ending the pending streaming resume.
        rig.rt
            .shared
            .release_requested
            .store(false, Ordering::Release);
        rig.rt.shared.driving.store(false, Ordering::Release);
        rig.rt.iteration();
        assert!(rig.rt.idle_pcm && rig.rt.alsa_running);
        assert!(rig.events.pop().is_err());

        // While the block that will be written is rendered, the resume is
        // still pending: the acknowledgment (Playing, then Resumed) follows
        // the device start after that block's PCM write.
        let shared = Arc::clone(&rig.rt.shared);
        let seen = Arc::new(std::sync::Mutex::new(None));
        let at_process = Arc::clone(&seen);
        rig.rt.processor.on_process = Some(Box::new(move || {
            *at_process.lock().unwrap() =
                Some((shared.state(), shared.frames_out.load(Ordering::Relaxed)));
        }));
        let before = rig.rt.shared.frames_out.load(Ordering::Relaxed);
        rig.start_carrier(rig.rt.active_graph_rate);
        assert_eq!(
            *seen.lock().unwrap(),
            Some((EngineState::Switching, before)),
            "acknowledged before the first carrier block was written"
        );
        assert!(rig.rt.shared.frames_out.load(Ordering::Relaxed) > before);
        assert_eq!(rig.rt.shared.state(), EngineState::Playing);
        assert!(matches!(rig.events.pop(), Ok(RtEvent::Resumed)));
        assert!(rig.events.pop().is_err());
    }

    #[test]
    fn idle_pcm_feeds_the_first_same_rate_carrier_block_on_the_open_handle() {
        let mut rig = NullPcm::open(true);
        rig.rt.iteration();
        assert!(rig.rt.idle_pcm && rig.rt.alsa_running);
        assert_eq!(rig.rt.shared.state(), EngineState::Ready);
        assert_eq!(rig.rt.processor.first_sample, None);
        let alsa = &**rig.rt.alsa_opt.as_ref().unwrap() as *const AlsaOutput;
        for _ in 0..24 * rig.rt.params.period_frames {
            rig.input.push(0.25).unwrap();
        }

        rig.start_carrier(rig.rt.active_graph_rate);
        assert!(!rig.rt.idle_pcm && rig.rt.alsa_running);
        assert_eq!(&**rig.rt.alsa_opt.as_ref().unwrap() as *const _, alsa);
        assert_eq!(rig.rt.processor.first_sample, Some(0.25));
        assert_eq!(rig.rt.shared.state(), EngineState::Playing);
        assert!(rig.events.pop().is_err());
    }

    #[test]
    fn idle_pcm_hands_back_the_handle_when_playback_requires_another_rate() {
        let mut rig = NullPcm::open(true);
        rig.rt.iteration();
        assert!(rig.rt.alsa_running);
        rig.start_carrier(44_100);
        assert!(!rig.rt.alsa_running && rig.rt.alsa_opt.is_none());
        assert!(matches!(
            rig.events.pop(),
            Ok(RtEvent::NeedReopen {
                target_rate: 44_100,
                old_alsa: Some(_),
                ..
            })
        ));
    }

    #[test]
    fn interrupted_idle_drain_discards_only_the_outgoing_prefix() {
        let NullPcm {
            mut rt, mut input, ..
        } = NullPcm::open(true);
        rt.iteration();
        rt.idle_pcm = false;
        rt.shared.set_state(EngineState::Playing);
        for _ in 0..32 {
            input.push(0.125).unwrap();
        }
        let shared = Arc::clone(&rt.shared);
        rt.processor.on_tail.replace(Some(Box::new(move || {
            // The outgoing boundary has been captured. New samples arrive
            // before the drain is interrupted, so they belong to the next run.
            for _ in 0..16 {
                input.push(0.25).unwrap();
            }
            shared.release_requested.store(true, Ordering::Release);
        })));

        rt.finish_playback(true);
        assert_eq!(rt.dsp_cons.slots(), 16);
        assert_eq!(rt.dsp_cons.pop().unwrap(), 0.25);
    }

    #[test]
    fn idle_varispeed_uses_the_priming_watermark_before_output() {
        let mut rig = NullPcm::open_with_period(true, 1024);
        rig.rt.iteration();
        rig.rt.processor.speed = Some(Speed {
            requested: 1.0,
            limit: 2.0,
        });
        rig.rt.shared.varispeed_cmd.send(1.5, 0.0);
        let speed = rig
            .rt
            .prepare_idle_varispeed(Some(SinkChoice::Dsp), 1024, 1024)
            .unwrap();
        assert_eq!(speed, 1.5);
        let watermark = rig.rt.idle_cushion_frames(1024, 1024, 4096);
        assert_eq!(watermark, rig.rt.vs.scheduler().watermark());
        assert!(watermark >= 1536 + 1024);

        for _ in 0..2 * 1024 {
            rig.input.push(0.25).unwrap();
        }
        // Model an outstanding PipeWire cycle until the test supplies its
        // result. The scheduler cannot time it out during either call.
        let completed = rig.rt.shared.cycle_counter(false).load(Ordering::Acquire);
        assert!(rig.rt.vs.poll(u64::MAX / 2, 1024, completed).trigger);
        let written = rig.rt.shared.frames_out.load(Ordering::Relaxed);
        rig.drive_carrier(rig.rt.active_graph_rate, 1024);
        assert!(rig.rt.alsa_running && rig.rt.idle_pcm);
        assert!(rig.rt.shared.frames_out.load(Ordering::Relaxed) > written);
        assert_eq!(rig.rt.dsp_cons.slots(), 2 * 1024);
        assert_eq!(rig.rt.processor.first_sample, None);

        for _ in 0..2 * (watermark - 1024) {
            rig.input.push(0.25).unwrap();
        }
        rig.drive_carrier(rig.rt.active_graph_rate, 1024);
        assert!(!rig.rt.idle_pcm && rig.rt.alsa_running);
        assert_eq!(rig.rt.processor.first_sample, Some(0.25));
        assert_eq!(rig.rt.dsp_cons.slots(), 2 * (watermark - 1536));
    }

    #[test]
    fn idle_xrun_reprime_preserves_the_next_tracks_opening() {
        let mut rig = NullPcm::open(true);
        rig.rt.iteration();
        let samples = (24 * rig.rt.params.period_frames) as usize;
        for _ in 0..samples {
            rig.input.push(0.25).unwrap();
        }

        // Model the state after ALSA recovers the xrun to Prepared and
        // the idle write loop notices the PCM has stopped.
        let alsa = rig.rt.alsa_opt.as_mut().unwrap();
        alsa.drop_frames().unwrap();
        alsa.prepare().unwrap();
        rig.rt.alsa_running = false;
        let written = rig.rt.shared.frames_out.load(Ordering::Relaxed);
        rig.start_carrier(rig.rt.active_graph_rate);
        assert!(rig.rt.idle_pcm && rig.rt.alsa_running);
        assert_eq!(rig.rt.dsp_cons.slots(), samples);
        assert_eq!(rig.rt.processor.first_sample, None);
        assert_eq!(
            rig.rt.shared.frames_out.load(Ordering::Relaxed) - written,
            u64::from(rig.rt.params.buffer_frames),
        );

        rig.start_carrier(rig.rt.active_graph_rate);
        assert_eq!(rig.rt.processor.first_sample, Some(0.25));
    }

    #[test]
    fn full_cushion_after_retune_waits_for_pcm_room_without_a_graph_wake() {
        let mut rig = NullPcm::open_with_period(true, 1024);
        rig.rt.iteration();
        rig.rt.processor.speed = Some(Speed {
            requested: 1.0,
            limit: 2.0,
        });
        rig.rt
            .prepare_idle_varispeed(Some(SinkChoice::Dsp), 1024, 1024);
        let old_watermark = rig.rt.vs.scheduler().watermark();
        rig.rt
            .prepare_idle_varispeed(Some(SinkChoice::Dsp), 512, 1024);
        let watermark = rig.rt.vs.scheduler().watermark();
        assert!(watermark < old_watermark);
        assert_eq!(rig.rt.vs_wake, Some(0));
        for _ in 0..2 * watermark {
            rig.input.push(0.25).unwrap();
        }

        rig.rt.data_efd.signal();
        // A command can interrupt the ALSA wait. A graph completion alone cannot.
        rig.rt.cmd_efd.signal();
        rig.rt.wait_for_idle_room(0, 1024);
        assert_eq!(rig.rt.vs_wake, None);
        assert_eq!(rig.rt.pollfds.len(), rig.rt.alsa_fds.len() + 1);
        assert_ne!(rig.rt.pollfds.last().unwrap().revents & libc::POLLIN, 0);
        assert_eq!(rig.rt.dsp_cons.slots(), 2 * watermark);
    }

    #[test]
    fn setting_off_stays_ready_without_running_the_pcm() {
        let mut rig = NullPcm::open(false);
        rig.rt.cmd_efd.signal();
        rig.rt.iteration();
        assert!(!rig.rt.idle_pcm && !rig.rt.alsa_running);
        assert!(!rig.rt.alsa_opt.as_ref().unwrap().is_running());
        assert_eq!(rig.rt.shared.state(), EngineState::Ready);
    }
}
