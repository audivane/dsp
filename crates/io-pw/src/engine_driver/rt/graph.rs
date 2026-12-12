//! Varispeed graph view and sink-side buffer helpers for the RT thread.

use super::super::pw::session::StreamSideData;
use super::super::*;
use crate::clock::{DriverClockState, EventFd, FadeRamp, mono_now_ns};
use audivane_io_alsa::{AlsaOutput, NegotiatedParams};
use audivane_io_core::varispeed::r#loop::{
    self as vsl, PeriodBufs, PeriodPlan, VsDelay, VsDrain, VsGraph,
};
use audivane_io_core::varispeed::rt::VarispeedDriver;
use audivane_io_core::varispeed::sched::PullKind;
use audivane_protocol::RateRatio;
use audivane_protocol::ipc::SinkChoice;
use pipewire as pw;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

/// The PipeWire graph as the varispeed steps see it
/// ([`VsGraph`]).
pub(crate) struct RtGraph<'a> {
    pub(crate) clock_state: &'a mut DriverClockState,
    pub(crate) shared: &'a SharedEngineState,
    pub(crate) raw_stream: SendRawStream,
    pub(crate) data_efd: &'a EventFd,
    /// The other sink's ring, drained while priming.
    pub(crate) other: Option<&'a mut rtrb::Consumer<f32>>,
    pub(crate) channels: usize,
    /// The overload guard, run at each [`VsGraph::checkpoint`] with the
    /// chain generation and the varispeed hold's sequence that run
    /// (`(generation, hold_seq)`, read when the graph is built).
    pub(crate) guard: &'a mut crate::rt_overload::RtLoopGuard,
    pub(crate) mark: (u64, u64),
}

impl VsGraph for RtGraph<'_> {
    fn now_ns(&self) -> u64 {
        mono_now_ns()
    }

    fn completed(&self) -> u64 {
        self.shared.cycle_counter(false).load(Ordering::Acquire)
    }

    fn trigger(&mut self, rate: u32, quantum: u64, delay: i64, speed: f64) {
        if self.stopping() {
            return;
        }
        self.clock_state.advance_and_trigger_at(
            &self.shared.io,
            self.raw_stream.0.as_ptr(),
            rate,
            quantum,
            delay,
            speed,
        );
    }

    fn wait_until(&mut self, until_ns: u64) {
        let wait_ns = until_ns.saturating_sub(mono_now_ns()).max(50_000);
        let ts = libc::timespec {
            tv_sec: (wait_ns / 1_000_000_000) as libc::time_t,
            tv_nsec: (wait_ns % 1_000_000_000) as libc::c_long,
        };
        let mut pfd = [libc::pollfd {
            fd: self.data_efd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        }];
        unsafe {
            libc::ppoll(pfd.as_mut_ptr(), 1, &ts, std::ptr::null());
        }
        self.data_efd.drain();
    }

    fn stopping(&self) -> bool {
        self.shared.stop.load(Ordering::Acquire)
            || self.shared.pipewire_loss.load(Ordering::Acquire) != self.raw_stream.1
    }

    fn checkpoint(&mut self) {
        self.guard
            .on_iteration(&self.shared.rt, self.mark.0, self.mark.1);
    }

    fn drain_other(&mut self) {
        if let Some(other) = self.other.as_mut() {
            let n = drain_ring(other) / self.channels.max(1);
            self.shared
                .direct_drained_unused
                .fetch_add(n as u64, Ordering::Relaxed);
        }
    }
}

/// The fade that ends the stream-end flush ([`drain_alsa_tail`]): it
/// starts `lead_in` output frames into the block it is started for, so it
/// can end exactly where the flush does, and ramps down over `len`.
#[derive(Clone, Debug)]
pub(crate) struct TailCut {
    pub(crate) ramp: FadeRamp,
    pub(crate) len: usize,
    pub(crate) lead_in: usize,
    pub(crate) started: bool,
}

impl TailCut {
    pub(crate) fn new(len: usize) -> Self {
        Self {
            ramp: FadeRamp::unity(),
            len,
            lead_in: 0,
            started: false,
        }
    }

    /// Start the fade `lead_in` frames into the next block (once).
    pub(crate) fn start(&mut self, lead_in: usize) {
        if !self.started {
            self.started = true;
            self.lead_in = lead_in;
            self.ramp.start_fade_out(self.len);
        }
    }

