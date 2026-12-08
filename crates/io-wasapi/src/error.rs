//! Errors of `audivane-io-wasapi`, with the HRESULT classes the engine acts
//! on: a format refusal (the ladder moves on), another exclusive owner
//! (transient, like `EBUSY`), and a lost device (the ALSA `ENODEV` path).
//! Plain integers, so the classes are tested on every platform.

use thiserror::Error;

/// HRESULT values the backend tells apart.
pub mod hr {
    pub const E_INVALIDARG: i32 = 0x8007_0057_u32 as i32;
    pub const E_NOTFOUND: i32 = 0x8007_0490_u32 as i32;
    pub const AUDCLNT_E_DEVICE_INVALIDATED: i32 = 0x8889_0004_u32 as i32;
    pub const AUDCLNT_E_BUFFER_TOO_LARGE: i32 = 0x8889_0006_u32 as i32;
    pub const AUDCLNT_E_UNSUPPORTED_FORMAT: i32 = 0x8889_0008_u32 as i32;
    pub const AUDCLNT_E_DEVICE_IN_USE: i32 = 0x8889_000A_u32 as i32;
    pub const AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED: i32 = 0x8889_000E_u32 as i32;
    pub const AUDCLNT_E_ENDPOINT_CREATE_FAILED: i32 = 0x8889_000F_u32 as i32;
    pub const AUDCLNT_E_SERVICE_NOT_RUNNING: i32 = 0x8889_0010_u32 as i32;
    pub const AUDCLNT_E_BUFDURATION_PERIOD_NOT_EQUAL: i32 = 0x8889_0013_u32 as i32;
    pub const AUDCLNT_E_BUFFER_SIZE_ERROR: i32 = 0x8889_0016_u32 as i32;
    pub const AUDCLNT_E_CPUUSAGE_EXCEEDED: i32 = 0x8889_0017_u32 as i32;
    pub const AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED: i32 = 0x8889_0019_u32 as i32;
    pub const AUDCLNT_E_INVALID_DEVICE_PERIOD: i32 = 0x8889_0020_u32 as i32;
    pub const AUDCLNT_E_RESOURCES_INVALIDATED: i32 = 0x8889_0026_u32 as i32;

    /// The symbolic name of a known code.
    pub fn name(code: i32) -> Option<&'static str> {
        Some(match code {
            E_INVALIDARG => "E_INVALIDARG",
            E_NOTFOUND => "E_NOTFOUND",
            AUDCLNT_E_DEVICE_INVALIDATED => "AUDCLNT_E_DEVICE_INVALIDATED",
            AUDCLNT_E_BUFFER_TOO_LARGE => "AUDCLNT_E_BUFFER_TOO_LARGE",
            AUDCLNT_E_UNSUPPORTED_FORMAT => "AUDCLNT_E_UNSUPPORTED_FORMAT",
            AUDCLNT_E_DEVICE_IN_USE => "AUDCLNT_E_DEVICE_IN_USE",
            AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED => "AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED",
            AUDCLNT_E_ENDPOINT_CREATE_FAILED => "AUDCLNT_E_ENDPOINT_CREATE_FAILED",
            AUDCLNT_E_SERVICE_NOT_RUNNING => "AUDCLNT_E_SERVICE_NOT_RUNNING",
            AUDCLNT_E_BUFDURATION_PERIOD_NOT_EQUAL => "AUDCLNT_E_BUFDURATION_PERIOD_NOT_EQUAL",
            AUDCLNT_E_BUFFER_SIZE_ERROR => "AUDCLNT_E_BUFFER_SIZE_ERROR",
            AUDCLNT_E_CPUUSAGE_EXCEEDED => "AUDCLNT_E_CPUUSAGE_EXCEEDED",
            AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED => "AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED",
            AUDCLNT_E_INVALID_DEVICE_PERIOD => "AUDCLNT_E_INVALID_DEVICE_PERIOD",
            AUDCLNT_E_RESOURCES_INVALIDATED => "AUDCLNT_E_RESOURCES_INVALIDATED",
            _ => return None,
        })
    }
}

/// An HRESULT as text: `0x88890008 (AUDCLNT_E_UNSUPPORTED_FORMAT)`.
pub fn hr_text(code: i32) -> String {
    match hr::name(code) {
        Some(n) => format!("{:#010x} ({n})", code as u32),
        None => format!("{:#010x}", code as u32),
    }
}

