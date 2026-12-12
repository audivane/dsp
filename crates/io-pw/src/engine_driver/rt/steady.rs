//! Poll the running PCM, process and write one period, and pace the graph.

use super::graph::{RtGraph, drain_ring, take_block_input};
use super::*;
use crate::clock::mono_raw_now_ns;
use audivane_io_core::varispeed::r#loop::Handover;

/// What a steady-state poll hands to the period it opens with.
pub(super) struct SteadyRun {
    /// The DAC's queue at the poll, device frames.
    pub(super) delay: i64,
    pub(super) cur_rate: u32,
    pub(super) cur_q: u64,
    pub(super) chunk_in: usize,
    pub(super) chunk_out: usize,
    pub(super) period_out: u32,
}

/// A steady-state poll either opens a period, or ends the iteration.
enum PollOutcome {
    Period(SteadyRun),
    End(RtStep),
}

impl<P: EngineAudioProcessor> RtThread<P> {
    pub(super) fn steady_iteration(
        &mut self,
        target_sink: SinkChoice,
        live_key: Option<NegotiatedKey>,
    ) -> RtStep {
        let run = match self.steady_poll(target_sink, live_key) {
            PollOutcome::Period(run) => run,
            PollOutcome::End(step) => return step,
        };
        self.steady_period(run)
    }

