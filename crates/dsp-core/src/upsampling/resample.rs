//! Integer-ratio upsampler with long Kaiser-sinc kernels, plus offline
//! arbitrary-ratio resampling (used for impulse responses).
//!
//! - [`cutoff`]: where a kernel's cutoff goes and how long it must be.
//! - [`engine`]: the FFT polyphase upsampler.
//! - [`dft`]: direct DFT evaluation of a measured kernel.
//! - [`measure`]: the impulse measurement and response summary.
//! - [`stopband`]: certified stopband bounds.
//! - [`crossings`]: the response's threshold crossings.
//! - [`offline`]: offline arbitrary-ratio resampling.

pub use crate::upsampling::design::paths::standard::{
    ManualConfig, UpsamplerDesign, design_kernel, design_ratio, try_design_kernel,
    try_design_kernel_for,
};
pub use crate::upsampling::design::phase::reflect::minimum_phase_contract;

pub mod crossings;
pub mod cutoff;
pub mod dft;
pub mod engine;
pub mod measure;
pub mod offline;
pub mod stopband;

pub use cutoff::{
    BAND_ATTENUATION_RANGE_DB, BAND_MAX_STOPBAND_START, BAND_MIN_PASSBAND_END,
    BAND_WIDE_CAPPED_HALF_WIDTH, BAND_WIDE_PASSBAND_MARGIN_DB, BandDesign, BandError,
    NYQUIST_STOP_BETA_RANGE, NYQUIST_STOP_MIN_CUTOFF, NyquistStopError, band_design,
    band_design_for, band_length_design_for, gaussian_half_width, half_transition,
    kaiser_attenuation_db, nyquist_stop_check, nyquist_stop_check_for, nyquist_stop_cutoff,
    nyquist_stop_cutoff_for, nyquist_stop_min_taps, nyquist_stop_min_taps_for,
};
pub use dft::{dft_complex, dft_magnitudes};
pub use engine::{MAX_UPSAMPLER_RATIO, Upsampler};
pub use measure::{
    DEFAULT_MEASURE_MAX_BLOCK, MeasuredUpsampler, measure_tunable_stage, measure_upsampler,
    measure_upsampler_at, measure_upsampler_for_playback, upsampler_response,
};
pub use offline::{ir_lead_error, resample_ir, resample_offline};
pub use stopband::STOPBAND_PEAK_TOLERANCE_DB;

#[cfg(test)]
mod tests;

pub(crate) use cutoff::{band_length_design_exact, half_transition_exact};