#[derive(Debug, Error)]
pub enum WasapiError {
    /// A Windows call failed. Allocation-free to build (the render path
    /// returns it when the device goes away).
    #[error("{op} failed: {}", hr_text(*.hr))]
    Os { op: &'static str, hr: i32 },

    /// The device refused a format or rate for good. `rejected` names what
    /// was asked for; `supported` what the device takes.
    #[error("device '{device}' does not support {rejected} (device supports {supported})")]
    Unsupported {
        device: String,
        rejected: String,
        supported: String,
    },

    /// No active render endpoint with this id or name.
    #[error("no active audio output '{0}'")]
    NotFound(String),

    /// Two active endpoints share the name, so it does not pick one.
    #[error("audio output name '{0}' is ambiguous; use the endpoint id")]
    Ambiguous(String),

    /// A write of the wrong size: exclusive event-driven mode fills the
    /// whole buffer each period.
    #[error("write of {len} samples; one period is {expected}")]
    InvalidSampleLength { len: usize, expected: usize },

    /// A wait on the stream event failed (not a timeout).
    #[error("waiting for the audio device failed")]
    WaitFailed,

    /// The stream event stopped firing for `ms` milliseconds while the
    /// device still answered: the audio service or driver lost the stream
    /// without saying so. Close and reopen, as for a lost device.
    #[error("the audio device stopped asking for data ({ms} ms without an event)")]
    EventDrought { ms: u64 },

    /// The calling thread is in a single-threaded apartment. Streams live
    /// in the multithreaded apartment; open them from a thread that is not
    /// an STA (a worker thread, not a UI thread).
    #[error("the calling thread is in a single-threaded COM apartment")]
    NotMta,
}

pub type Result<T> = std::result::Result<T, WasapiError>;

impl From<audivane_io_core::output_plan::Unsupported> for WasapiError {
    fn from(e: audivane_io_core::output_plan::Unsupported) -> Self {
        Self::Unsupported {
            device: e.device,
            rejected: e.rejected,
            supported: e.supported,
        }
    }
}

impl WasapiError {
    pub fn os(op: &'static str, hr: i32) -> Self {
        Self::Os { op, hr }
    }

    pub fn code(&self) -> Option<i32> {
        match self {
            Self::Os { hr, .. } => Some(*hr),
            _ => None,
        }
    }

    /// Refused for good: an unsupported format or rate. A ladder records
    /// it as refused and moves on; anything else is one a later attempt
    /// may get past.
    pub fn is_capability(&self) -> bool {
        matches!(self, Self::Unsupported { .. })
    }

    /// The device is gone or must be reopened: unplugged, disabled, its
    /// driver restarted, (`RESOURCES_INVALIDATED`) its stream torn down
    /// under us, or its events stopped ([`Self::EventDrought`]). The engine
    /// treats it like ALSA `ENODEV`: "Waiting for the device".
    pub fn is_device_lost(&self) -> bool {
        matches!(
            self.code(),
            Some(
                hr::AUDCLNT_E_DEVICE_INVALIDATED
                    | hr::AUDCLNT_E_RESOURCES_INVALIDATED
                    | hr::AUDCLNT_E_SERVICE_NOT_RUNNING
                    | hr::E_NOTFOUND
            )
        ) || matches!(self, Self::NotFound(_) | Self::EventDrought { .. })
    }

    /// Another application holds the device in exclusive mode (transient,
    /// like `EBUSY`).
    pub fn is_in_use(&self) -> bool {
        self.code() == Some(hr::AUDCLNT_E_DEVICE_IN_USE)
    }

    /// The user turned off "Allow applications to take exclusive control"
    /// for the device.
    pub fn is_exclusive_disallowed(&self) -> bool {
        self.code() == Some(hr::AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_format_refusal_is_a_capability_error() {
        let refused = WasapiError::Unsupported {
            device: "x".into(),
            rejected: "rate 352800 Hz".into(),
            supported: "44100-192000 Hz".into(),
        };
        assert!(refused.is_capability());
        for code in [
            hr::AUDCLNT_E_DEVICE_IN_USE,
            hr::AUDCLNT_E_DEVICE_INVALIDATED,
            hr::AUDCLNT_E_CPUUSAGE_EXCEEDED,
            hr::E_INVALIDARG,
        ] {
            assert!(!WasapiError::os("Initialize", code).is_capability());
        }
    }

    #[test]
    fn lost_and_busy_devices_are_told_apart() {
        let lost = WasapiError::os("GetBuffer", hr::AUDCLNT_E_DEVICE_INVALIDATED);
        assert!(lost.is_device_lost() && !lost.is_in_use());
        let torn = WasapiError::os("GetPosition", hr::AUDCLNT_E_RESOURCES_INVALIDATED);
        assert!(torn.is_device_lost());
        let busy = WasapiError::os("Initialize", hr::AUDCLNT_E_DEVICE_IN_USE);
        assert!(busy.is_in_use() && !busy.is_device_lost());
        assert!(WasapiError::NotFound("x".into()).is_device_lost());
        assert!(WasapiError::EventDrought { ms: 2000 }.is_device_lost());
    }

    #[test]
    fn codes_print_with_their_names() {
        assert_eq!(
            hr_text(hr::AUDCLNT_E_UNSUPPORTED_FORMAT),
            "0x88890008 (AUDCLNT_E_UNSUPPORTED_FORMAT)"
        );
        assert_eq!(hr_text(0x8000_4005_u32 as i32), "0x80004005");
        assert_eq!(
            WasapiError::os("Initialize", hr::AUDCLNT_E_DEVICE_IN_USE).to_string(),
            "Initialize failed: 0x8889000a (AUDCLNT_E_DEVICE_IN_USE)"
        );
    }
}
