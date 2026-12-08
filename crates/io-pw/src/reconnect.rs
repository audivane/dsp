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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_core_transport_errors_mean_connection_loss() {
        assert!(is_connection_loss(pipewire::core::PW_ID_CORE, -libc::EPIPE));
        assert!(!is_connection_loss(42, -libc::EPIPE));
        assert!(!is_connection_loss(
            pipewire::core::PW_ID_CORE,
            -libc::EINVAL
        ));
    }

    #[test]
    fn retries_back_off_to_a_five_second_limit() {
        let now = Instant::now();
        let mut backoff = RetryBackoff::new(now);
        for ms in [250, 500, 1000, 2000, 4000, 5000, 5000] {
            assert_eq!(backoff.remaining(now), Duration::from_millis(ms));
            backoff.failed(now);
        }
    }
}
