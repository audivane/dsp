//! The lock-free handover of a job to one device's thread.

use super::job::MeasureJob;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicPtr, Ordering};

/// What a slot carries: the job and this thread's device in it.
pub(super) type Posted = Option<(Arc<MeasureJob>, usize)>;

/// Boxes an audio thread can hand back before the control side frees them.
const OUTBOX: usize = 4;

/// The handover of a job to one device's thread, lock-free: the control
/// side swaps a box into `inbox`; the audio thread swaps it out and parks
/// the box it held in a free `outbox` entry, which the control side frees.
#[derive(Debug, Default)]
pub struct MeasureSlot {
    inbox: AtomicPtr<Posted>,
    outbox: [AtomicPtr<Posted>; OUTBOX],
}

/// The device index for a thread that plays no route (the master still
/// mutes and arms).
pub const NO_DEVICE: usize = usize::MAX;

/// Free a box the audio thread no longer sees.
pub(super) fn free(p: *mut Posted) {
    if !p.is_null() {
        // SAFETY: every pointer here came from `Box::into_raw` in `post`,
        // and was taken out of the slot by this one owner.
        drop(unsafe { Box::from_raw(p) });
    }
}

/// The posted job behind `p`. The reference lives as long as the owner
/// keeps `p` (the audio thread, until it takes the next box).
pub(super) fn posted<'a>(p: *mut Posted) -> Option<(&'a MeasureJob, usize)> {
    // SAFETY: `p` is null or a box this thread owns (see `MeasureSlot`).
    unsafe { p.as_ref() }
        .and_then(Option::as_ref)
        .map(|(j, i)| (&**j, *i))
}

impl MeasureSlot {
    /// Control side: hand `job` (and this thread's device in it) over, or
    /// take it back (`None`). Frees what the audio thread handed back.
    pub fn post(&self, job: Posted) {
        let new = Box::into_raw(Box::new(job));
        // A box the audio thread never took is still ours.
        free(self.inbox.swap(new, Ordering::AcqRel));
        self.reclaim();
    }

    /// Control side: free the boxes the audio thread handed back (and with
    /// them its references to their jobs).
    pub fn reclaim(&self) {
        for o in &self.outbox {
            free(o.swap(ptr::null_mut(), Ordering::AcqRel));
        }
    }

    /// Audio thread: take a newly posted box into `cur`, handing the old one
    /// back. Never blocks or frees: with no free outbox entry it waits for
    /// the control side's next `reclaim`.
    pub(super) fn take(&self, cur: &mut *mut Posted) -> bool {
        if self.inbox.load(Ordering::Acquire).is_null() {
            return false;
        }
        let back = if cur.is_null() {
            None
        } else {
            // Only this thread stores into an empty outbox entry.
            match self
                .outbox
                .iter()
                .find(|o| o.load(Ordering::Acquire).is_null())
            {
                Some(o) => Some(o),
                None => return false,
            }
        };
        let new = self.inbox.swap(ptr::null_mut(), Ordering::AcqRel);
        if new.is_null() {
            return false;
        }
        if let Some(o) = back {
            o.store(*cur, Ordering::Release);
        }
        *cur = new;
        true
    }
}

impl Drop for MeasureSlot {
    fn drop(&mut self) {
        free(*self.inbox.get_mut());
        for o in &mut self.outbox {
            free(*o.get_mut());
        }
    }
}
