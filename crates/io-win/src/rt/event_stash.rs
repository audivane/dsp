use super::{CmdEvent, RtEvent};
use audivane_io_core::event_stash::BoundedEventStash;

pub(super) struct RtEventStash<E>(BoundedEventStash<RtEvent<E>, 4>);

impl<E> Default for RtEventStash<E> {
    fn default() -> Self {
        Self(BoundedEventStash::default())
    }
}

impl<E> RtEventStash<E> {
    pub(super) fn flush(
        &mut self,
        tx: &mut rtrb::Producer<RtEvent<E>>,
        ctrl_event: &impl CmdEvent,
    ) {
        if self.0.flush(tx) {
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
        let result = self.0.try_push(event, tx);
        ctrl_event.set();
        // Even on overflow, signal before dropping the rejected event.
        drop(result);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rt::vs_tests::allocations;
    use std::cell::Cell;
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

    #[derive(Default)]
    struct WakeCounter(AtomicUsize);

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
        wakes_at_drop: &'a Cell<Option<usize>>,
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
        let (mut tx, mut rx) = rtrb::RingBuffer::new(2);
        let mut stash = RtEventStash::default();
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

            assert!(matches!(rx.pop().unwrap(), RtEvent::Closed { id: 0 }));
            // Sending flushes one event into the open slot and adds the
            // new event to the end of the remaining backlog.
            stash.send(RtEvent::Closed { id: 6 }, &mut tx, &wakes);
            assert_eq!(wakes.0.load(Relaxed), 9);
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