    /// Steady-state polling: wait for the DAC (or an owed graph cycle), then
    /// read its status and plan the period it opens.
    fn steady_poll(
        &mut self,
        target_sink: SinkChoice,
        live_key: Option<NegotiatedKey>,
    ) -> PollOutcome {
        self.pollfds.clear();
        self.pollfds.extend_from_slice(&self.alsa_fds);
        let cmd_idx = self.pollfds.len();
        let cmd_fd = self.cmd_efd.as_raw_fd();
        let data_fd = self.data_efd.as_raw_fd();
        self.pollfds.push(libc::pollfd {
            fd: cmd_fd,
            events: libc::POLLIN,
            revents: 0,
        });
        // Varispeed also wakes on each cycle completion (`data_efd`).
        let data_idx = self.vs.is_active().then(|| {
            self.pollfds.push(libc::pollfd {
                fd: data_fd,
                events: libc::POLLIN,
                revents: 0,
            });
            self.pollfds.len() - 1
        });
        // Wake for an owed graph cycle (period/quantum mismatch, or the
        // varispeed schedule's next slot) as well as for the DAC.
        let next_due = if self.vs.is_active() {
            self.vs_wake
        } else {
            self.pacer.next_due_ns()
        };
        let timeout_ns = next_due.map_or(200_000_000, |due| {
            due.saturating_sub(mono_now_ns()).min(200_000_000)
        });
        let timeout = libc::timespec {
            tv_sec: (timeout_ns / 1_000_000_000) as libc::time_t,
            tv_nsec: (timeout_ns % 1_000_000_000) as libc::c_long,
        };
        let rc = unsafe {
            libc::ppoll(
                self.pollfds.as_mut_ptr(),
                self.pollfds.len() as libc::nfds_t,
                &timeout,
                std::ptr::null(),
            )
        };
        self.vs
            .sync_hold(&self.shared.varispeed_cmd, &self.shared.varispeed);
        self.rt_guard.on_iteration(
            &self.shared.rt,
            self.processor.running_generation(),
            self.vs.hold_seq(),
        );
        if self.shared.pipewire_loss.load(Ordering::Acquire) != self.pipewire_loss {
            return PollOutcome::End(RtStep::Continue);
        }
        if rc >= 0 && self.vs.is_active() {
            // A completion or the slot time: the schedule may trigger the
            // next cycle. The ALSA fds ready in the same ppoll are handled
            // below as usual.
            let completed = data_idx.is_some_and(|i| self.pollfds[i].revents != 0);
            if completed {
                self.data_efd.drain();
            }
            if completed || self.vs_wake.is_some_and(|w| mono_now_ns() >= w) {
                let speed = self
                    .processor
                    .varispeed(
                        self.active_sink,
                        self.active_ratio,
                        self.active_graph_rate,
                        self.channels,
                    )
                    .map_or(1.0, |port| port.speed());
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
                    self.pace_rate,
                    self.pace_q,
                    &self.vs_delay,
                    speed,
                );
            }
        } else if rc >= 0
            && self
                .pacer
                .take_due(mono_now_ns(), self.pace_q, self.pace_rate)
        {
            self.clock_state.advance_and_trigger(
                &self.shared.io,
                self.raw_stream.0.as_ptr(),
                self.pace_rate,
                self.pace_q,
                self.pace_delay_graph,
            );
        }
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                return PollOutcome::End(RtStep::Continue);
            }
            let _ = self.event_stash.push_or_stash(
                RtEvent::FatalError {
                    msg: "ALSA poll error",
                },
                &mut self.rt_to_ctrl_tx,
                &self.ctrl_efd,
            );
            return PollOutcome::End(RtStep::Break);
        }
        if self.pollfds[cmd_idx].revents != 0 {
            self.cmd_efd.drain();
            return PollOutcome::End(RtStep::Continue);
        }
        if rc == 0 {
            return PollOutcome::End(RtStep::Continue);
        }
        if data_idx.is_some() && self.pollfds[..cmd_idx].iter().all(|p| p.revents == 0) {
            // Only a cycle completion: nothing for the DAC yet.
            return PollOutcome::End(RtStep::Continue);
        }

        let Some(alsa) = self.alsa_opt.as_mut() else {
            return PollOutcome::End(RtStep::Continue);
        };
        let _ = alsa.poll_revents(&self.pollfds[..cmd_idx]);

        let (avail, delay) = match alsa.avail_and_delay() {
            Ok(v) => v,
            Err(_) => {
                note_xruns(&self.shared, alsa.xruns(), &mut self.handle_xruns);
                self.alsa_running = false;
                return PollOutcome::End(RtStep::Continue);
            }
        };
        self.shared
            .alsa_delay_frames
            .store(delay, Ordering::Relaxed);
        note_xruns(&self.shared, alsa.xruns(), &mut self.handle_xruns);
        // The clock delay's DAC term, tracked from here to each trigger.
        self.vs_delay.dac_read(mono_now_ns(), delay, true);
        self.vs_delay.clear_pending();
        // The followers' convention: the status's delay at its timestamp
        // (the last pointer update), not at the time this code runs: the
        // wakeup's lateness would make every follower play that much late.
        // Only a running stream's: stopped (an xrun), the status still has a
        // timestamp, with a delay of 0 (the end of what was written, not the
        // DAC's position).
        match alsa.status_reading() {
            Ok((ts, d, true)) if ts > 0 => self.processor.dac_read(d, ts),
            Ok((_, _, false)) => {}
            _ if alsa.is_running() => self.processor.dac_read(delay, mono_raw_now_ns()),
            _ => {}
        }

        if alsa.needs_restart()
            || !alsa.is_running()
            || self.shared.device_gone.load(Ordering::Relaxed)
        {
            self.alsa_running = false;
            return PollOutcome::End(RtStep::Continue);
        }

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

        // Check if active sink switch, updated DesiredDspConfig, or rate switch requires ALSA reopen.
        let need_reopen = decide_rt_reopen(
            self.rt_dsp_cfg,
            live_key,
            self.active_sink,
            target_sink,
            self.active_graph_rate,
            cur_rate,
            self.active_ratio,
        )
        .is_some()
            || (target_sink != self.active_sink
                && !self.processor.has_chain_for(target_sink, self.active_ratio));
        if need_reopen && self.pending_reopen.is_none() {
            self.pending_reopen = Some((cur_rate, cur_q as u32, target_sink));
            let fade_out_frames = ((self.params.rate as usize) * FADE_MS) / 1000;
            self.fade_ramp.start_fade_out(fade_out_frames);
            self.shared.fade_outs.fetch_add(1, Ordering::Relaxed);
            self.shared.set_state(EngineState::Switching);
        } else if target_sink != self.active_sink && self.pending_reopen.is_none() {
            self.active_sink = target_sink;
        }

        let period_out = self.params.period_frames.max(1);
        let (chunk_in, chunk_out) = self.planner.plan(self.active_ratio, period_out);
        if (avail as usize) < chunk_out {
            return PollOutcome::End(RtStep::Continue);
        }
        // Frames the prefill planned beyond the buffer go out first, before
        // any input is taken for the next block.
        match write_carry_ahead(
            &mut self.carry,
            &mut **alsa,
            self.channels,
            &self.shared,
            self.pipewire_loss,
        ) {
            CarryNext::Block => {}
            CarryNext::Wait => return PollOutcome::End(RtStep::Continue),
            CarryNext::Restart => {
                self.alsa_running = false;
                return PollOutcome::End(RtStep::Continue);
            }
        }
        PollOutcome::Period(SteadyRun {
            delay,
            cur_rate,
            cur_q,
            chunk_in,
            chunk_out,
            period_out,
        })
    }

    /// One DAC period: varispeed's part, the block, its write, and the
    /// reopen or graph cycle it leaves owed.
    pub(super) fn steady_period(&mut self, run: SteadyRun) -> RtStep {
        // Varispeed: take the schedule over, retune it, or hand it back
        // (once the ring holds the first raw pull). No stage runs while the
        // graph moved to another rate (a reopen is fading out; the input is
        // discarded then).
        {
            let vs_period = vs_period_frames(self.active_ratio, run.period_out);
            let mark = (self.processor.running_generation(), self.vs.hold_seq());
            let port = if run.cur_rate == self.active_graph_rate {
                self.processor.varispeed(
                    self.active_sink,
                    self.active_ratio,
                    self.active_graph_rate,
                    self.channels,
                )
            } else {
                None
            };
            let raw_pull = if self.active_sink == SinkChoice::Dsp {
                run.chunk_in
            } else {
                0
            };
            let wait_ns = (run.chunk_in as u64 * 1_000_000_000)
                / u64::from(self.active_graph_rate.max(1))
                / 2;
            let mut graph = RtGraph {
                clock_state: &mut self.clock_state,
                shared: &self.shared,
                raw_stream: self.raw_stream,
                data_efd: &self.data_efd,
                other: None,
                channels: self.channels,
                guard: &mut self.rt_guard,
                mark,
            };
            let h = vsl::handover(
                &mut self.vs,
                &mut graph,
                &self.dsp_cons,
                port,
                self.channels,
                self.active_graph_rate,
                vs_period,
                run.cur_q as u32,
                raw_pull,
                &self.vs_delay,
                wait_ns,
            );
            if matches!(h, Handover::Started | Handover::Restarted) {
                self.vs_delay
                    .set_geometry(self.active_ratio, self.active_graph_rate);
            }
            if let Handover::HandedBack { .. } = h {
                self.pacer.reset();
                if self.active_sink == SinkChoice::Dsp {
                    // What the refill did not bring in yet: a period and a
                    // quantum, so the raw path's next pull finds them.
                    let q = run.cur_q.max(1) as usize;
                    let want = run.chunk_in + q;
                    let fill = vsl::ring_fill(&self.dsp_cons, self.channels);
                    self.pacer.owe(want.saturating_sub(fill).div_ceil(q) as u32);
                }
            }
            if h != Handover::Unchanged {
                self.vs.publish(&self.shared.varispeed);
            }
        }
        if self.vs.is_active() {
            self.pace_q = run.cur_q;
            self.pace_rate = run.cur_rate;
        } else {
            self.vs_wake = None;
        }

        let out_samples_len = run.chunk_out * self.channels;
        // Varispeed: the period's stage calls (split when the period is
        // longer than one call takes), each planned, pulled and processed;
        // the schedule is polled around each block.
        let mut t0 = mono_now_ns();
        let vs_ran = if self.vs.is_active()
            && self
                .processor
                .varispeed(
                    self.active_sink,
                    self.active_ratio,
                    self.active_graph_rate,
                    self.channels,
                )
                .is_some()
        {
            let nd = drain_ring(&mut self.direct_cons) / self.channels;
            self.shared
                .direct_drained_unused
                .fetch_add(nd as u64, Ordering::Relaxed);
            self.vs_delay
                .set_latency(self.processor.latency_out_frames(self.active_sink));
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
            let played = vsl::run_period(
                &mut self.vs,
                &mut graph,
                &mut self.processor,
                PeriodBufs {
                    ring: &mut self.dsp_cons,
                    dsp_in: &mut self.dsp_in_buf,
                    direct_in: &self.direct_in_buf,
                    out: &mut self.out_buf[..out_samples_len],
                },
                &self.shared.varispeed_cmd,
                PeriodPlan {
                    sink: self.active_sink,
                    ratio: self.active_ratio,
                    graph_rate: self.active_graph_rate,
                    channels: self.channels,
                    pos: self.planner.pos,
                    n_in: run.chunk_in,
                    n_out: run.chunk_out,
                    kind: PullKind::Play,
                    source_limit: None,
                    prime_wait_ns: None,
                    poll: true,
                    quantum: run.cur_q,
                },
                &mut self.vs_delay,
            );
            if let Some(played) = played {
                self.shared
                    .dsp_popped_frames
                    .fetch_add(played.taken as u64, Ordering::Relaxed);
            }
            played
        } else {
            None
        };
        if let Some(played) = vs_ran {
            self.vs_wake = played.wake_at_ns;
        }
        let in_samples_len =
            vs_ran.map_or(run.chunk_in * self.channels, |r| r.pulled * self.channels);

        let popped = match self.active_sink {
            _ if vs_ran.is_some() => vs_ran.map_or(0, |r| r.taken * self.channels),
            SinkChoice::Direct => {
                let nd = drain_ring(&mut self.dsp_cons) / self.channels;
                self.shared
                    .dsp_drained_unused
                    .fetch_add(nd as u64, Ordering::Relaxed);
                let (n, gone) = take_block_input(
                    &mut self.direct_cons,
                    &mut self.direct_in_buf[..in_samples_len],
                    run.cur_rate,
                    self.active_graph_rate,
                );
                self.shared
                    .direct_popped_frames
                    .fetch_add((n / self.channels) as u64, Ordering::Relaxed);
                self.shared
                    .direct_drained_unused
                    .fetch_add((gone / self.channels) as u64, Ordering::Relaxed);
                // Discarded input is no underrun.
                if gone > 0 { in_samples_len } else { n }
            }
            _ => {
                let nd = drain_ring(&mut self.direct_cons) / self.channels;
                self.shared
                    .direct_drained_unused
                    .fetch_add(nd as u64, Ordering::Relaxed);
                let (n, gone) = take_block_input(
                    &mut self.dsp_cons,
                    &mut self.dsp_in_buf[..in_samples_len],
                    run.cur_rate,
                    self.active_graph_rate,
                );
                self.shared
                    .dsp_popped_frames
                    .fetch_add((n / self.channels) as u64, Ordering::Relaxed);
                self.shared
                    .dsp_drained_unused
                    .fetch_add((gone / self.channels) as u64, Ordering::Relaxed);
                // Discarded input is no underrun.
                if gone > 0 { in_samples_len } else { n }
            }
        };
        if popped < in_samples_len {
            self.shared.ring_underruns.fetch_add(1, Ordering::Relaxed);
            let missing_frames = ((in_samples_len - popped) / self.channels) as u64;
            match self.active_sink {
                SinkChoice::Direct => {
                    self.shared
                        .direct_zero_periods
                        .fetch_add(1, Ordering::Relaxed);
                    self.shared
                        .direct_zero_frames
                        .fetch_add(missing_frames, Ordering::Relaxed);
                }
                _ => {
                    self.shared.dsp_zero_periods.fetch_add(1, Ordering::Relaxed);
                    self.shared
                        .dsp_zero_frames
                        .fetch_add(missing_frames, Ordering::Relaxed);
                }
            }
        }

        #[cfg(feature = "pipewire-test-faults")]
        if let Some(stall) = self.test_stall
            && self.shared.frames_out.load(Ordering::Relaxed) >= stall.after_frames_out
        {
            self.test_stall = None;
            std::thread::sleep(stall.duration);
        }

        if vs_ran.is_none() {
            t0 = mono_now_ns();
            if let Some(alsa) = &self.alsa_opt {
                let (device, pair) = alsa.output_route();
                self.processor.note_output_route(device, pair);
            }
            self.processor.process_block(
                self.active_sink,
                &self.dsp_in_buf[..in_samples_len],
                &self.direct_in_buf[..in_samples_len],
                &mut self.out_buf[..out_samples_len],
                self.channels,
                self.active_ratio,
                self.active_graph_rate,
                self.planner.pos,
            );
        }
        self.planner
            .commit(run.chunk_in, run.chunk_out, run.period_out);
        let dt_ns = mono_now_ns().saturating_sub(t0);
        let cycle_ns =
            (run.chunk_in as f64) * 1_000_000_000.0 / (self.active_graph_rate.max(1) as f64);
        let inst_load = if cycle_ns > 0.0 {
            (dt_ns as f64) / cycle_ns
        } else {
            0.0
        };
        self.processor.note_processing_load(inst_load);
        self.dsp_load_ewma = self.dsp_load_ewma * 0.9 + inst_load * 0.1;
        self.shared
            .dsp_load_bits
            .store(self.dsp_load_ewma.to_bits(), Ordering::Relaxed);
        // `rt_load_max`, and the processing budget varispeed's cap is
        // derated for.
        self.vs.note_load(
            mono_now_ns(),
            inst_load,
            self.processor.varispeed(
                self.active_sink,
                self.active_ratio,
                self.active_graph_rate,
                self.channels,
            ),
        );
        self.shared
            .rt_load_max_bits
            .store(self.vs.load().peak().to_bits(), Ordering::Relaxed);

        self.fade_ramp
            .apply_interleaved(&mut self.out_buf[..out_samples_len], self.channels);

        let shared = &self.shared;
        let stop_write = || {
            shared.stop.load(Ordering::Acquire) || shared.release_requested.load(Ordering::Acquire)
        };
        let Some(alsa) = self.alsa_opt.as_mut() else {
            return RtStep::Continue;
        };
        let write_res = alsa
            .write_i32_all_until(&self.out_buf[..out_samples_len], stop_write)
            .ok();
        note_xruns(&self.shared, alsa.xruns(), &mut self.handle_xruns);
        self.rt_guard.period_done(&self.shared.rt);

        match write_res {
            Some(written) => {
                self.shared
                    .frames_out
                    .fetch_add(written as u64, Ordering::Relaxed);
                self.vs_delay.wrote(written, run.chunk_in);
            }
            None => {
                self.alsa_running = false;
                return RtStep::Continue;
            }
        }

        if alsa.needs_restart() || !alsa.is_running() {
            self.alsa_running = false;
            return RtStep::Continue;
        }

        if let Some((target_rate, target_quantum, reopen_sink)) = self.pending_reopen
            && self.fade_ramp.is_fade_out_done()
        {
            let _ = alsa.drop_frames();
            if self.alsa_opt.is_some()
                && self.reopen_gate.rt_try_begin_reopen()
                && let Some(old_alsa) = take_counted(
                    &mut self.alsa_opt,
                    |a| a.xruns(),
                    &self.shared,
                    &mut self.handle_xruns,
                )
            {
                let old_fds = std::mem::take(&mut self.alsa_fds);
                self.inflight_reopen = Some((target_rate, reopen_sink));
                let _ = self.event_stash.push_or_stash(
                    RtEvent::NeedReopen {
                        target_rate,
                        target_quantum,
                        target_sink: reopen_sink,
                        old_alsa: Some(old_alsa),
                        old_fds,
                        device_failed: false,
                    },
                    &mut self.rt_to_ctrl_tx,
                    &self.ctrl_efd,
                );
                self.shared.reopens.fetch_add(1, Ordering::Relaxed);
                self.alsa_running = false;
                self.suspended = true;
                self.pending_reopen = None;
                return RtStep::Continue;
            }
            self.pending_reopen = None;
        }

        // One graph cycle per quantum consumed. Cycles a period owes beyond
        // the first are fired from the poll above, spaced (never back to
        // back: the source clients could not keep up and PipeWire would
        // fill those cycles with silence).
        if self.vs.is_active() {
            self.vs.publish(&self.shared.varispeed);
            return RtStep::Continue;
        }
        self.pacer.consumed(run.chunk_in as u64, run.cur_q);
        self.pace_q = run.cur_q;
        self.pace_rate = run.cur_rate;
        // The DAC's queue, and the alignment delay ahead of the chain
        // (multi-device; zero without followers).
        self.pace_delay_graph = i64::from(
            self.active_ratio
                .scale_to_input(run.delay.clamp(0, i64::from(u32::MAX)) as u32),
        ) + self.processor.alignment_frames(self.active_sink) as i64;
        if self.pacer.take_due(mono_now_ns(), run.cur_q, run.cur_rate) {
            self.clock_state.advance_and_trigger(
                &self.shared.io,
                self.raw_stream.0.as_ptr(),
                run.cur_rate,
                run.cur_q,
                self.pace_delay_graph,
            );
        }
        RtStep::Continue
    }
}
