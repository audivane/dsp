//! What the status reports about the Audivane driver
//! ([`WindowsDriverState`]). Setup records a completed driver install in
//! `HKLM\SOFTWARE\Audivane\DriverSetup`; a limited install has no record.

use audivane_protocol::ipc::WindowsDriverState;

/// Shown when a test-signed driver stops loading because Test Mode is off.
pub(crate) const TEST_MODE_OFF: &str = "Windows Test Mode is off, so the Audivane test driver \
     does not load. Turn Test Mode on and restart Windows, or run setup again to switch to the \
     limited version.";
pub(crate) const NOT_STARTED: &str =
    "Windows did not start the Audivane driver. Restart Windows or run setup again.";

/// The facts behind one report, read on the endpoint worker.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct DriverFacts {
    /// The engine owns the control device.
    pub attached: bool,
    /// Opening the control device failed because it does not exist.
    pub device_absent: bool,
    /// Setup waits for a restart (`State` is `pending`).
    pub pending: bool,
    /// Setup completed a driver install (`Owner` is recorded).
    pub recorded: bool,
    /// The recorded driver is test-signed (`SigningMode` is not `release`).
    pub test_signed: bool,
    /// Windows Test Mode, when it could be read.
    pub test_mode: Option<bool>,
}

pub(crate) fn classify(facts: DriverFacts) -> WindowsDriverState {
    if facts.pending {
        WindowsDriverState::Pending
    } else if facts.attached || !facts.device_absent {
        // A running driver that another client holds, or a version
        // mismatch, is still installed; `last_error` says why.
        WindowsDriverState::Installed
    } else if !facts.recorded {
        WindowsDriverState::NotInstalled
    } else {
        let reason = if facts.test_signed && facts.test_mode == Some(false) {
            TEST_MODE_OFF
        } else {
            NOT_STARTED
        };
        WindowsDriverState::NotLoaded {
            reason: reason.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn absent() -> DriverFacts {
        DriverFacts {
            device_absent: true,
            ..Default::default()
        }
    }

    #[test]
    fn limited_install_reads_not_installed() {
        assert_eq!(classify(absent()), WindowsDriverState::NotInstalled);
    }

    #[test]
    fn recorded_test_driver_without_test_mode_says_why() {
        let facts = DriverFacts {
            recorded: true,
            test_signed: true,
            test_mode: Some(false),
            ..absent()
        };
        assert_eq!(
            classify(facts),
            WindowsDriverState::NotLoaded {
                reason: TEST_MODE_OFF.into()
            }
        );
        // A release driver does not need Test Mode.
        let release = DriverFacts {
            test_signed: false,
            ..facts
        };
        assert_eq!(
            classify(release),
            WindowsDriverState::NotLoaded {
                reason: NOT_STARTED.into()
            }
        );
    }

    #[test]
    fn pending_wins_and_a_present_device_is_installed() {
        let pending = DriverFacts {
            attached: true,
            pending: true,
            ..absent()
        };
        assert_eq!(classify(pending), WindowsDriverState::Pending);
        // Busy or another contract version: present, not attached.
        let busy = DriverFacts::default();
        assert_eq!(classify(busy), WindowsDriverState::Installed);
        let attached = DriverFacts {
            attached: true,
            ..absent()
        };
        assert_eq!(classify(attached), WindowsDriverState::Installed);
    }
}
