// SPDX-License-Identifier: GPL-3.0-only
//! The driver interface (`IASIO`) and its types, transcribed from the
//! Steinberg ASIO SDK 2.3 headers `asio.h` and `iasiodrv.h`
//! (`third_party/asio-sdk`, used under GPLv3). Windows x64: `long` is 32
//! bits, 64-bit integers are `{hi, lo}` pairs, sample rates are `double`,
//! and the C++ methods use the x64 calling convention with `this` first.

#![allow(dead_code)]

use std::ffi::c_void;

pub type AsioBool = i32;
pub type AsioError = i32;
pub type AsioSampleRate = f64;
pub type AsioSampleType = i32;

pub const ASIO_FALSE: AsioBool = 0;
pub const ASIO_TRUE: AsioBool = 1;

pub const ASE_OK: AsioError = 0;
pub const ASE_SUCCESS: AsioError = 0x3f48_47a0;
pub const ASE_NOT_PRESENT: AsioError = -1000;
pub const ASE_HW_MALFUNCTION: AsioError = -999;
pub const ASE_INVALID_PARAMETER: AsioError = -998;
pub const ASE_INVALID_MODE: AsioError = -997;
pub const ASE_SP_NOT_ADVANCING: AsioError = -996;
pub const ASE_NO_CLOCK: AsioError = -995;
pub const ASE_NO_MEMORY: AsioError = -994;

pub const ST_INT32_LSB: AsioSampleType = 18;
pub const ST_FLOAT32_LSB: AsioSampleType = 19;

/// A 64-bit count as two 32-bit halves.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AsioU64 {
    pub hi: u32,
    pub lo: u32,
}

impl From<u64> for AsioU64 {
    fn from(v: u64) -> Self {
        Self {
            hi: (v >> 32) as u32,
            lo: v as u32,
        }
    }
}

pub type AsioSamples = AsioU64;
pub type AsioTimeStamp = AsioU64;

#[repr(C)]
pub struct AsioTimeCode {
    pub speed: f64,
    pub time_code_samples: AsioSamples,
    pub flags: u32,
    pub future: [u8; 64],
}

#[repr(C)]
pub struct AsioTimeInfo {
    pub speed: f64,
    pub system_time: AsioTimeStamp,
    pub sample_position: AsioSamples,
    pub sample_rate: AsioSampleRate,
    pub flags: u32,
    pub reserved: [u8; 12],
}

pub const SYSTEM_TIME_VALID: u32 = 1;
pub const SAMPLE_POSITION_VALID: u32 = 1 << 1;
pub const SAMPLE_RATE_VALID: u32 = 1 << 2;
pub const SPEED_VALID: u32 = 1 << 3;

#[repr(C)]
pub struct AsioTime {
    pub reserved: [i32; 4],
    pub time_info: AsioTimeInfo,
    pub time_code: AsioTimeCode,
}

/// The host's `asioMessage` callback.
pub type AsioMessageFn =
    unsafe extern "C" fn(selector: i32, value: i32, message: *mut c_void, opt: *mut f64) -> i32;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct AsioCallbacks {
    pub buffer_switch: Option<unsafe extern "C" fn(index: i32, direct: AsioBool)>,
    pub sample_rate_did_change: Option<unsafe extern "C" fn(rate: AsioSampleRate)>,
    pub asio_message: Option<AsioMessageFn>,
    pub buffer_switch_time_info: Option<
        unsafe extern "C" fn(params: *mut AsioTime, index: i32, direct: AsioBool) -> *mut AsioTime,
    >,
}

// asioMessage selectors.
pub const MSG_SELECTOR_SUPPORTED: i32 = 1;
pub const MSG_ENGINE_VERSION: i32 = 2;
pub const MSG_RESET_REQUEST: i32 = 3;
pub const MSG_BUFFER_SIZE_CHANGE: i32 = 4;
pub const MSG_RESYNC_REQUEST: i32 = 5;
pub const MSG_LATENCIES_CHANGED: i32 = 6;
pub const MSG_SUPPORTS_TIME_INFO: i32 = 7;
pub const MSG_SUPPORTS_TIME_CODE: i32 = 8;

// future() selectors.
pub const FUTURE_CAN_TIME_INFO: i32 = 10;
pub const FUTURE_CAN_TIME_CODE: i32 = 11;
pub const FUTURE_SET_IO_FORMAT: i32 = 0x2311_1961;
pub const FUTURE_GET_IO_FORMAT: i32 = 0x2311_1983;
pub const FUTURE_CAN_DO_IO_FORMAT: i32 = 0x2311_2004;
pub const IO_FORMAT_PCM: i32 = 0;

#[repr(C)]
pub struct AsioIoFormat {
    pub format_type: i32,
    pub future: [u8; 508],
}

#[repr(C)]
pub struct AsioClockSource {
    pub index: i32,
    pub associated_channel: i32,
    pub associated_group: i32,
    pub is_current_source: AsioBool,
    pub name: [u8; 32],
}

