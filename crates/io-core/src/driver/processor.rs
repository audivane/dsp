//! The engine's real-time processing hook.

use crate::varispeed::rt::VarispeedPort;
use audivane_protocol::RateRatio;
use audivane_protocol::ipc::{OutputChannels, SinkChoice};

/// Real-time audio processing hook invoked on the ALSA RT thread for every
/// DAC period. Implementations must be strictly allocation-free and lock-free.
pub trait EngineAudioProcessor: Send + 'static {
    /// The device and physical stereo mapping of the PCM taking this block.
    fn note_output_route(&mut self, _device: &str, _pair: OutputChannels) {}

    /// Process one period block from whichever sink currently owns the DAC.
    ///
    /// - `active_sink`: `SinkChoice::Direct` (ratio guaranteed 1) or `SinkChoice::Dsp`.
    /// - `dsp_in`: interleaved `f32` frames from `audivane_dsp`.
    /// - `direct_in`: interleaved `f32` frames from `audivane_direct`.
    /// - `out`: interleaved left-justified `i32` output at `rate * ratio`:
    ///   exactly `ratio.frames_out(in_pos, frames)` frames (see
    ///   [`RateRatio::frames_out`]; `frames * ratio` for integer ratios).
    /// - `in_pos`: input frames handed to `process_block` since the last
    ///   [`Self::reset_dsp_state`]: where this block sits on the rational
    ///   frame grid. A processor keeps its chains on that grid (a chain that
    ///   is not, e.g. one just installed, is moved onto it).
    #[allow(clippy::too_many_arguments)]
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
    );

    /// Execute an injected deterministic self-test block through the exact
    /// Direct bypass conversion path (`f32 -> i32`).
    fn run_selftest_direct(&mut self, in_samples: &[f32], out_samples: &mut [i32]);

    /// Poll non-blocking lock-free control updates (e.g. chain swaps, A/B side,
    /// self-test jobs) on the RT thread.
    ///
    /// `is_streaming` is `true` only when the ALSA output is actively streaming
    /// audio blocks; when `false`, pending swaps install immediately without
    /// waiting on warm-up or crossfade ramps that cannot advance while idle.
    fn poll_updates(
        &mut self,
        active_sink: SinkChoice,
        graph_rate: u32,
        actual_ratio: RateRatio,
        is_streaming: bool,
    );

    /// Return current DSP algorithmic latency in output frames (`0` on Direct or bypass).
    fn latency_out_frames(&self, active_sink: SinkChoice) -> usize;

    /// The part of [`Self::latency_out_frames`] that is the multi-device
    /// alignment (the master's delay for its followers), output frames: in
    /// the total latency, not filter delay.
    fn align_out_frames(&self, _active_sink: SinkChoice) -> usize {
        0
    }

    /// The convolution's own delay in the active chain, graph-rate frames
    /// (its IRs' bulk delay plus the convolver's block; `0` without
    /// convolution, on Direct or bypass). Part of the filter delay.
    fn conv_latency_frames(&self, _active_sink: SinkChoice) -> usize {
        0
    }

    /// Reset internal filter/convolver state cleanly when playback stops.
    fn reset_dsp_state(&mut self);

    /// Return whether the active DSP chain is installed for `(active_sink, actual_ratio)`
    /// without an in-progress crossfade and has reached at least `required_seq`
    /// (when provided).
    fn is_chain_ready(
        &self,
        _active_sink: SinkChoice,
        _actual_ratio: RateRatio,
        _required_seq: Option<u64>,
    ) -> bool {
        true
    }

    /// Whether `sink` has what it plays at `ratio` (no chain needed, or one
    /// built for it is installed or on its way in), so a switch to it needs
    /// no reopen. A sink without it would wait for a chain only a
    /// negotiation builds.
    fn has_chain_for(&self, sink: SinkChoice, ratio: RateRatio) -> bool {
        self.is_chain_ready(sink, ratio, None)
    }

    /// The varispeed stage, when one runs for the next block of
    /// `active_sink` at `ratio` and `graph_rate` with `channels` channels
    /// (the DSP sink with DSP on, a stage built for that rate and channel
    /// count). While it returns one, the driver pulls through it (the block
    /// handed to [`Self::process_block`] then holds the planned source
    /// frames, and the processor knows the nominal count from its plan) and
    /// schedules graph cycles by watermark
    /// ([`crate::varispeed::sched::VarispeedScheduler`]). `None`: no stage,
    /// so the driver plays raw blocks.
    fn varispeed(
        &mut self,
        _active_sink: SinkChoice,
        _ratio: RateRatio,
        _graph_rate: u32,
        _channels: usize,
    ) -> Option<&mut dyn VarispeedPort> {
        None
    }

    /// The PCM period in output frames, set when the device opens.
    fn set_device_period(&mut self, _period_out: u32) {}

    /// Processing time as a fraction of the period, measured by the driver.
    fn note_processing_load(&mut self, _load: f64) {}

    /// The newest config generation whose chain runs on this thread: the
    /// active one, or one warming up next to it (unheard, but its cost is
    /// the thread's). An overload demotion is published with it. 0 when the
    /// processor has no generations.
    fn running_generation(&self) -> u64 {
        0
    }

    /// The DAC was read at a wakeup: `delay` device frames queued ahead of
    /// the DAC at `time_ns` (`CLOCK_MONOTONIC_RAW`, the domain of ALSA's
    /// status timestamps), with everything [`Self::process_block`] has
    /// output written. Multi-device: the processor publishes its position
    /// at the DAC from it.
    fn dac_read(&mut self, _delay: i64, _time_ns: u64) {}

    /// [`Self::dac_read`] for a device whose reading times scatter about
    /// its clock: `sync_ns` is the same reading's time on a coherent fit of
    /// the device clock, for the position the processor publishes to
    /// followers only. Everything else (measurements) takes the raw
    /// `time_ns`, as from [`Self::dac_read`].
    /// A rejected reading has no sync time. Keep the previous point until
    /// a good reading arrives or [`Self::output_gap`] invalidates it.
    fn dac_read_fitted(&mut self, delay: i64, time_ns: u64, _sync_ns: Option<u64>) {
        self.dac_read(delay, time_ns);
    }

    /// The part of [`Self::latency_out_frames`] that delays the source
    /// before any stage (multi-device alignment), graph frames, on the
    /// path `active_sink` plays. The clock's `delay` and the stream-end
    /// flush count it on the path without varispeed.
    fn alignment_frames(&self, _active_sink: SinkChoice) -> usize {
        0
    }

    /// The most [`Self::alignment_frames`] can grow to while a drain runs
    /// (the stream-end flush budgets it).
    fn alignment_max_frames(&self, active_sink: SinkChoice) -> usize {
        self.alignment_frames(active_sink)
    }

    /// Graph frames of silence the chain needs after the last source frame
    /// on the path `active_sink` plays so its delayed output (the
    /// upsampler's latency, convolution, the limiter's lookahead) plays
    /// out: the stream-end flush feeds this many after the ring and any
    /// alignment line. Not the varispeed stage's own tail
    /// ([`VarispeedPort::tail_frames`]). 0: nothing is held back.
    fn chain_tail_frames(&self, _active_sink: SinkChoice) -> usize {
        0
    }

    /// The PCM was prepared for a new stream (a start, a reopen, a
    /// recovery): nothing the processor delayed before belongs to it.
    fn stream_prepared(&mut self) {}

    /// The old PCM queue was discarded and the processor's history cleared.
    /// A stream may be parked with no new PCM preparation to report.
    fn output_queue_discarded(&mut self) {}

    /// Invalidate the position followers use until fresh audio reaches
    /// the DAC. Count `frames` of driver-inserted silence, or zero for
    /// a clock discontinuity or a discarded queue.
    fn output_gap(&mut self, _frames: usize) {}

    /// The device was reopened (at the same rate or another): a new stream
    /// on the device, unlike an xrun recovery. What the processor learnt
    /// of the last stream's music (the virtual DAC headroom) goes.
    fn device_reopened(&mut self) {}
}