    pub(crate) fn started(&self) -> bool {
        self.started
    }

    /// Fully faded: everything after is silent.
    pub(crate) fn done(&self) -> bool {
        self.started && self.lead_in == 0 && self.ramp.is_fade_out_done()
    }

    /// Started and not finished.
    pub(crate) fn fading(&self) -> bool {
        self.started && !self.done()
    }

    pub(crate) fn apply(&mut self, samples: &mut [i32], channels: usize) {
        if !self.started || channels == 0 {
            return;
        }
        let skip = (self.lead_in * channels).min(samples.len());
        self.lead_in -= skip / channels;
        self.ramp.apply_interleaved(&mut samples[skip..], channels);
    }
}

/// The graph for the tail drain: the source has ended, so no cycle is
/// triggered; only the clock is read.
struct NoCycles<'a> {
    stopping: &'a dyn Fn() -> bool,
}

impl VsGraph for NoCycles<'_> {
    fn now_ns(&self) -> u64 {
        mono_now_ns()
    }

    fn completed(&self) -> u64 {
        0
    }

    fn trigger(&mut self, _rate: u32, _quantum: u64, _delay: i64, _speed: f64) {}

    fn wait_until(&mut self, _until_ns: u64) {}

    fn stopping(&self) -> bool {
        (self.stopping)()
    }
}

