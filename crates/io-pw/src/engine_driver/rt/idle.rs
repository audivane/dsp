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
