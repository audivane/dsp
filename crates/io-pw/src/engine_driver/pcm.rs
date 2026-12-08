//! PCM sink plumbing on the driver side: xrun accounting, the carry
//! write on the running device. The planner, the carry and the sink trait
//! live in `audivane_io_core`.

use super::*;
use std::sync::atomic::Ordering;

/// [`OutCarry::write_ahead`] on the running device, counting the carried
/// frames written (in `frames_out` and on their own).
pub(crate) fn write_carry_ahead<W: PcmSink>(
    carry: &mut OutCarry,
    w: &mut W,
    channels: usize,
    shared: &SharedEngineState,
    pipewire_generation: u64,
) -> CarryNext {
    if shared.pipewire_generation_lost(pipewire_generation) {
        return CarryNext::Wait;
    }
    let stop = || {
        shared.stop.load(Ordering::Acquire)
            || shared.release_requested.load(Ordering::Acquire)
            || shared.pipewire_generation_lost(pipewire_generation)
    };
    let (n, next) = carry.write_ahead(w, channels, &stop);
    if n > 0 {
        shared.frames_out.fetch_add(n as u64, Ordering::Relaxed);
        shared
            .carry_frames_out
            .fetch_add(n as u64, Ordering::Relaxed);
    }
    next
}

/// Count the open handle's xruns (`now`, [`audivane_io_alsa::AlsaOutput::xruns`], which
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
/// thread (`total`, [`audivane_io_alsa::alsa_lib_errors`]) since the last call. Returns how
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

#[cfg(test)]
mod tests {
    use super::*;

    struct CarrySink<'a> {
        shared: &'a SharedEngineState,
        room: usize,
        disconnect_on_room: bool,
        writes: usize,
    }

    impl PcmSink for CarrySink<'_> {
        fn room(&mut self) -> Option<usize> {
            if self.disconnect_on_room {
                self.shared.pipewire_loss.store(1, Ordering::Release);
            }
            Some(self.room)
        }

        fn write_all(&mut self, samples: &[i32], stop: &dyn Fn() -> bool) -> Option<usize> {
            if stop() {
                return None;
            }
            self.writes += 1;
            Some(samples.len())
        }

        fn write_silence(&mut self, _: usize) -> Option<usize> {
            unreachable!()
        }

        fn needs_restart(&self) -> bool {
            false
        }
    }

    #[test]
    fn carry_never_writes_after_its_pipewire_generation_is_lost() {
        let shared = SharedEngineState::new(&EngineDriverConfig::default());
        let mut sink = CarrySink {
            shared: &shared,
            room: 0,
            disconnect_on_room: false,
            writes: 0,
        };
        let mut carry = OutCarry::with_capacity(1);
        assert_eq!(carry.prime_write(&mut sink, &[42], 1, &|| false), (0, 0));

        sink.room = 1;
        sink.disconnect_on_room = true;
        assert_eq!(
            write_carry_ahead(&mut carry, &mut sink, 1, &shared, 0),
            CarryNext::Wait
        );
        assert_eq!(sink.writes, 0, "loss between querying room and writing");
        sink.disconnect_on_room = false;
        assert_eq!(
            write_carry_ahead(&mut carry, &mut sink, 1, &shared, 0),
            CarryNext::Wait
        );
        assert_eq!(sink.writes, 0, "the old generation stays silent");
    }
}
