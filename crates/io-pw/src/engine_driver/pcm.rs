//! PCM sink plumbing: the output trait, the prefill carry and the
//! rational period planner.

use super::*;
use audivane_io_alsa::AlsaOutput;
use audivane_protocol::RateRatio;
use std::sync::atomic::Ordering;

/// Source frames a varispeed block can take: the stage's most for the
/// largest call (`2n + 1` at `n` = 8192), so the input buffers never grow
/// for it.
pub(crate) const VS_MAX_SRC_FRAMES: usize = 2 * 8192 + 2;

/// Splits the DAC's fixed periods into input blocks on the rational frame
/// grid ([`RateRatio::frames_out`]).
///
/// Integer ratios: `period / ratio` input frames give `period / ratio *
/// ratio` output frames, every period.
/// Rational ratios: one input frame can complete several output frames, so
/// a period is planned as the fewest input frames that produce at least
/// what the DAC still needs, and the few frames written beyond a period
/// (fewer than `ceil(up / down)`) are credited to the next one.
///
/// The planner restarts (position and carried frames back to 0) on every
/// DSP reset and device reopen, and on its own when the ratio changes: a
/// position on one ratio's frame grid means nothing on another's.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PeriodPlanner {
    /// Input frames processed since the last DSP reset.
    pub(crate) pos: u64,
    /// Output frames written beyond the periods so far.
    pub(crate) credit: usize,
    /// The ratio `pos` and `credit` count on.
    pub(crate) ratio: RateRatio,
}

impl PeriodPlanner {
    /// `(input frames, output frames)` for the next `period_out`-frame period.
    pub(crate) fn plan(&mut self, ratio: RateRatio, period_out: u32) -> (usize, usize) {
        if ratio != self.ratio {
            *self = Self {
                ratio,
                ..Self::default()
            };
        }
        let period_out = period_out.max(1) as usize;
        if ratio.is_integer() {
            let r = ratio.up.max(1) as usize;
            let n_in = (period_out.max(r) / r).max(1);
            return (n_in, n_in * r);
        }
        let want = period_out.saturating_sub(self.credit).max(1);
        let n_in = ratio.frames_in_for(self.pos, want);
        (n_in, ratio.frames_out(self.pos, n_in))
    }

    /// Account a processed block of `n_in` -> `n_out` frames.
    pub(crate) fn commit(&mut self, n_in: usize, n_out: usize, period_out: u32) {
        self.pos += n_in as u64;
        self.credit = (self.credit + n_out).saturating_sub(period_out as usize);
    }

    /// Account a silent prime of `n_out` frames: no input was processed,
    /// so the position stays, but the frames count toward the credit like
    /// audio, so the primes after it still fit the buffer.
    pub(crate) fn commit_silence(&mut self, n_out: usize, period_out: u32) {
        self.credit = (self.credit + n_out).saturating_sub(period_out as usize);
    }

    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }
}

/// A silent prime (no source data yet): the planned period's frames of
/// silence, no more than the buffer takes (auto-start is off, so nothing
/// frees room), credited to the planner. Frames written, `None` when the
/// write failed.
pub(crate) fn prime_silence<W: PcmSink>(
    w: &mut W,
    planner: &mut PeriodPlanner,
    prime_out: usize,
    period_out: u32,
) -> Option<usize> {
    let frames = prime_out.min(w.room().unwrap_or(prime_out));
    let n = w.write_silence(frames)?;
    planner.commit_silence(n, period_out);
    Some(n)
}

