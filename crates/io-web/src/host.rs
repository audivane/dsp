//! Host calls into the browser page (module `audivane`).
//!
//! On wasm the calls are imported from the page host:
//!
//! - `audio_open(header_ptr, rate, channels) -> i32`: open or reuse an
//!   AudioContext at `rate`, attach the AudioWorklet to the ring at
//!   `header_ptr` and block until it is attached. Returns the actual context
//!   rate (`> 0`) or a negative error. `header_ptr == 0` is a rate probe: it
//!   only tries to create an AudioContext at `rate` and returns its actual
//!   sample rate (or a negative error), without attaching a worklet.
//! - `audio_close(header_ptr)`: detach the worklet for that ring.
//! - `audio_latency_frames() -> i32`: `baseLatency + outputLatency` in frames
//!   at the current context rate (`0` without a context).
//!
//! Native builds (tests) route the same calls to the in-process fake host.

#[cfg(all(target_family = "wasm", target_os = "wasi", target_feature = "atomics"))]
mod imp {
    #[link(wasm_import_module = "audivane")]
    unsafe extern "C" {
        fn audio_open(header_ptr: u32, rate: u32, channels: u32) -> i32;
        fn audio_close(header_ptr: u32);
        fn audio_latency_frames() -> i32;
    }

    pub(crate) fn open(header_ptr: usize, rate: u32, channels: u32) -> i32 {
        // SAFETY: the import is provided by the page host; `header_ptr` is a
        // byte offset in the shared wasm memory.
        unsafe { audio_open(header_ptr as u32, rate, channels) }
    }

    pub(crate) fn close(header_ptr: usize) {
        // SAFETY: as above.
        unsafe { audio_close(header_ptr as u32) }
    }

    pub(crate) fn latency_frames() -> i32 {
        // SAFETY: imported host call.
        unsafe { audio_latency_frames() }
    }
}

#[cfg(not(all(target_family = "wasm", target_os = "wasi", target_feature = "atomics")))]
mod imp {
    pub(crate) fn open(header_ptr: usize, rate: u32, channels: u32) -> i32 {
        crate::fake_host::audio_open(header_ptr, rate, channels)
    }

    pub(crate) fn close(header_ptr: usize) {
        crate::fake_host::audio_close(header_ptr);
    }

    pub(crate) fn latency_frames() -> i32 {
        crate::fake_host::audio_latency_frames()
    }
}

pub(crate) use imp::{close, latency_frames, open};
