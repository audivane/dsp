//! Mirror of `windows/driver/include/audivane_ioctl.h`. Keep the two in
//! step: the asserts below check the same sizes and offsets as the C++
//! `static_assert`s.

use std::mem::{offset_of, size_of};

pub const CONTRACT_VERSION: u32 = 4;
pub const MAX_PERIOD_US: u32 = 1_000_000;

/// `\\.\AudivaneDsp`
pub const CONTROL_USER_PATH: &str = r"\\.\AudivaneDsp";

pub const DEVICE_TYPE: u32 = 0x8A56;
const METHOD_BUFFERED: u32 = 0;
const METHOD_OUT_DIRECT: u32 = 2;
const FILE_READ_DATA: u32 = 0x0001;
const FILE_WRITE_DATA: u32 = 0x0002;

const fn ctl_code(device_type: u32, function: u32, method: u32, access: u32) -> u32 {
    (device_type << 16) | (access << 14) | (function << 2) | method
}

pub const IOCTL_ATTACH: u32 = ctl_code(
    DEVICE_TYPE,
    0x801,
    METHOD_BUFFERED,
    FILE_READ_DATA | FILE_WRITE_DATA,
);
pub const IOCTL_GET_STATE: u32 = ctl_code(
    DEVICE_TYPE,
    0x802,
    METHOD_BUFFERED,
    FILE_READ_DATA | FILE_WRITE_DATA,
);

pub const IOCTL_SET_CLOCK: u32 = ctl_code(
    DEVICE_TYPE,
    0x803,
    METHOD_BUFFERED,
    FILE_READ_DATA | FILE_WRITE_DATA,
);
pub const IOCTL_EXCHANGE: u32 = ctl_code(
    DEVICE_TYPE,
    0x804,
    METHOD_OUT_DIRECT,
    FILE_READ_DATA | FILE_WRITE_DATA,
);

pub const MAX_ENDPOINTS: usize = 2;
pub const ENDPOINT_NAMES: [&str; MAX_ENDPOINTS] = ["Audivane DSP", "Audivane Direct"];
/// The endpoints' KS filter reference strings (the circuit names, lower case).
pub const ENDPOINT_REFERENCES: [&str; MAX_ENDPOINTS] = ["audivanedsp", "audivanedirect"];

pub const STREAM_NONE: u32 = 0;
pub const STREAM_STOP: u32 = 1;
pub const STREAM_PAUSE: u32 = 2;
pub const STREAM_RUN: u32 = 3;

pub const CLOCK_FREE_RUN: u32 = 0;
pub const CLOCK_DAEMON_PACED: u32 = 1;

pub const DEFAULT_TARGET_US: u32 = 20_000;
pub const MAX_TARGET_US: u32 = 500_000;

pub const EXCHANGE_KEEP: u32 = 0x1;

pub const EP_STREAM: u32 = 0x01;
pub const EP_RUNNING: u32 = 0x02;
pub const EP_PACED: u32 = 0x04;
pub const EP_PRIMING: u32 = 0x08;
pub const EP_STALE: u32 = 0x10;
pub const EP_UNDERRUN: u32 = 0x20;
pub const EP_WATCHDOG: u32 = 0x40;
pub const EP_EOS: u32 = 0x80;
pub const EP_DRAINING: u32 = 0x100;
pub const EP_HELD: u32 = 0x200;

pub const SAMPLE_UNKNOWN: u16 = 0;
pub const SAMPLE_PCM: u16 = 1;
pub const SAMPLE_FLOAT: u16 = 3;

pub const STATE_ATTACHED: u32 = 0x1;
pub const STATE_READY: u32 = 0x2;

/// Driver behaviour rather than layout: after the owner detaches, the jack
/// stays present this long (silent free-run) before it reports unplugged.
pub const GRACE_MS: u32 = 5000;

