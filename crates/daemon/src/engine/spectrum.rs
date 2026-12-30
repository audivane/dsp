//! Live spectrum analysis.
//!
//! The RT thread copies interleaved samples into two pre-allocated wait-free
//! SPSC rings (`rtrb`): `pre` is the chain input at the graph rate, `post` is
//! the floating-point chain output at the output rate, copied immediately
//! before the quantizer/dither. Pushes never allocate, lock, or block; when a
//! ring is full samples are dropped.
//!
//! Each queued sample carries the rate and an epoch. The RT side bumps the
//! epoch whenever its rate changes, and the analyser resets a tap when it sees
//! a new one, so old-rate samples are never read as new-rate ones. A push
//! that does not fit drops whole frames and starts a new epoch with the next
//! push; reads take whole frames only, so a read during a push never swaps
//! channels.
//!
//! A non-RT analysis thread runs two Hann FFTs on each tap: 8192 points
//! (50% overlap) for every log bin and 32768 points (87.5% overlap) for the
//! low band, where a 1/24-octave bin is narrower than a few short-FFT bins.
//! Above 88.2 kHz both run at the rate decimated to 44.1/48 kHz, so they
//! serve 10 Hz..20 kHz; a third Hann FFT at a higher rate (the tap's, or
//! 352.8/384 kHz) serves the bins above 20 kHz (`HighPath`).
//! Each log bin reads interpolated band power (with a sine's peak level where
//! the bin holds one), so the resolutions agree and narrow bins never
//! plateau. Power is averaged on a fixed log grid (10 Hz up to the tap's
//! Nyquist or [`F_MAX_HZ`], at 24 bins/octave) and a
//! [`Spectrum`](audivane_protocol::ipc::Spectrum) published
//! at roughly the frame cadence (about 10-20 Hz). Nothing is computed while no client
//! subscribes to [`audivane_protocol::ipc::Topic::Spectrum`]: the RT thread
//! stops copying and the analyser drains its rings and reports nothing, as
//! with fewer than one complete frame.
//!
//! The same thread runs the tuning scan ([`tuning`]) on a third ring, the
//! source frames the DSP path consumes, gated by its own flag while a scan
//! listens and independent of display subscriptions.

mod bands;
mod decimate;
mod grid;
mod resolution;
mod tap;
mod tap_analyzer;
mod tuning;
mod worker;

pub(crate) use bands::{LogBand, band_power, log_band, tonal_peaks};
pub(crate) use decimate::HalfBandStage;
pub use grid::{
    BINS_PER_OCTAVE, F_MAX_HZ, F_MIN_HZ, FFT_SIZE, LONG_FFT_SIZE, spectrum_bin_centre_hz,
    spectrum_bin_count, spectrum_top_hz,
};
pub use tap::SpectrumRt;
pub use worker::{SpectrumShared, SpectrumWorker};
