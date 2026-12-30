//! The Rust bridge for `time/pitch.rs` and `time/tempo.rs`, with the same
//! entry-point signatures (`av_*`) on every target.

use super::{SampleInputs, SampleOutputs, SignalsmithStretch};
use std::ffi::c_void;

const TAIL_ENERGY_FLOOR: f64 = 1e-15;

struct RawInputs {
    ptrs: *const *const f64,
}

impl SampleInputs for RawInputs {
    #[inline]
    fn sample(&self, channel: usize, index: usize) -> f64 {
        // SAFETY: the caller provides `channels` valid channel pointers, each
        // with at least the requested frame count.
        unsafe {
            let base = *self.ptrs.add(channel);
            *base.add(index)
        }
    }
}

struct RawOutputs {
    ptrs: *const *mut f64,
}

impl SampleOutputs for RawOutputs {
    #[inline]
    fn set(&mut self, channel: usize, index: usize, value: f64) {
        // SAFETY: the caller provides `channels` valid writable channel
        // pointers, each with at least the requested frame count.
        unsafe {
            let base = *self.ptrs.add(channel);
            *base.add(index) = value;
        }
    }
}

pub(crate) unsafe fn av_pitch_new() -> *mut c_void {
    Box::into_raw(Box::new(SignalsmithStretch::new())) as *mut c_void
}

pub(crate) unsafe fn av_pitch_free(ptr: *mut c_void) {
    if ptr.is_null() {
        return;
    }
    unsafe {
        drop(Box::from_raw(ptr as *mut SignalsmithStretch));
    }
}

pub(crate) unsafe fn av_pitch_configure(
    ptr: *mut c_void,
    channels: i32,
    block_samples: i32,
    interval_samples: i32,
    split_computation: bool,
) -> i32 {
    if ptr.is_null() || channels <= 0 || block_samples <= 0 || interval_samples <= 0 {
        return -1;
    }
    let stretch = unsafe { &mut *(ptr as *mut SignalsmithStretch) };
    stretch.configure(
        channels as usize,
        block_samples as usize,
        interval_samples as usize,
        split_computation,
    );
    0
}

pub(crate) unsafe fn av_pitch_reset(ptr: *mut c_void) -> i32 {
    if ptr.is_null() {
        return -1;
    }
    let stretch = unsafe { &mut *(ptr as *mut SignalsmithStretch) };
    stretch.reset();
    0
}

pub(crate) unsafe fn av_pitch_set_transpose_semitones(
    ptr: *mut c_void,
    semitones: f64,
    tonality_limit: f64,
) -> i32 {
    if ptr.is_null() {
        return -1;
    }
    let stretch = unsafe { &mut *(ptr as *mut SignalsmithStretch) };
    stretch.set_transpose_semitones(semitones, tonality_limit);
    0
}

pub(crate) unsafe fn av_pitch_set_preserve_formants(ptr: *mut c_void, preserve: bool) -> i32 {
    if ptr.is_null() {
        return -1;
    }
    let stretch = unsafe { &mut *(ptr as *mut SignalsmithStretch) };
    stretch.set_formant_factor(1.0, preserve);
    0
}

pub(crate) unsafe fn av_pitch_input_latency(ptr: *const c_void) -> i32 {
    if ptr.is_null() {
        return -1;
    }
    let stretch = unsafe { &*(ptr as *const SignalsmithStretch) };
    stretch.input_latency() as i32
}

pub(crate) unsafe fn av_pitch_output_latency(ptr: *const c_void) -> i32 {
    if ptr.is_null() {
        return -1;
    }
    let stretch = unsafe { &*(ptr as *const SignalsmithStretch) };
    stretch.output_latency() as i32
}

pub(crate) unsafe fn av_pitch_process(
    ptr: *mut c_void,
    inputs: *const *const f64,
    outputs: *const *mut f64,
    frames: i32,
) -> i32 {
    if ptr.is_null() || inputs.is_null() || outputs.is_null() || frames < 0 {
        return -1;
    }
    let stretch = unsafe { &mut *(ptr as *mut SignalsmithStretch) };
    let raw_inputs = RawInputs { ptrs: inputs };
    let mut raw_outputs = RawOutputs { ptrs: outputs };
    stretch.process_impl(
        &raw_inputs,
        frames as usize,
        &mut raw_outputs,
        frames as usize,
        false,
    );
    0
}

#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn av_stretch_process(
    ptr: *mut c_void,
    inputs: *const *const f64,
    in_frames: i32,
    outputs: *const *mut f64,
    out_frames: i32,
    channels: i32,
    tail_frames: i64,
    quiet: *mut i64,
) -> i32 {
    if ptr.is_null()
        || inputs.is_null()
        || outputs.is_null()
        || quiet.is_null()
        || in_frames < 0
        || out_frames < 0
        || channels <= 0
    {
        return -1;
    }
    let stretch = unsafe { &mut *(ptr as *mut SignalsmithStretch) };
    let raw_inputs = RawInputs { ptrs: inputs };
    let mut energy = 0.0f64;
    for c in 0..channels as usize {
        for i in 0..in_frames as usize {
            let s = raw_inputs.sample(c, i);
            energy += s * s;
        }
    }
    let quiet = unsafe { std::slice::from_raw_parts_mut(quiet, 2) };
    let silent = energy < TAIL_ENERGY_FLOOR;
    let mut lift = false;
    if !silent {
        quiet[0] = 0;
        quiet[1] = 0;
    } else {
        quiet[1] += i64::from(in_frames);
        lift =
            in_frames > 0 && quiet[0] < tail_frames && quiet[1] >= stretch.block_samples() as i64;
        if lift {
            quiet[1] = 0;
        }
        quiet[0] += i64::from(out_frames);
    }
    let mut raw_outputs = RawOutputs { ptrs: outputs };
    stretch.process_impl(
        &raw_inputs,
        in_frames as usize,
        &mut raw_outputs,
        out_frames as usize,
        lift,
    );
    0
}
