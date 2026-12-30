//! Stem playback for Audivane DSP: native or ONNX models shipped with the
//! app ([`bundled`]) and user imports ([`import`]), run off the
//! audio thread by a worker ([`worker`], [`pipeline`], [`model`]) and
//! remixed on the audio thread by [`rt::StemsRt`] with per-stem gain, mute
//! and EQ ([`audivane_dsp_core::stems`]). A model plays as soon as it loads
//! ([`host`]); nothing times or test-runs it first.
//!
//! Model files are parsed, never executed as code. ONNX graphs obey
//! size, operator and shape limits ([`onnx_check`]). The [`tensor`] engine
//! accepts only the fixed R45 and R48 tensor layouts in native bundles.

pub mod backend;
pub mod bundled;
pub mod catalog;
pub mod host;
pub mod import;
pub mod manifest;
pub mod model;
pub mod native;
pub mod onnx_check;
pub mod partition;
pub mod pipeline;
pub mod resample;
pub mod rt;
pub mod safe_fs;
pub mod shape_check;
pub mod store;
pub mod tensor;
pub mod wire;
pub mod worker;

#[cfg(feature = "fixtures")]
pub mod fixtures;

/// Process id for staging and removal folder names. WASI preview1 has no
/// pids (`std::process::id` panics there); the engine is a single process in
/// the browser and staging names already carry a time nonce.
#[cfg(target_os = "wasi")]
pub(crate) fn process_id() -> u32 {
    0
}

/// See [`process_id`].
#[cfg(not(target_os = "wasi"))]
pub(crate) fn process_id() -> u32 {
    std::process::id()
}
