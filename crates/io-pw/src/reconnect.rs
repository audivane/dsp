//! Common connection-loss detection and retry timing for PipeWire clients.

use std::time::{Duration, Instant};

pub fn is_connection_loss(id: u32, result: i32) -> bool {
    id == pipewire::core::PW_ID_CORE
        && [-libc::EPIPE, -libc::ECONNRESET, -libc::ENOTCONN].contains(&result)
}

const INITIAL: Duration = Duration::from_millis(250);
const MAX: Duration = Duration::from_secs(5);

pub struct RetryBackoff {
    next: Instant,
    delay: Duration,
}

impl RetryBackoff {
    pub fn new(now: Instant) -> Self {
        Self {
            next: now + INITIAL,
            delay: INITIAL,
        }
    }

    pub fn remaining(&self, now: Instant) -> Duration {
        self.next.saturating_duration_since(now)
    }

    pub fn failed(&mut self, now: Instant) {
        self.delay = (self.delay * 2).min(MAX);
        self.next = now + self.delay;
    }
}