/// Read one buffer from a sink stream into its ring. Returns nothing; the
/// caller bumps the per-sink cycle marker and wakes the ALSA RT thread.
pub(crate) fn process_sink_buffer(stream: &pw::stream::Stream, data: &mut StreamSideData) {
    let has_links = if data.is_direct {
        data.shared.direct_has_links.load(Ordering::Relaxed)
    } else {
        data.shared.dsp_has_links.load(Ordering::Relaxed)
    };
    let Some(mut buffer) = stream.dequeue_buffer() else {
        if has_links {
            data.shared.note_short_buffer(data.is_direct);
        }
        return;
    };
    let datas = buffer.datas_mut();
    let Some(first) = datas.first_mut() else {
        if has_links {
            data.shared.note_short_buffer(data.is_direct);
        }
        return;
    };
    let chunk = first.chunk();
    let offset = chunk.offset() as usize;
    let size = chunk.size() as usize;
    let Some(bytes) = first.data() else {
        if has_links {
            data.shared.note_short_buffer(data.is_direct);
        }
        return;
    };
    let end = offset.saturating_add(size).min(bytes.len());
    let start = offset.min(end);
    let valid = &bytes[start..end];

    let ch = data.channels.max(1);
    let frames = (valid.len() / 4) / ch;
    if frames == 0 {
        if has_links {
            data.shared.note_short_buffer(data.is_direct);
        }
        return;
    }
    // Varispeed counts the cycles that deliver less than a quantum (the
    // watermark refills from the ring either way).
    if !data.is_direct
        && data.shared.varispeed.is_active()
        && frames < data.shared.quantum.load(Ordering::Relaxed) as usize
    {
        data.shared.varispeed.note_short_cycle();
    }
    let samples_needed = frames * ch;
    let payload = &valid[..samples_needed * 4];
    if has_links && payload.iter().all(|&b| b == 0) {
        data.shared.note_zero_buffer(data.is_direct);
    }
    let written = push_f32_le_bytes(&mut data.prod, payload);
    data.shared
        .note_pushed_frames(data.is_direct, (written / ch) as u64);
    if written < samples_needed {
        data.shared
            .note_dropped_frames(data.is_direct, ((samples_needed - written) / ch) as u64);
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn drain_alsa_tail<P: EngineAudioProcessor>(
    alsa: &mut AlsaOutput,
    active_sink: SinkChoice,
    dsp_cons: &mut rtrb::Consumer<f32>,
    direct_cons: &mut rtrb::Consumer<f32>,
    processor: &mut P,
    fade_ramp: &mut FadeRamp,
    dsp_in_buf: &mut [f32],
    direct_in_buf: &mut [f32],
    out_buf: &mut [i32],
    params: NegotiatedParams,
    channels: usize,
    ratio: RateRatio,
    graph_rate: u32,
    planner: &mut PeriodPlanner,
    carry: &mut OutCarry,
    vs: &mut VarispeedDriver,
    pipewire_generation: u64,
    shared: &SharedEngineState,
    rt_guard: &mut crate::rt_overload::RtLoopGuard,
    keep_running: bool,
) {
    let stopping = || {
        shared.stop.load(Ordering::Acquire)
            || shared.pipewire_generation_lost(pipewire_generation)
            || (keep_running && shared.release_requested.load(Ordering::Acquire))
    };
    if stopping() {
        return;
    }
    let period_out = params.period_frames.max(1);

    // Varispeed: the stage's whole tail is pulled as padding once the ring
    // is empty (`VsDrain`). No cycles are triggered here: the source has
    // ended. The deadline covers what is queued: the ring at the applied
    // speed, the tail, and the device's own delay.
    let vs_tail = if vs.is_active() {
        processor
            .varispeed(active_sink, ratio, graph_rate, channels)
            .map(|port| (port.tail_frames(), port.drain_speed()))
    } else {
        None
    };
    let queued = match active_sink {
        SinkChoice::Direct => direct_cons.slots(),
        _ => dsp_cons.slots(),
    } / channels.max(1);
    let mut source_left = keep_running.then_some(queued);
    let device_delay = alsa.delay().unwrap_or(0);
    let (tail, speed) = vs_tail.unwrap_or((0, 1.0));
    // The alignment line (multi-device) holds source ahead of the stage or
    // the chain: zeros push it out too, at the drain speed. So does the
    // chain's own delay (the upsampler, convolution, lookahead), after the
    // stage at the graph rate: without it a stream's last stretch (up to
    // the filter's latency) never plays, and stops at full level.
    let align_tail =
        (processor.alignment_max_frames(active_sink) as f64 / speed.max(0.5)).ceil() as usize;
    let fade_graph = (graph_rate as usize * DRAIN_CUT_MS / 1000).max(1);
    let flush_tail = align_tail + processor.chain_tail_frames(active_sink);
    let flush_tail = if keep_running && active_sink == SinkChoice::Dsp {
        flush_tail.max(fade_graph)
    } else {
        flush_tail
    };
    let mut flush_left = flush_tail;
    let deadline = Instant::now()
        + Duration::from_nanos(vsl::drain_deadline_ns(
            queued,
            speed,
            tail + flush_tail,
            device_delay,
            ratio,
            graph_rate,
            period_out,
        ));
    let mut vs_drain = VsDrain::default();
    let mut no_delay = VsDelay::new(ratio, graph_rate);
    // The flush (the ring is empty) ends under a short fade: over its last
    // frames, so a stream stopped mid-music does not step to silence; or at
    // once when a new stream or a device release arrives, so neither waits
    // for the tail. The flush plays the chain's whole delay (the stream's
    // last stretch of music) uncapped; volume and mute still apply during
    // it (each block syncs the volume), and the deadline bounds it.
    let has_flush = tail + flush_tail > 0;
    let mut cut = TailCut::new(params.rate as usize * DRAIN_CUT_MS / 1000);
    while !stopping() {
        // The drain can write for a while (the device has room) without
        // returning to the RT loop: the overload guard runs here too.
        rt_guard.on_iteration(&shared.rt, processor.running_generation(), vs.hold_seq());
        // The carried frames go ahead of the tail (with or without one),
        // never after it.
        match write_carry_ahead(carry, alsa, channels, shared, pipewire_generation) {
            CarryNext::Block => {}
            CarryNext::Wait if Instant::now() < deadline && !stopping() => {
                let _ = alsa.wait_for_period(40);
                continue;
            }
            CarryNext::Wait | CarryNext::Restart => break,
        }
        let rem = match active_sink {
            SinkChoice::Direct => direct_cons.slots(),
            _ => dsp_cons.slots(),
        }
        .min(source_left.map_or(usize::MAX, |n| n * channels));
        let vs_tail = if vs.is_active() {
            processor
                .varispeed(active_sink, ratio, graph_rate, channels)
                .map(|port| port.tail_frames())
        } else {
            None
        };
        // Frames still to play before the drain ends (the ring's, then the
        // flush's), when known: `None` while varispeed still pulls the ring.
        // A fade under way finishes even past the flush's end (on zeros).
        let left = match vs_tail {
            Some(tail) => {
                let more = vs_drain.more(rem / channels.max(1), tail + flush_tail);
                if !more && !cut.fading() {
                    break;
                }
                vs_drain.left()
            }
            None if rem == 0 && flush_left == 0 && !cut.fading() => break,
            None => Some(rem / channels.max(1) + flush_left),
        };
        if Instant::now() >= deadline || stopping() || cut.done() {
            break;
        }
        let Ok(avail) = alsa.avail() else { break };
        if alsa.needs_restart() {
            break;
        }
        let (chunk_in, chunk_out) = planner.plan(ratio, period_out);
        let flushing = rem == 0;
        if !cut.started() {
            if flushing
                && ((shared.driving.load(Ordering::Acquire) && shared.pick_sink().is_some())
                    || shared.release_requested.load(Ordering::Acquire))
            {
                cut.start(0);
            } else if has_flush
                && let Some(remaining) = left
                && remaining < chunk_in + fade_graph
            {
                // The fade ends where the drain does:
                // it starts in this period once that is less than a period
                // and a fade away. With a short chain delay that is still in
                // the ring's last frames: a stream stopped mid-music never
                // steps to silence.
                let lead_in = remaining.saturating_sub(fade_graph);
                cut.start(lead_in * chunk_out / chunk_in.max(1));
            }
        }
        let in_samples_len = chunk_in * channels;
        let out_samples_len = chunk_out * channels;
        if stopping() {
            break;
        }
        if avail < chunk_out as u32 {
            let _ = alsa.wait_for_period(40);
            continue;
        }
        let vs_ran = if vs_tail.is_some() {
            let run = vsl::run_period(
                vs,
                &mut NoCycles {
                    stopping: &stopping,
                },
                processor,
                PeriodBufs {
                    ring: dsp_cons,
                    dsp_in: dsp_in_buf,
                    direct_in: direct_in_buf,
                    out: &mut out_buf[..out_samples_len],
                },
                &shared.varispeed_cmd,
                PeriodPlan {
                    sink: active_sink,
                    ratio,
                    graph_rate,
                    channels,
                    pos: planner.pos,
                    n_in: chunk_in,
                    n_out: chunk_out,
                    kind: PullKind::Drain,
                    source_limit: source_left,
                    prime_wait_ns: None,
                    poll: false,
                    quantum: 0,
                },
                &mut no_delay,
            );
            vs_drain.pulled(chunk_in);
            if let (Some(left), Some(run)) = (&mut source_left, &run) {
                *left -= run.taken;
            }
            run.is_some()
        } else {
            false
        };
        if !vs_ran {
            if rem == 0 {
                flush_left = flush_left.saturating_sub(chunk_in);
            }
            let (ring, input) = match active_sink {
                SinkChoice::Direct => (&mut *direct_cons, &mut direct_in_buf[..in_samples_len]),
                _ => (&mut *dsp_cons, &mut dsp_in_buf[..in_samples_len]),
            };
            let limit = source_left.map_or(input.len(), |left| (left * channels).min(input.len()));
            let taken = pop_f32_zero_pad(ring, &mut input[..limit]);
            input[limit..].fill(0.0);
            if let Some(left) = &mut source_left {
                *left -= taken / channels;
            }
            let (device, pair) = alsa.output_route();
            processor.note_output_route(device, pair);
            processor.process_block(
                active_sink,
                &dsp_in_buf[..in_samples_len],
                &direct_in_buf[..in_samples_len],
                &mut out_buf[..out_samples_len],
                channels,
                ratio,
                graph_rate,
                planner.pos,
            );
        }
        planner.commit(chunk_in, chunk_out, period_out);
        fade_ramp.apply_interleaved(&mut out_buf[..out_samples_len], channels);
        cut.apply(&mut out_buf[..out_samples_len], channels);
        if alsa
            .write_i32_all_until(&out_buf[..out_samples_len], stopping)
            .is_err()
            || alsa.needs_restart()
        {
            break;
        }
    }

    if let Some(left) = source_left {
        let ring = match active_sink {
            SinkChoice::Direct => direct_cons,
            _ => dsp_cons,
        };
        // A fault or timeout can leave part of the outgoing stream queued.
        // Leave the frames the producer added beyond the drain boundary.
        discard_ring_prefix(ring, left * channels);
    }

    let mut padded_periods = 0u32;
    let max_wait_periods = (params.buffer_frames / period_out).max(2) + 2;
    // After a cut, the device is stopped as soon as the fade has played
    // (everything queued is the silence written after it), not a whole
    // buffer later: the new stream waits no longer than it must.
    let mut silence_queued: i64 = 0;
    // accounted below so a mid-stream silence pad is visible in telemetry
    while padded_periods < max_wait_periods && Instant::now() < deadline && !stopping() {
        rt_guard.on_iteration(&shared.rt, processor.running_generation(), vs.hold_seq());
        let Ok((avail, delay)) = alsa.avail_and_delay() else {
            break;
        };
        if stopping()
            || alsa.needs_restart()
            || delay <= 0
            || ((keep_running || cut.done()) && delay <= silence_queued)
        {
            break;
        }
        if avail >= period_out {
            let written = alsa.write_silence(period_out).unwrap_or(0);
            padded_periods += 1;
            silence_queued += written as i64;
        } else {
            let _ = alsa.wait_for_period(40);
        }
    }
    shared
        .drain_silence_periods
        .fetch_add(padded_periods as u64, Ordering::Relaxed);
}

#[inline]
fn push_f32_le_bytes(prod: &mut rtrb::Producer<f32>, bytes: &[u8]) -> usize {
    let total_samples = bytes.len() / 4;
    let writable = prod.slots().min(total_samples);
    if writable == 0 {
        return 0;
    }
    if let Ok(mut chunk) = prod.write_chunk_uninit(writable) {
        let (first, second) = chunk.as_mut_slices();
        let mut idx = 0;
        for slot in first.iter_mut() {
            let b = &bytes[idx * 4..idx * 4 + 4];
            slot.write(f32::from_le_bytes([b[0], b[1], b[2], b[3]]));
            idx += 1;
        }
        for slot in second.iter_mut() {
            let b = &bytes[idx * 4..idx * 4 + 4];
            slot.write(f32::from_le_bytes([b[0], b[1], b[2], b[3]]));
            idx += 1;
        }
        // Safety: every slot in `first` and `second` has been initialized.
        unsafe { chunk.commit_all() };
        idx
    } else {
        0
    }
}

#[inline]
pub(crate) fn pop_f32_zero_pad(cons: &mut rtrb::Consumer<f32>, dst: &mut [f32]) -> usize {
    let avail = cons.slots().min(dst.len());
    if avail > 0
        && let Ok(chunk) = cons.read_chunk(avail)
    {
        let (first, second) = chunk.as_slices();
        let n1 = first.len();
        dst[..n1].copy_from_slice(first);
        if !second.is_empty() {
            dst[n1..avail].copy_from_slice(second);
        }
        chunk.commit_all();
    }
    if avail < dst.len() {
        dst[avail..].fill(0.0);
    }
    avail
}

#[inline]
/// The active sink's input for the next block: `(popped samples, samples
/// discarded)`. While the graph runs at another rate than the device was
/// opened for (a reopen for the new rate is fading out), what the ring
/// delivers belongs to the new rate: through the old chain it would play at
/// the wrong speed. It is discarded and the block gets silence, so the fade
/// only carries what the chain already holds for the old open.
pub(crate) fn take_block_input(
    cons: &mut rtrb::Consumer<f32>,
    dst: &mut [f32],
    graph_rate: u32,
    opened_rate: u32,
) -> (usize, usize) {
    if graph_rate != opened_rate {
        dst.fill(0.0);
        return (0, drain_ring(cons));
    }
    (pop_f32_zero_pad(cons, dst), 0)
}

pub(crate) fn drain_ring(cons: &mut rtrb::Consumer<f32>) -> usize {
    discard_ring_prefix(cons, cons.slots())
}

fn discard_ring_prefix(cons: &mut rtrb::Consumer<f32>, samples: usize) -> usize {
    let avail = samples.min(cons.slots());
    if avail > 0
        && let Ok(chunk) = cons.read_chunk(avail)
    {
        chunk.commit_all();
    }
    avail
}

/// Steady-state graph-cycle pacing for the DAC-driven loop.
///
/// Each ALSA period consumes `period_in` graph frames; PipeWire produces one
/// quantum per cycle. Normally the two are equal (see [`scaled_quantum`]) and
/// the loop fires one cycle per period. When they differ (PipeWire runs
/// another quantum: `clock.force-quantum`, a client asking for lower latency,
/// a non-default `clock.power-of-two-quantum`) a period owes several cycles,
/// or a fraction of one. Firing several back to back starves the source
/// clients (they have not finished the previous cycle, so PipeWire fills the
/// next with silence), so owed cycles are spread at least half a quantum
/// apart and the ring keeps a cushion across graph cycles instead.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CyclePacer {
    pub(crate) credit: u64,
    pub(crate) owed: u64,
    pub(crate) next_ns: u64,
}

impl CyclePacer {
    /// Limit on work carried into a new DAC period after a stall.
    pub(crate) const MAX_CARRIED_CYCLES: u64 = 8;

    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }

    /// Account `frames` graph frames written to the DAC.
    pub(crate) fn consumed(&mut self, frames: u64, quantum: u64) {
        let q = quantum.max(1);
        // A live quantum decrease can turn prior fractional credit into
        // whole cycles. Count those cycles against the same carry limit.
        if self.credit >= q {
            self.owed = self.owed.saturating_add(self.credit / q);
            self.credit %= q;
        }
        let frames = self.credit.saturating_add(frames);
        let earned = frames / q;
        self.credit = frames % q;
        // A small graph quantum can earn more cycles in a single period
        // than we allow to carry over from earlier periods.
        let carried = self.owed.min(Self::MAX_CARRIED_CYCLES);
        self.owed = carried.saturating_add(earned);
    }

    /// Owe `cycles` more (a handover from the varispeed schedule tops the
    /// ring up to a period and a quantum).
    pub(crate) fn owe(&mut self, cycles: u32) {
        self.owed = self
            .owed
            .saturating_add(u64::from(cycles))
            .min(Self::MAX_CARRIED_CYCLES);
    }

    /// Minimum spacing between two cycles, ns.
    pub(crate) fn spacing_ns(quantum: u64, rate: u32) -> u64 {
        quantum.saturating_mul(500_000_000) / u64::from(rate.max(1))
    }

    /// Whether a cycle should be fired now; if so, books it.
    pub(crate) fn take_due(&mut self, now_ns: u64, quantum: u64, rate: u32) -> bool {
        if self.owed == 0 || now_ns < self.next_ns {
            return false;
        }
        self.owed -= 1;
        self.next_ns = now_ns.saturating_add(Self::spacing_ns(quantum, rate));
        true
    }

    /// When the next owed cycle is due (`None` when nothing is owed).
    pub(crate) fn next_due_ns(&self) -> Option<u64> {
        (self.owed > 0).then_some(self.next_ns)
    }
}