/// KSSTREAM_HEADER_OPTIONSF_ENDOFSTREAM, as seen in `last_render_flags`.
pub const RENDER_FLAG_EOS: u32 = 0x200;

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct Header {
    pub size: u32,
    pub version: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct AttachIn {
    pub size: u32,
    pub version: u32,
    pub state_event: u64,
    pub ready_event: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct AttachOut {
    pub size: u32,
    pub version: u32,
    pub endpoint_count: u32,
    pub reserved: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Format {
    pub sample_rate: u32,
    pub channels: u16,
    pub sample_type: u16,
    pub container_bits: u16,
    pub valid_bits: u16,
    pub block_align: u16,
    pub reserved: u16,
    pub channel_mask: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct EndpointState {
    pub generation: u32,
    pub stream_state: u32,
    pub clock_mode: u32,
    pub jack_present: u32,
    pub opener_pid: u32,
    pub packet_count: u32,
    pub packet_size: u32,
    pub volume_level: i32,
    pub mute: u32,
    pub last_render_flags: u32,
    pub format: Format,
    /// Failed ACX completion notifications for this stream. Earlier v4 drivers return zero.
    pub notify_failures: u32,
    pub packets_completed: u64,
    pub render_packet_calls: u64,
    pub render_packet_late: u64,
    pub render_packet_ahead: u64,
    pub eos_count: u64,
    pub timer_glitches: u64,
    pub position_frames: u64,
    pub flags: u32,
    pub target_frames: u32,
    pub fifo_frames: u32,
    pub fifo_capacity: u32,
    pub frames_consumed: u64,
    pub exchanges: u64,
    pub underruns: u64,
    pub late_packets: u64,
    pub watchdog_trips: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct State {
    pub size: u32,
    pub version: u32,
    pub sequence: u32,
    pub flags: u32,
    pub endpoint_count: u32,
    pub reserved: u32,
    pub endpoints: [EndpointState; MAX_ENDPOINTS],
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct Clock {
    pub mode: u32,
    pub target_us: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct SetClockIn {
    pub size: u32,
    pub version: u32,
    pub period_us: u32,
    pub reserved: u32,
    pub endpoints: [Clock; MAX_ENDPOINTS],
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct ExchangeEndpointIn {
    pub generation: u32,
    pub flags: u32,
    pub max_frames: u32,
    pub reserved: u32,
    pub in_flight_frames: i64,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct ExchangeIn {
    pub size: u32,
    pub version: u32,
    pub qpc: u64,
    pub endpoints: [ExchangeEndpointIn; MAX_ENDPOINTS],
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct ExchangeEndpointOut {
    pub generation: u32,
    pub flags: u32,
    pub stream_state: u32,
    pub block_align: u32,
    pub frames: u32,
    pub data_offset: u32,
    pub fifo_frames: u32,
    pub target_frames: u32,
    pub position_frames: u64,
    pub frames_consumed: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct ExchangeOut {
    pub size: u32,
    pub version: u32,
    pub sequence: u32,
    pub reserved: u32,
    pub endpoints: [ExchangeEndpointOut; MAX_ENDPOINTS],
}

const _: () = {
    assert!(size_of::<Header>() == 8);
    assert!(size_of::<AttachIn>() == 24);
    assert!(size_of::<AttachOut>() == 16);
    assert!(size_of::<Format>() == 20);
    assert!(size_of::<EndpointState>() == 176);
    assert!(offset_of!(EndpointState, format) == 40);
    assert!(offset_of!(EndpointState, packets_completed) == 64);
    assert!(offset_of!(EndpointState, position_frames) == 112);
    assert!(offset_of!(EndpointState, frames_consumed) == 136);
    assert!(offset_of!(EndpointState, watchdog_trips) == 168);
    assert!(offset_of!(State, endpoints) == 24);
    assert!(size_of::<State>() == 24 + 2 * 176);
    assert!(size_of::<Clock>() == 8);
    assert!(size_of::<SetClockIn>() == 32);
    assert!(size_of::<ExchangeEndpointIn>() == 24);
    assert!(size_of::<ExchangeIn>() == 64);
    assert!(offset_of!(ExchangeIn, endpoints) == 16);
    assert!(size_of::<ExchangeEndpointOut>() == 48);
    assert!(offset_of!(ExchangeEndpointOut, position_frames) == 32);
    assert!(size_of::<ExchangeOut>() == 112);
    assert!(offset_of!(ExchangeOut, endpoints) == 16);
    // CTL_CODE(0x8A56, 0x801, METHOD_BUFFERED, FILE_READ_DATA | FILE_WRITE_DATA)
    assert!(IOCTL_ATTACH == 0x8A56_E004);
    assert!(IOCTL_GET_STATE == 0x8A56_E008);
    assert!(IOCTL_SET_CLOCK == 0x8A56_E00C);
    // METHOD_OUT_DIRECT = 2
    assert!(IOCTL_EXCHANGE == 0x8A56_E012);
};

pub fn stream_state_name(state: u32) -> &'static str {
    match state {
        STREAM_NONE => "none",
        STREAM_STOP => "stop",
        STREAM_PAUSE => "pause",
        STREAM_RUN => "run",
        _ => "?",
    }
}

impl Format {
    pub fn describe(&self) -> String {
        let kind = match self.sample_type {
            SAMPLE_FLOAT => "float",
            SAMPLE_PCM => "pcm",
            _ => "unknown",
        };
        format!(
            "{} Hz {}ch {}{}/{} (block {}, mask 0x{:x})",
            self.sample_rate,
            self.channels,
            kind,
            self.valid_bits,
            self.container_bits,
            self.block_align,
            self.channel_mask
        )
    }
}
