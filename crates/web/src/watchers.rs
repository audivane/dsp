//! Admin socket watchers: local clients told when the device list changes.
//!
//! Each watcher has a queue of one pending notice. A notice for a watcher
//! that has one pending already is folded into it (the client reloads the
//! whole list either way), so notifying never blocks and never piles up,
//! however slow the client reads.

use std::sync::Mutex;
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};

/// At most this many watchers at once.
pub const MAX_WATCHERS: usize = 8;

#[derive(Default)]
pub struct Watchers {
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    next: u64,
    list: Vec<(u64, SyncSender<()>)>,
}

impl Watchers {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A new watcher's id and notices, or `None` at [`MAX_WATCHERS`].
    pub fn add(&self) -> Option<(u64, Receiver<()>)> {
        let mut w = self.lock();
        if w.list.len() >= MAX_WATCHERS {
            return None;
        }
        w.next += 1;
        let id = w.next;
        let (tx, rx) = sync_channel(1);
        w.list.push((id, tx));
        Some((id, rx))
    }

    /// Forget a watcher; its receiver then sees the channel closed.
    pub fn remove(&self, id: u64) {
        self.lock().list.retain(|(i, _)| *i != id);
    }

    pub fn count(&self) -> usize {
        self.lock().list.len()
    }

    /// Tell every watcher, dropping the ones whose receiver is gone.
    pub fn notify(&self) {
        self.lock()
            .list
            .retain(|(_, tx)| !matches!(tx.try_send(()), Err(TrySendError::Disconnected(()))));
    }
}
