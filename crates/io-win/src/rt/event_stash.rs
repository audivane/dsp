use super::{CmdEvent, RtEvent};
use audivane_io_core::event_stash::BoundedEventStash;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

pub(super) struct RtEventStash<E> {
    stash: BoundedEventStash<RtEvent<E>, 4>,
    dropped: Arc<AtomicU64>,
}

impl<E> Default for RtEventStash<E> {
    fn default() -> Self {
        Self::with_counter(Arc::default())
    }
}

impl<E> RtEventStash<E> {
    pub(super) fn with_counter(dropped: Arc<AtomicU64>) -> Self {
        Self {
            stash: BoundedEventStash::default(),
            dropped,
        }
    }

    pub(super) fn flush(
        &mut self,
        tx: &mut rtrb::Producer<RtEvent<E>>,
        ctrl_event: &impl CmdEvent,
    ) {
        if self.stash.flush(tx) {
            ctrl_event.set();
        }
    }

    pub(super) fn send(
        &mut self,
        event: RtEvent<E>,
        tx: &mut rtrb::Producer<RtEvent<E>>,
        ctrl_event: &impl CmdEvent,
    ) {
        self.flush(tx, ctrl_event);
        let result = self.stash.try_push(event, tx);
        ctrl_event.set();
        // Even on overflow, signal before dropping the rejected event.
        if let Err(event) = result {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            drop(event);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rt::vs_tests::allocations;
    use std::cell::Cell;
    use std::sync::atomic::Ordering::Relaxed;

    #[derive(Default)]
    struct WakeCounter(AtomicU64);

    impl CmdEvent for WakeCounter {
        fn set(&self) {
            self.0.fetch_add(1, Relaxed);
        }

        fn wait(&self, _: u32) -> bool {
            panic!("the audio thread must only signal this event");
        }
    }

    struct ObserveDrop<'a> {
        wakes: &'a WakeCounter,
        wakes_at_drop: &'a Cell<Option<u64>>,
    }

    impl Drop for ObserveDrop<'_> {
        fn drop(&mut self) {
            self.wakes_at_drop.set(Some(self.wakes.0.load(Relaxed)));
        }
    }

    #[test]
    fn saturated_events_keep_fifo_and_wake_before_dropping_overflow_without_allocating() {
        let wakes = WakeCounter::default();
        let wakes_at_drop = Cell::new(None);
        let dropped = Arc::new(AtomicU64::new(0));
        let (mut tx, mut rx) = rtrb::RingBuffer::new(2);
        let mut stash = RtEventStash::with_counter(Arc::clone(&dropped));
        let overflow = RtEvent::Opened {
            id: 99,
            result: Err(ObserveDrop {
                wakes: &wakes,
                wakes_at_drop: &wakes_at_drop,
            }),
        };

        let count = allocations(|| {
            for id in 0..6 {
                stash.send(RtEvent::Closed { id }, &mut tx, &wakes);
            }
            assert_eq!(wakes.0.load(Relaxed), 6);
            stash.send(overflow, &mut tx, &wakes);
            assert_eq!(wakes_at_drop.get(), Some(7));
            assert_eq!(dropped.load(Relaxed), 1);

            assert!(matches!(rx.pop().unwrap(), RtEvent::Closed { id: 0 }));
            // Sending flushes one event into the open slot and adds the
            // new event to the end of the remaining backlog.
            stash.send(RtEvent::Closed { id: 6 }, &mut tx, &wakes);
            assert_eq!(wakes.0.load(Relaxed), 9);
            assert_eq!(dropped.load(Relaxed), 1);
            for expected in 1..7 {
                assert!(matches!(rx.pop().unwrap(), RtEvent::Closed { id } if id == expected));
                stash.flush(&mut tx, &wakes);
            }
            assert!(rx.is_empty());
            assert_eq!(wakes.0.load(Relaxed), 13);
        });
        assert_eq!(count, 0);
    }
}