/// [`OutCarry::write_ahead`] on the running device, counting the carried
/// frames written (in `frames_out` and on their own).
pub(crate) fn write_carry_ahead<W: PcmSink>(
    carry: &mut OutCarry,
    w: &mut W,
    channels: usize,
    shared: &SharedEngineState,
) -> CarryNext {
    let stop =
        || shared.stop.load(Ordering::Acquire) || shared.release_requested.load(Ordering::Acquire);
    let (n, next) = carry.write_ahead(w, channels, &stop);
    if n > 0 {
        shared.frames_out.fetch_add(n as u64, Ordering::Relaxed);
        shared
            .carry_frames_out
            .fetch_add(n as u64, Ordering::Relaxed);
    }
    next
}
/// Where the RT thread writes output: the ALSA device, or a test double.
#[doc(hidden)]
pub trait PcmSink {
    /// Frames the buffer has room for now (`None` when ALSA cannot say).
    fn room(&mut self) -> Option<usize>;
    /// Write all of `samples`, waiting (bounded) for room; frames written,
    /// `None` when the write failed.
    fn write_all(&mut self, samples: &[i32], stop: &dyn Fn() -> bool) -> Option<usize>;
    /// Write `frames` of digital silence; frames written, `None` when the
    /// write failed.
    fn write_silence(&mut self, frames: usize) -> Option<usize>;
    /// An underrun recovery prepared the device: it must be prefilled and
    /// started again before the next block.
    fn needs_restart(&self) -> bool;
}

impl PcmSink for AlsaOutput {
    fn room(&mut self) -> Option<usize> {
        self.avail().ok().map(|a| a as usize)
    }

    fn write_all(&mut self, samples: &[i32], stop: &dyn Fn() -> bool) -> Option<usize> {
        self.write_i32_all_until(samples, stop).ok()
    }

    fn write_silence(&mut self, frames: usize) -> Option<usize> {
        AlsaOutput::write_silence(self, frames as u32).ok()
    }

    fn needs_restart(&self) -> bool {
        AlsaOutput::needs_restart(self)
    }
}

/// What may follow [`OutCarry::write_ahead`].
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CarryNext {
    /// Nothing is carried: write the block.
    Block,
    /// Frames are still carried and the device has no room yet: wait for
    /// it before taking the next block.
    Wait,
    /// The device was prepared again (an underrun): prefill and restart;
    /// the prefill writes the carried frames first.
    Restart,
}

/// Most frames the prefill can carry: fewer than `ceil(up / down)` for any
/// rational pair of engine rates (integer ratios carry none), with room.
pub const CARRY_MAX_FRAMES: usize = 64;

/// Count the open handle's xruns (`now`, [`AlsaOutput::xruns`], which
/// starts at 0 on every open) into the driver's lifetime total, and publish
/// the handle's count for status. `seen` is what was counted of this handle
/// so far (0 for a new one). Real-time safe: atomics only, no logging.
#[inline]
pub(crate) fn note_xruns(shared: &SharedEngineState, now: u64, seen: &mut u64) {
    if now > *seen {
        shared.xrun_events.fetch_add(now - *seen, Ordering::Relaxed);
    }
    *seen = now;
    shared.xruns.store(now, Ordering::Relaxed);
}

/// Close-side [`Option::take`] of the open handle: its xruns not counted
/// yet (an underrun in the tail drain, with no steady iteration after it)
/// are counted first, so none goes unreported. `xruns` reads a handle's
/// count.
#[inline]
pub(crate) fn take_counted<A>(
    handle: &mut Option<A>,
    xruns: impl Fn(&A) -> u64,
    shared: &SharedEngineState,
    seen: &mut u64,
) -> Option<A> {
    if let Some(h) = handle.as_ref() {
        note_xruns(shared, xruns(h), seen);
    }
    handle.take()
}

/// On the control thread: log the underruns the RT thread counted since
/// the last call (`logged`: the total logged so far). Returns how many were
/// new.
pub(crate) fn log_new_xruns(shared: &SharedEngineState, logged: &mut u64) -> u64 {
    let total = shared.xrun_events.load(Ordering::Relaxed);
    let new = total.saturating_sub(*logged);
    if new > 0 {
        log::warn!("ALSA xrun on playback ({new} new, {total} since the driver started)");
        *logged = total;
    }
    new
}

