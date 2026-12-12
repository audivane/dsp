use super::{EventFd, RtEvent};
use audivane_io_core::event_stash::BoundedEventStash;

#[derive(Default)]
pub(super) struct RtEventStash(BoundedEventStash<RtEvent, 16>);

impl RtEventStash {
    pub(super) fn flush(&mut self, tx: &mut rtrb::Producer<RtEvent>, notify_efd: &EventFd) {
        if self.0.flush(tx) {
            notify_efd.signal();
        }
    }

    #[allow(
        clippy::result_large_err,
        reason = "Return the original event without allocating on the audio thread"
    )]
    pub(super) fn push_or_stash(
        &mut self,
        event: RtEvent,
        tx: &mut rtrb::Producer<RtEvent>,
        notify_efd: &EventFd,
    ) -> Result<(), RtEvent> {
        self.flush(tx, notify_efd);
        self.0.try_push(event, tx)?;
        notify_efd.signal();
        Ok(())
    }
}

#[cfg(test)]
#[path = "../../../../../test-support/no_alloc.rs"]
mod no_alloc;

#[cfg(test)]
mod tests {
    use super::*;
    use audivane_protocol::ipc::SinkChoice;

    #[global_allocator]
    static ALLOCATOR: no_alloc::Counting = no_alloc::Counting::new(None);

    fn take_wakes(notify: &EventFd) -> u64 {
        let mut count = 0u64;
        // Safety: count is a writable u64 and the event fd is non-blocking.
        let n = unsafe {
            libc::read(
                notify.as_raw_fd(),
                (&mut count as *mut u64).cast(),
                size_of::<u64>(),
            )
        };
        if n == -1 {
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::EAGAIN)
            );
            return 0;
        }
        assert_eq!(n as usize, size_of::<u64>());
        count
    }

    #[test]
    fn saturated_reopen_and_release_events_keep_fifo_and_ownership_without_allocating() {
        let notify = EventFd::new().unwrap();
        let (mut tx, mut rx) = rtrb::RingBuffer::new(2);
        let mut stash = RtEventStash::default();
        let mut outgoing = (0_u16..19)
            .map(|fd| {
                let old_fds = vec![libc::pollfd {
                    fd: i32::from(fd),
                    events: 0,
                    revents: 0,
                }];
                if fd.is_multiple_of(2) {
                    RtEvent::ReleasedIdle {
                        old_alsa: None,
                        old_fds,
                    }
                } else {
                    RtEvent::NeedReopen {
                        target_rate: 48_000,
                        target_quantum: 480,
                        target_sink: SinkChoice::Dsp,
                        old_alsa: None,
                        old_fds,
                        device_failed: false,
                    }
                }
            })
            .collect::<Vec<_>>();
        let mut received = Vec::with_capacity(outgoing.len());
        let overflow = outgoing.pop().unwrap();

        no_alloc::arm();
        for event in outgoing.drain(..) {
            assert!(stash.push_or_stash(event, &mut tx, &notify).is_ok());
        }
        assert_eq!(take_wakes(&notify), 18);
        let Err(overflow) = stash.push_or_stash(overflow, &mut tx, &notify) else {
            panic!("a full ring and 16 pending events must return the overflow");
        };
        assert_eq!(take_wakes(&notify), 0);

        // Free one ring slot. Sending the returned event first flushes one
        // older event and wakes again when the returned event takes its slot.
        received.push(rx.pop().unwrap());
        assert!(stash.push_or_stash(overflow, &mut tx, &notify).is_ok());
        assert_eq!(take_wakes(&notify), 2);
        while let Ok(event) = rx.pop() {
            received.push(event);
            stash.flush(&mut tx, &notify);
        }
        assert_eq!(take_wakes(&notify), 16);
        assert_eq!(no_alloc::disarm(), 0);

        assert_eq!(received.len(), 19);
        for (fd, event) in received.into_iter().enumerate() {
            let old_fds = match (event, fd.is_multiple_of(2)) {
                (RtEvent::ReleasedIdle { old_fds, .. }, true)
                | (RtEvent::NeedReopen { old_fds, .. }, false) => old_fds,
                _ => panic!("unexpected event at {fd}"),
            };
            assert_eq!(old_fds[0].fd as usize, fd);
        }
    }
}