#[repr(C)]
pub struct AsioChannelInfo {
    pub channel: i32,
    pub is_input: AsioBool,
    pub is_active: AsioBool,
    pub channel_group: i32,
    pub sample_type: AsioSampleType,
    pub name: [u8; 32],
}

#[repr(C)]
pub struct AsioBufferInfo {
    pub is_input: AsioBool,
    pub channel_num: i32,
    pub buffers: [*mut c_void; 2],
}

/// `IUnknown` followed by `IASIO`, in declaration order.
#[repr(C)]
pub struct IAsioVtbl<T> {
    pub query_interface:
        unsafe extern "system" fn(this: *mut T, iid: *const Guid, out: *mut *mut c_void) -> i32,
    pub add_ref: unsafe extern "system" fn(this: *mut T) -> u32,
    pub release: unsafe extern "system" fn(this: *mut T) -> u32,
    pub init: unsafe extern "system" fn(this: *mut T, sys_handle: *mut c_void) -> AsioBool,
    pub get_driver_name: unsafe extern "system" fn(this: *mut T, name: *mut u8),
    pub get_driver_version: unsafe extern "system" fn(this: *mut T) -> i32,
    pub get_error_message: unsafe extern "system" fn(this: *mut T, text: *mut u8),
    pub start: unsafe extern "system" fn(this: *mut T) -> AsioError,
    pub stop: unsafe extern "system" fn(this: *mut T) -> AsioError,
    pub get_channels:
        unsafe extern "system" fn(this: *mut T, inputs: *mut i32, outputs: *mut i32) -> AsioError,
    pub get_latencies:
        unsafe extern "system" fn(this: *mut T, input: *mut i32, output: *mut i32) -> AsioError,
    pub get_buffer_size: unsafe extern "system" fn(
        this: *mut T,
        min: *mut i32,
        max: *mut i32,
        preferred: *mut i32,
        granularity: *mut i32,
    ) -> AsioError,
    pub can_sample_rate: unsafe extern "system" fn(this: *mut T, rate: AsioSampleRate) -> AsioError,
    pub get_sample_rate:
        unsafe extern "system" fn(this: *mut T, rate: *mut AsioSampleRate) -> AsioError,
    pub set_sample_rate: unsafe extern "system" fn(this: *mut T, rate: AsioSampleRate) -> AsioError,
    pub get_clock_sources: unsafe extern "system" fn(
        this: *mut T,
        clocks: *mut AsioClockSource,
        count: *mut i32,
    ) -> AsioError,
    pub set_clock_source: unsafe extern "system" fn(this: *mut T, reference: i32) -> AsioError,
    pub get_sample_position: unsafe extern "system" fn(
        this: *mut T,
        position: *mut AsioSamples,
        stamp: *mut AsioTimeStamp,
    ) -> AsioError,
    pub get_channel_info:
        unsafe extern "system" fn(this: *mut T, info: *mut AsioChannelInfo) -> AsioError,
    pub create_buffers: unsafe extern "system" fn(
        this: *mut T,
        infos: *mut AsioBufferInfo,
        channels: i32,
        size: i32,
        callbacks: *const AsioCallbacks,
    ) -> AsioError,
    pub dispose_buffers: unsafe extern "system" fn(this: *mut T) -> AsioError,
    pub control_panel: unsafe extern "system" fn(this: *mut T) -> AsioError,
    pub future:
        unsafe extern "system" fn(this: *mut T, selector: i32, opt: *mut c_void) -> AsioError,
    pub output_ready: unsafe extern "system" fn(this: *mut T) -> AsioError,
}

/// A COM GUID.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Guid {
    pub data1: u32,
    pub data2: u16,
    pub data3: u16,
    pub data4: [u8; 8],
}

impl Guid {
    pub const fn from_u128(v: u128) -> Self {
        Self {
            data1: (v >> 96) as u32,
            data2: (v >> 80) as u16,
            data3: (v >> 64) as u16,
            data4: (v as u64).to_be_bytes(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layouts_match_the_headers_on_x64() {
        assert_eq!(size_of::<AsioTimeInfo>(), 48);
        assert_eq!(size_of::<AsioTime>(), 152);
        assert_eq!(size_of::<AsioTimeCode>(), 8 + 8 + 4 + 64 + 4);
        assert_eq!(std::mem::offset_of!(AsioTime, time_info), 16);
        assert_eq!(size_of::<AsioBufferInfo>(), 24);
        assert_eq!(size_of::<AsioChannelInfo>(), 52);
        assert_eq!(size_of::<AsioClockSource>(), 48);
        assert_eq!(size_of::<AsioIoFormat>(), 512);
        assert_eq!(size_of::<AsioCallbacks>(), 32);
        assert_eq!(size_of::<IAsioVtbl<u8>>(), 24 * 8);
        let g = Guid::from_u128(0x00000001_0000_0000_c000_000000000046);
        assert_eq!((g.data1, g.data4[0], g.data4[7]), (1, 0xc0, 0x46));
    }
}