/// On the control thread: log the alsa-lib messages counted on the audio
/// thread (`total`, [`alsa_lib_errors`]) since the last call. Returns how
/// many were new.
pub(crate) fn log_new_alsa_lib_errors(total: u64, logged: &mut u64) -> u64 {
    let new = total.saturating_sub(*logged);
    if new > 0 {
        log::warn!(
            "alsa-lib reported {new} error(s) on the audio thread (not printed there; \
             the driver's own messages say what failed)"
        );
        *logged = total;
    }
    new
}

/// How many whole periods the prefill writes before `start()`: as many as
/// the negotiated buffer holds, at least one. Auto-start is off, so nothing
/// frees room before `start()`; a period past the buffer would overflow the
/// carry. The margin is the carry itself: on a rational grid the periods
/// add up to fewer than `ceil(up / down)` frames more than planned (at most
/// 59 for any pair the driver opens), which it holds until the device runs.
/// A buffer under two periods (a byte-capped USB buffer at 3.072 MHz holds
/// 1.5 periods of 65,536 frames) so starts with one period queued.
pub fn prefill_periods(buffer_frames: u32, period_frames: u32) -> u32 {
    (buffer_frames / period_frames.max(1)).max(1)
}

/// Output frames planned before the device starts that its buffer cannot
/// take yet. On a rational grid the prefill periods add up to a few frames
/// more than the buffer (the planner credits them to the next period), and
/// with auto-start off nothing frees room before `start()`, so they wait
/// here, in order, and go out first once the device runs. Preallocated:
/// never grows on the RT thread.
#[doc(hidden)]
pub struct OutCarry {
    pub(crate) buf: Vec<i32>,
    /// Samples held (interleaved).
    pub(crate) len: usize,
}

impl OutCarry {
    pub fn with_capacity(samples: usize) -> Self {
        Self {
            buf: vec![0; samples],
            len: 0,
        }
    }

    pub fn clear(&mut self) {
        self.len = 0;
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Prefill write of `out` (the device is not running): what fits goes
    /// to the device without waiting, after anything already carried; the
    /// rest is carried. `(frames written, frames dropped)`: a drop only if
    /// the carry is full, which a prefill of whole periods never reaches.
    pub fn prime_write<W: PcmSink>(
        &mut self,
        w: &mut W,
        out: &[i32],
        channels: usize,
        stop: &dyn Fn() -> bool,
    ) -> (usize, usize) {
        let ch = channels.max(1);
        let mut room = w.room().unwrap_or(0);
        let mut written = 0;
        if self.len > 0 && room > 0 {
            let frames = (self.len / ch).min(room);
            let n = w.write_all(&self.buf[..frames * ch], stop).unwrap_or(0);
            self.buf.copy_within(n * ch..self.len, 0);
            self.len -= n * ch;
            room -= n;
            written += n;
        }
        let mut rest = out;
        if self.len == 0 && room > 0 {
            let frames = (out.len() / ch).min(room);
            let n = w.write_all(&out[..frames * ch], stop).unwrap_or(0);
            rest = &out[n * ch..];
            written += n;
        }
        let keep = rest.len().min(self.buf.len() - self.len);
        self.buf[self.len..self.len + keep].copy_from_slice(&rest[..keep]);
        self.len += keep;
        (written, (rest.len() - keep) / ch)
    }

    /// Write what the device has room for of the carried frames, without
    /// waiting; the rest stays, in order. Frames written.
    pub fn flush<W: PcmSink>(
        &mut self,
        w: &mut W,
        channels: usize,
        stop: &dyn Fn() -> bool,
    ) -> usize {
        self.prime_write(w, &[], channels, stop).0
    }

    /// Before a block goes to a running device: the carried frames first.
    /// `(frames written from the carry, what next)`.
    pub fn write_ahead<W: PcmSink>(
        &mut self,
        w: &mut W,
        channels: usize,
        stop: &dyn Fn() -> bool,
    ) -> (usize, CarryNext) {
        if self.is_empty() {
            return (0, CarryNext::Block);
        }
        let n = self.flush(w, channels, stop);
        let next = if w.needs_restart() {
            CarryNext::Restart
        } else if self.is_empty() {
            CarryNext::Block
        } else {
            CarryNext::Wait
        };
        (n, next)
    }
}
