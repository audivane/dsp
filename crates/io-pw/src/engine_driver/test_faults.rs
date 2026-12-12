//! Fault configuration read once at driver startup in opted-in rig builds.

use audivane_protocol::RateRatio;
use std::path::PathBuf;
use std::time::Duration;

pub(super) const UNPLUGGED_MSG: &str = "No such device (AUDIVANE_TEST_UNPLUG)";

#[derive(Default)]
pub(super) struct TestFaults {
    unplug_file: Option<PathBuf>,
    stall: Option<(Duration, u64)>,
}

#[derive(Clone, Copy)]
pub(super) struct TestStall {
    pub(super) duration: Duration,
    pub(super) after_frames_out: u64,
}

impl TestFaults {
    pub(super) fn from_env() -> Self {
        let unplug_file = std::env::var_os("AUDIVANE_TEST_UNPLUG")
            .filter(|path| !path.is_empty())
            .map(PathBuf::from);
        let stall = std::env::var("AUDIVANE_TEST_STALL_MS")
            .ok()
            .and_then(|ms| ms.parse::<u64>().ok())
            .filter(|&ms| ms != 0)
            .map(|ms| {
                let after_ms = std::env::var("AUDIVANE_TEST_STALL_AFTER_MS")
                    .ok()
                    .and_then(|value| value.parse().ok())
                    .unwrap_or(1000);
                (Duration::from_millis(ms), after_ms)
            });
        Self { unplug_file, stall }
    }

    pub(super) fn unplugged(&self) -> bool {
        self.unplug_file
            .as_ref()
            .and_then(|path| std::fs::read(path).ok())
            .is_some_and(|bytes| bytes.first() == Some(&b'1'))
    }

    pub(super) fn stall_at_rate(&self, rate: u32, ratio: RateRatio) -> Option<TestStall> {
        let (duration, after_ms) = self.stall?;
        let out_rate = u64::from(ratio.output_rate(rate).unwrap_or(rate));
        Some(TestStall {
            duration,
            after_frames_out: (out_rate * after_ms) / 1000,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unplug_marker_can_change_after_startup() {
        let path = std::env::temp_dir().join(format!("audivane-unplug-{}", std::process::id()));
        let faults = TestFaults {
            unplug_file: Some(path.clone()),
            ..TestFaults::default()
        };

        std::fs::write(&path, b"1\n").unwrap();
        assert!(faults.unplugged());
        std::fs::write(&path, b"0\n").unwrap();
        assert!(!faults.unplugged());
        std::fs::remove_file(&path).unwrap();
        assert!(!faults.unplugged());
    }

    #[test]
    fn stall_threshold_uses_output_frames() {
        let faults = TestFaults {
            stall: Some((Duration::from_millis(200), 1250)),
            ..TestFaults::default()
        };
        let stall = faults.stall_at_rate(48_000, RateRatio::integer(4)).unwrap();
        assert_eq!(stall.duration, Duration::from_millis(200));
        assert_eq!(stall.after_frames_out, 240_000);
    }
}
