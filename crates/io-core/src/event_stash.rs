//! Bounded storage for events that do not fit in the audio thread's ring.

/// An inline FIFO for an RT producer. The caller owns waking the consumer
/// and handling events rejected when both the ring and stash are full.
pub struct BoundedEventStash<T, const N: usize> {
    // The pending events occupy the prefix of slots, oldest first.
    slots: [Option<T>; N],
    len: usize,
}

impl<T, const N: usize> Default for BoundedEventStash<T, N> {
    fn default() -> Self {
        Self {
            slots: std::array::from_fn(|_| None),
            len: 0,
        }
    }
}

impl<T, const N: usize> BoundedEventStash<T, N> {
    /// Move pending events to the ring in order. Return whether any moved.
    pub fn flush(&mut self, tx: &mut rtrb::Producer<T>) -> bool {
        let mut moved = 0;
        for slot in &mut self.slots[..self.len] {
            let Some(event) = slot.take() else { break };
            match tx.push(event) {
                Ok(()) => moved += 1,
                Err(rtrb::PushError::Full(event)) => {
                    *slot = Some(event);
                    break;
                }
            }
        }
        if moved == 0 {
            return false;
        }
        self.len -= moved;
        for dst in 0..self.len {
            self.slots[dst] = self.slots[dst + moved].take();
        }
        true
    }

    /// Push to the ring if it has room and there is no backlog. Otherwise,
    /// append to the stash or return the original event if the stash is full.
    /// Callers can flush and signal that progress before this push.
    pub fn try_push(&mut self, event: T, tx: &mut rtrb::Producer<T>) -> Result<(), T> {
        let event = if self.len == 0 {
            match tx.push(event) {
                Ok(()) => return Ok(()),
                Err(rtrb::PushError::Full(event)) => event,
            }
        } else {
            event
        };
        if self.len == N {
            return Err(event);
        }
        self.slots[self.len] = Some(event);
        self.len += 1;
        Ok(())
    }
}