/// Graph frames the ring must hold before the DAC starts: one period, plus
/// two quanta when the period and the quantum differ, because then the
/// cycles feeding a period no longer arrive right before it is written
/// (capped so the ring never has to hold more than it can).
pub(crate) fn start_cushion_frames(period_in: u32, quantum: u32, ring_frames: usize) -> usize {
    let want = if period_in == quantum {
        period_in as usize
    } else {
        period_in as usize + 2 * quantum as usize
    };
    want.min(
        ring_frames
            .saturating_sub(quantum as usize)
            .max(period_in as usize),
    )
}

/// Earliest deadline for the next priming graph cycle.
///
/// A cycle must start at least one nominal period after both the previous
/// deadline and the completion of the previous cycle, so a slow or jittery
/// cycle can never be followed immediately by a catch-up burst of cycles that
/// outruns follower clients' converters (which produced an all-zero PipeWire
/// block and broke bit-perfect playback). `completion_ns` is `None` when no
/// cycle was triggered for the previous slot. The total wait stays bounded
/// because every cycle's completion wait has its own timeout.
pub(crate) fn next_prime_deadline_ns(
    previous_deadline_ns: u64,
    completion_ns: Option<u64>,
    period_ns: u64,
) -> u64 {
    let after_previous = previous_deadline_ns.saturating_add(period_ns);
    match completion_ns {
        Some(completed_ns) => after_previous.max(completed_ns.saturating_add(period_ns)),
        None => after_previous,
    }
}
