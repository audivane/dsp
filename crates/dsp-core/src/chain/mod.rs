//! The full processing chain built from a `ChainConfig`:
//! preamp/EQ → convolution → upsampler → (A/B crossfade) → volume → limiter → quantizer.
//!
//! Everything that needs memory is allocated in `Chain::new` / `AbChain::new`;
//! `process_f32` is allocation-free. Interleaved f32 comes in (as PipeWire
//! delivers it), planar f64 runs through the stages, and a single quantizer
//! produces interleaved left-justified i32 at the output rate (an A/B pair
//! whose sides differ in bits or dither runs two, see [`AbChain`]).
//!
//! A passthrough chain skips the f64 path on transparent input with gain
//! settled at unity. It uses [`crate::output::bypass::f32_to_i32`], which is
//! bit-exact for input that came from integer samples of 24 bits or less.
//!
//! # Channel workers
//!
//! [`Chain::attach_workers`] (and [`AbChain::attach_workers`]) runs the
//! per-channel stages on other threads ([`crate::chain::workers`]). The split
//! point is crossfeed: pitch, the stereo speaker stage and
//! crossfeed stay whole on the audio thread; EQ → convolution → upsampler →
//! harmonics run as one single-channel part per channel,
//! lane 0 on the audio thread and lane `k` on worker `k - 1`. With a filter
//! matrix, the EQ and matrix also stay whole on the audio thread. Then the
//! stages that couple the channels run on the audio thread: shared-rail
//! Harmonics, then the A/B delay, meter, mix and
//! level, volume and balance, the limiter, the quantizer and dither, and
//! the peaks. Each lane matches its channel of the whole stage exactly.
//!
//! The audio thread waits for the workers until
//! [`LanePool::deadline`] (two blocks, at least 2 ms). A lane that
//! misses it is still running, so its state is not the chain's: the chain
//! plays digital silence, block by block (its frame grid advancing), until
//! every lane is back, then resets (as [`Chain::reset_to`] at its current
//! grid position) and plays on. A worker still busy when a block starts
//! (with a late job) gets no lane: the audio thread runs that lane itself.
//! A panic on a worker poisons the chain: silence from that block on (its
//! half-written buffers are never played) until the chain is replaced.
//! The volume ramp keeps moving through silent blocks, so a mute set during
//! a stall has taken effect when sound comes back.
//!
//! The internals are split by concern: `ab` (A/B pairs), `block` (per-block
//! helpers), `pipeline` (the single chain's stages and block start/finish),
//! `process` (its entry points), `tail` (the worker lanes), `tap` (the
//! harmonics live tap) and `upstream` (state handover and fades).

mod channels;
pub use channels::MAX_CHANNELS;

/// Cumulative stage wall time for a chain built with adaptive Circuit timing.
/// Each block contributes the longest lane time per stage, including the
/// circuit's own rate conversion. When stages overlap, each counter
/// measures its branch independently, with dispatch and exposed waits.
/// Concurrent time can appear in both counters.
#[derive(Clone, Copy, Debug, Default)]
pub struct StageTiming {
    pub upsampler: std::time::Duration,
    pub circuit: std::time::Duration,
    pub class_ab: std::time::Duration,
    pub frames: u64,
}

/// A `Vec<Vec<f64>>` viewed as `&mut [&mut [f64]]` for the [`Stage`] API,
/// truncated to `frames` per channel, without allocating.
///
/// Declares and shadows `$name` in the caller's scope, so the reference array
/// outlives the statement.
macro_rules! make_chans {
    ($name:ident, $buf:expr, $channels:expr, $frames:expr) => {
        let mut $name: [&mut [f64]; MAX_CHANNELS] =
            std::array::from_fn(|_| &mut [] as &mut [f64]);
        for (slot, chan) in $name.iter_mut().zip($buf.iter_mut()) {
            *slot = &mut chan[..$frames];
        }
        let $name = &mut $name[..$channels];
    };
}

/// The same, for the read-only slice-of-slices that the quantizer takes.
macro_rules! make_chans_ref {
    ($name:ident, $buf:expr, $channels:expr, $frames:expr) => {
        let mut $name: [&[f64]; MAX_CHANNELS] = std::array::from_fn(|_| &[] as &[f64]);
        for (slot, chan) in $name.iter_mut().zip($buf.iter()) {
            *slot = &chan[..$frames];
        }
        let $name = &$name[..$channels];
    };
}

mod swap_load;
pub use swap_load::{HarmonicsPrice, SwapLoad};

mod ab;
mod block;
mod codec;
pub use codec::codec_workers_available;
mod dac;
mod overlap;
mod pipeline;
mod process;
#[cfg(all(
    feature = "coupled-fit",
    any(not(target_family = "wasm"), target_os = "wasi")
))]
mod speaker;
#[cfg(all(
    feature = "coupled-fit",
    any(not(target_family = "wasm"), target_os = "wasi")
))]
use speaker::Speaker;
#[cfg(not(all(
    feature = "coupled-fit",
    any(not(target_family = "wasm"), target_os = "wasi")
)))]
use std::convert::Infallible as Speaker;
mod tail;
mod tap;
mod upstream;
pub mod workers;

pub use ab::{AbChain, Side};
pub use tap::{HARMONICS_TAP_LAYERS, HarmonicsTap, touched_vec};
pub use upstream::{
    SETTLE_TIME_CONSTANTS, UPSTREAM_FADE_BOUND_MAX_MS, UPSTREAM_FADE_MIN_MS, UPSTREAM_SETTLE_MAX_MS,
};

use self::pipeline::Pipeline;
use self::workers::LanePool;
use crate::Stage;
use crate::convolution::matrix::ConvIrs;
use crate::harmonics::HarmonicsError;
use crate::output::dither::Quantizer;
use crate::output::limiter::Limiter;
use crate::stereo::binaural::BinauralSet;
use crate::stereo::crossfeed::CrossfeedError;
use crate::upsampling::presets::UpsamplerRuntime;
use audivane_protocol::{ChainConfig, RateRatio, resolve_rate_ratio};
use std::fmt;
use std::sync::Arc;

/// Why a chain could not be built.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChainError {
    /// A chain needs at least one channel.
    ZeroChannels,
    /// More than [`MAX_CHANNELS`] channels.
    TooManyChannels { channels: usize, max: usize },
    /// `max_block` must be at least one frame.
    ZeroBlock,
    /// A/B needs both sides at the same sample rate.
    RateMismatch { a: u32, b: u32 },
    /// A/B needs both sides to have the same channel count.
    ChannelMismatch { a: usize, b: usize },
    /// A/B needs both sides to upsample by the same ratio.
    RatioMismatch { a: RateRatio, b: RateRatio },
    /// Convolution is enabled but the caller passed no impulse responses.
    MissingIr,
    /// An impulse response is empty.
    EmptyIr,
    /// Combined impulse response exceeds the maximum tap count.
    IrTooLong { taps: usize, max: usize },
    /// Convolution wants one IR (mono) or one per channel.
    IrCount { irs: usize, channels: usize },
    /// A filter matrix entry is out of range, repeated, or the matrix is
    /// empty.
    Matrix(String),
    /// The upsampler kernel cannot be designed to its tolerances.
    Upsampler(String),
    /// Pitch shifter configuration or initialization failed.
    Pitch(String),
    /// Unsupported rate, layout or encoder parameters.
    Codec(String),
    /// Unsupported speaker path, missing export or incompatible calibration.
    Speaker(String),
    /// Crossfeed configuration error (e.g. non-stereo channel count).
    Crossfeed(CrossfeedError),
    /// Harmonics configuration error.
    Harmonics(HarmonicsError),
    /// The limiter config is invalid or cannot run at this rate.
    Limiter(String),
    /// EQ configuration is invalid at the stream rate or design failed.
    Eq(String),
}

impl fmt::Display for ChainError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ZeroChannels => write!(f, "a chain needs at least one channel"),
            Self::TooManyChannels { channels, max } => {
                write!(f, "{channels} channels is more than the supported {max}")
            }
            Self::ZeroBlock => write!(f, "max_block must be at least 1 frame"),
            Self::RateMismatch { a, b } => {
                write!(f, "A/B sample rates differ: {a} Hz vs {b} Hz")
            }
            Self::ChannelMismatch { a, b } => {
                write!(f, "A/B channel counts differ: {a} vs {b}")
            }
            Self::RatioMismatch { a, b } => {
                write!(f, "A/B upsampling ratios differ: {a} vs {b}")
            }
            Self::MissingIr => write!(
                f,
                "convolution is enabled but no impulse response was given"
            ),
            Self::EmptyIr => write!(f, "impulse response is empty"),
            Self::IrTooLong { taps, max } => write!(
                f,
                "combined impulse response length {taps} taps exceeds maximum {max}"
            ),
            Self::IrCount { irs, channels } => write!(
                f,
                "convolution needs 1 (mono) or {channels} impulse responses, got {irs}"
            ),
            Self::Matrix(e) => write!(f, "convolution: {e}"),
            Self::Upsampler(e) => write!(f, "upsampler: {e}"),
            Self::Pitch(e) => write!(f, "pitch: {e}"),
            Self::Codec(e) => write!(f, "codec: {e}"),
            Self::Speaker(e) => write!(f, "speaker: {e}"),
            Self::Crossfeed(e) => write!(f, "{e}"),
            Self::Harmonics(e) => write!(f, "{e}"),
            Self::Limiter(e) => write!(f, "limiter: {e}"),
            Self::Eq(e) => write!(f, "EQ: {e}"),
        }
    }
}

impl std::error::Error for ChainError {}

/// The output limiter, last in the chain (none with `mode: off`): a
/// limiter only. The virtual DAC headroom (`auto_headroom`) is the
/// output's ([`crate::output::dac_headroom`]), applied before it.
fn build_limiter(
    config: &ChainConfig,
    rate: u32,
    channels: usize,
    ratio: RateRatio,
) -> Result<Option<Limiter>, ChainError> {
    config.limiter.validate().map_err(ChainError::Limiter)?;
    if !config.limiter_runs() {
        return Ok(None);
    }
    // The limiter runs at the output rate, whatever the ratio.
    let rate = ratio
        .output_rate(rate)
        .ok_or_else(|| ChainError::Limiter("output rate is not a whole number of Hz".into()))?;
    Limiter::new(&config.limiter, rate, channels)
        .map(Some)
        .map_err(ChainError::Limiter)
}

/// Everything needed to build a [`Chain`].
#[derive(Clone, Debug)]
pub struct ChainSpec {
    pub config: ChainConfig,
    pub sample_rate: u32,
    pub channels: usize,
    /// Largest input frame count per `process` call.
    pub max_block: usize,
    /// Combined impulse responses (per channel, or a filter matrix) already
    /// at `sample_rate` and scaled by every gain (loaded/resampled/combined
    /// via [`crate::convolution::matrix::combine_conv`] by the caller; dsp-core does no
    /// I/O). Required when any entry in `config.convolution` is enabled.
    pub irs: Option<ConvIrs>,
}

/// One full processing chain: EQ, convolution, upsampling and quantization.
pub struct Chain {
    config: Arc<ChainConfig>,
    channels: usize,
    sample_rate: u32,
    max_block: usize,
    ratio: RateRatio,
    passthrough: bool,
    pipeline: Pipeline,
    quantizer: Quantizer,
    limiter: Option<Limiter>,
    load_cal: crate::harmonics::volume::load_gain::LoadCalibration,
    load_gain: crate::harmonics::volume::load_gain::LoadGain,
    load_held: bool,
    /// The chain's end is its virtual DAC (no Harmonics Source point).
    plain_dac: Option<dac::PlainDac>,
    /// A switch's slow fall ([`crate::output::dac_headroom::SwitchFall`]).
    fall: crate::output::dac_headroom::SwitchFall,
    harmonics_uses_solver: bool,
    serial_harmonics_handover: bool,
    require_custom_worker: bool,
    custom_worker_misses: u8,
    /// With the volume in the Harmonics stage: the end gain, the caller's
    /// gain without the knob (balance, mute and any digital trim), and
    /// whether it has been set yet (its first value snaps).
    end_gain: Option<(crate::level::gain::StereoGainRamp, bool)>,
}

impl Chain {
    /// Panics on an invalid spec (zero channels, too many channels, missing
    /// impulse responses). Use [`Chain::try_new`] for a `Result`.
    pub fn new(spec: ChainSpec) -> Self {
        Self::try_new(spec).unwrap_or_else(|e| panic!("chain: {e}"))
    }

    /// Whether the chain runs a harmonics stage (one that is active).
    pub fn has_harmonics(&self) -> bool {
        self.pipeline.harm_tap.is_some()
    }

    /// Whether the built path includes a circuit solver, including rectified fitted stages.
    pub fn harmonics_uses_solver(&self) -> bool {
        self.harmonics_uses_solver
    }

    /// Whether a Harmonics edit should render one chain at a time during handover.
    pub fn needs_serial_harmonics_handover(&self) -> bool {
        self.serial_harmonics_handover
    }

    /// The master volume is applied inside the Harmonics stage (at its
    /// Source point, a pot, or a device's own pot), so the gain handed to
    /// [`Self::process_f32_with_gain`] must carry only balance and mute.
    pub fn volume_in_harmonics(&self) -> bool {
        self.pipeline.knob_in_stage()
    }

    /// Read and learn the virtual DAC headroom in `store`, the output's
    /// ([`crate::output::dac_headroom`]), from the next block on. The output
    /// attaches its store to every chain it plays, so a swap keeps the
    /// need without copying it. Real-time safe (the chain's own store is
    /// kept, not dropped).
    pub fn attach_headroom(&mut self, store: &Arc<crate::output::dac_headroom::DacHeadroom>) {
        self.pipeline.attach_headroom(store);
    }

    /// Set the load correction on a newly built Harmonics chain.
    pub fn set_load_calibration(&mut self, key: u64, db: f64) {
        self.set_load_calibration_info(crate::harmonics::volume::load_gain::LoadCalibration {
            key,
            required_db: Some(db),
            ..Default::default()
        });
    }

    pub fn set_load_calibration_info(
        &mut self,
        cal: crate::harmonics::volume::load_gain::LoadCalibration,
    ) {
        if self.pipeline.harm_tap.is_some() {
            self.load_cal = cal;
            self.retarget_load();
        }
    }

    /// A result only reaches the chain built for its system, load and rate.
    pub fn land_load_calibration(&mut self, key: u64, db: f64) -> bool {
        self.land_load_measurement(key, Some(db))
    }

    pub fn land_load_measurement(&mut self, key: u64, required_db: Option<f64>) -> bool {
        if self.load_cal.land(key, required_db) {
            self.retarget_load();
            return true;
        }
        false
    }

    pub fn load_calibration_info(&self) -> crate::harmonics::volume::load_gain::LoadCalibration {
        self.load_cal
    }

    pub fn load_calibration_key(&self) -> u64 {
        self.load_cal.key
    }

    pub fn load_calibration_db(&self) -> f64 {
        self.load_cal.target_db()
    }

    pub fn live_load_db(&self) -> f64 {
        self.load_gain.current_db()
    }

    pub fn seed_load_db(&mut self, db: f64) {
        self.load_held = true;
        self.load_gain.seed_db(db);
    }

    pub fn release_load(&mut self) {
        if self.load_held {
            self.load_held = false;
            self.retarget_load();
        }
    }

    fn retarget_load(&mut self) {
        if !self.load_held {
            let rate = self
                .ratio
                .output_rate(self.sample_rate)
                .unwrap_or(self.sample_rate);
            self.load_gain
                .set_db(self.load_cal.target_db(), f64::from(rate));
        }
    }

    /// The virtual DAC headroom store the chain uses.
    pub fn headroom_store(&self) -> &Arc<crate::output::dac_headroom::DacHeadroom> {
        &self.pipeline.dac
    }

    /// Whether the chain is audible: a chain warming up on audio that is
    /// not played neither raises the need nor counts events, and starts a
    /// switch's fall from the cut heard when it becomes audible.
    /// Real-time safe.
    pub fn set_learning(&mut self, learning: bool) {
        self.pipeline.learning = learning;
        if let Some(limiter) = &mut self.limiter {
            limiter.set_learning(learning);
        }
        if !learning {
            self.fall.arm();
        }
    }

    /// The master volume (the knob, dB) for a chain whose Harmonics stage
    /// carries it ([`Self::volume_in_harmonics`],
    /// [`crate::harmonics::Harmonics::set_master_volume_db`]): it reaches the
    /// stage's volume point with the next block, ramped (not finite: the
    /// knob holds). It must come from the same read as the gain handed to
    /// processing, which carries the knob too: the chain divides it out of
    /// that gain for its end. Real-time safe: a store.
    pub fn set_harmonics_master_volume(&mut self, volume_db: f64) {
        if volume_db.is_finite() {
            self.pipeline.harm_volume = volume_db;
        }
    }

    /// Copy the harmonics stage's input and output from the next block on
    /// ([`Self::harmonics_tap`]); off by default. Real-time safe: a flag
    /// (the buffers are allocated at build); off, a block costs nothing.
    pub fn set_harmonics_tap(&mut self, on: bool) {
        self.pipeline.set_harmonics_tap(on);
    }

    /// The last block's tap ([`HarmonicsTap`]): `None` when the tap is off,
    /// there is no harmonics stage, or the last block did not run the stage
    /// (silence after a stall, an empty block).
    pub fn harmonics_tap(&self) -> Option<HarmonicsTap<'_>> {
        self.pipeline.harm_tap.as_ref().and_then(|t| t.view(0))
    }

    /// Applied configuration for the live tap. Clone the reference only while
    /// a tap is being queued so the analyser can read it after a chain swap.
    pub fn harmonics_tap_config(&self) -> &Arc<ChainConfig> {
        &self.config
    }

    pub fn try_new(spec: ChainSpec) -> Result<Self, ChainError> {
        Self::try_new_with_seed(
            spec,
            DEFAULT_SEED,
            None,
            None,
            crate::upsampling::design::budget::RATIONAL_SWAP_PIPELINES,
            None,
        )
    }

    /// [`Self::try_new`] with the measured responses a `binaural` crossfeed
    /// runs (loaded off the audio thread by the caller; `None` fails only
    /// when the config asks for them).
    pub fn try_new_with_binaural(
        spec: ChainSpec,
        binaural: Option<BinauralSet>,
    ) -> Result<Self, ChainError> {
        Self::try_new_with_seed(
            spec,
            DEFAULT_SEED,
            binaural.as_ref(),
            None,
            crate::upsampling::design::budget::RATIONAL_SWAP_PIPELINES,
            None,
        )
    }

    /// A resample-only playback chain uses the direct fractional path.
    pub fn try_new_resample_only(spec: ChainSpec) -> Result<Self, ChainError> {
        Self::try_new_with_seed(spec, DEFAULT_SEED, None, None, 0, None)
    }

    fn try_new_with_seed(
        spec: ChainSpec,
        seed: u64,
        binaural: Option<&BinauralSet>,
        speaker: Option<Speaker>,
        upsampler_pipelines: usize,
        codec_period: Option<usize>,
    ) -> Result<Self, ChainError> {
        Self::validate(&spec)?;
        let ratio = if spec.config.is_passthrough() {
            RateRatio::ONE
        } else {
            resolve_rate_ratio(spec.config.upsampler.target, spec.sample_rate)
        };
        if ratio.output_rate(spec.sample_rate).is_none() {
            return Err(ChainError::Upsampler(format!(
                "{} Hz x {ratio} is not a whole output rate",
                spec.sample_rate
            )));
        }
        let passthrough = spec.config.is_passthrough();
        let codec = codec::PreparedCodec::new(&spec, codec_period)?;
        let pipeline = Pipeline::new(
            &spec.config,
            spec.sample_rate,
            spec.channels,
            spec.max_block,
            spec.irs,
            ratio,
            binaural,
            speaker,
            upsampler_pipelines,
            codec,
        )?;
        // Cache this before worker attachment moves the stages into channel lanes.
        // Stored circuit models on fitted devices do not run a solver.
        let harmonics_uses_solver = pipeline
            .harmonics
            .as_ref()
            .is_some_and(|stage| stage.last_circuit().is_some());
        // A graph can contain multiple solver stages and fitted boundaries.
        let serial_harmonics_handover = harmonics_uses_solver;
        let has_source = pipeline.source.is_some();
        let output_rate = ratio
            .output_rate(spec.sample_rate)
            .unwrap_or(spec.sample_rate);
        let plain_dac = (!has_source)
            .then(|| dac::PlainDac::new(&spec.config.limiter, output_rate, spec.channels));
        // The noise shaper is chosen for the output (post-upsampling) rate.
        let quantizer = Quantizer::with_sample_rate(
            &spec.config.output,
            spec.channels,
            seed,
            ratio
                .output_rate(spec.sample_rate)
                .unwrap_or(spec.sample_rate),
        );
        let limiter = build_limiter(&spec.config, spec.sample_rate, spec.channels, ratio)?;
        Ok(Self {
            limiter,
            plain_dac,
            fall: crate::output::dac_headroom::SwitchFall::new(output_rate),
            config: Arc::new(spec.config),
            channels: spec.channels,
            sample_rate: spec.sample_rate,
            max_block: spec.max_block,
            ratio,
            passthrough,
            pipeline,
            quantizer,
            harmonics_uses_solver,
            serial_harmonics_handover,
            require_custom_worker: false,
            custom_worker_misses: 0,
            load_cal: Default::default(),
            load_gain: Default::default(),
            load_held: false,
            end_gain: has_source.then(|| {
                (
                    crate::level::gain::StereoGainRamp::unity(
                        ratio
                            .output_rate(spec.sample_rate)
                            .unwrap_or(spec.sample_rate),
                    ),
                    false,
                )
            }),
        })
    }

    fn validate(spec: &ChainSpec) -> Result<(), ChainError> {
        if spec.channels == 0 {
            return Err(ChainError::ZeroChannels);
        }
        if spec.channels > MAX_CHANNELS {
            return Err(ChainError::TooManyChannels {
                channels: spec.channels,
                max: MAX_CHANNELS,
            });
        }
        if spec.max_block == 0 {
            return Err(ChainError::ZeroBlock);
        }
        Ok(())
    }

    /// The configuration this chain was built from.
    pub fn upsampler_callback(&self) -> crate::upsampling::design::budget::Callback {
        self.pipeline.upsampler_callback
    }

    /// Identity of the prepared upsampler, including the route that built.
    pub fn upsampler_hash(&self) -> u64 {
        self.pipeline.upsampler_hash
    }

    pub fn swap_load(&self) -> f64 {
        self.pipeline.swap_load.share([self.uses_workers(), false])
    }

    pub fn set_callback_load(&mut self, load: SwapLoad) {
        self.pipeline.swap_load = load;
    }

    pub fn callback_projection(
        &self,
    ) -> (Option<f64>, Option<audivane_protocol::ipc::CpuStage>, bool) {
        self.pipeline
            .swap_load
            .projection([self.uses_workers(), false])
    }

    pub fn set_swap_load(&mut self, load: f64) {
        self.pipeline.swap_load = SwapLoad {
            base: load,
            ..Default::default()
        };
    }

    pub fn fractional_rung(&self) -> Option<u32> {
        self.pipeline.fractional_rung
    }

    pub fn config(&self) -> &ChainConfig {
        &self.config
    }

    /// Select the work cap used at the next block by any floor-rate Class AB stage.
    /// RT-safe. Returns whether the chain has an eligible stage.
    pub fn set_class_ab_work_cap(&mut self, mode: audivane_protocol::ipc::ClassAbWorkCap) -> bool {
        if let Some(level) = &mut self.pipeline.class_ab_work_cap {
            *level = mode;
            true
        } else {
            false
        }
    }

    pub fn stage_timing(&self) -> Option<StageTiming> {
        self.pipeline.stage_timing
    }

    /// Identifies the sole active custom stage until reset or live replacement.
    /// Zero means pressure cannot be attributed. Real-time safe.
    pub fn custom_hold_token(&self) -> u64 {
        self.pipeline
            .circuit_counts
            .as_ref()
            .map_or(0, |c| c.custom_hold_token())
    }

    /// The custom stage is held for local callback pressure. Real-time safe.
    pub fn custom_overload_held(&self) -> bool {
        self.pipeline
            .circuit_counts
            .as_ref()
            .is_some_and(|c| c.custom_overload_held())
    }

    /// Fade the identified stage to silence if still eligible. Real-time safe.
    pub fn hold_custom_overload(&self, token: u64) -> bool {
        self.pipeline
            .circuit_counts
            .as_ref()
            .is_some_and(|c| c.hold_custom_overload(token))
    }

    /// The circuits' clip and fallback totals since the build (`None`: no
    /// circuit). Real-time safe.
    pub fn circuit_totals(&self) -> Option<crate::harmonics::circuit::channel::CircuitTotals> {
        self.pipeline
            .circuit_counts
            .as_ref()
            .map(|counts| counts.totals())
    }

    /// Whether this chain is heard (default): a chain rendered only to be
    /// measured is not, and its custom circuits stay out of status.
    pub fn set_heard(&self, heard: bool) {
        if let Some(counts) = &self.pipeline.circuit_counts {
            counts.set_heard(heard);
        }
    }

    pub fn output_rate(&self) -> u32 {
        self.ratio
            .output_rate(self.sample_rate)
            .unwrap_or(self.sample_rate)
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    pub fn max_block(&self) -> usize {
        self.pipeline
            .overlap_block_frames()
            .unwrap_or(self.max_block)
    }

    /// The peak limiter stage, when the config enables one.
    pub fn limiter(&self) -> Option<&Limiter> {
        self.limiter.as_ref()
    }

    pub fn limiter_mut(&mut self) -> Option<&mut Limiter> {
        self.limiter.as_mut()
    }

    /// The input (graph) rate the chain was built for.
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Output rate / input rate (1 on the bypass path).
    pub fn ratio(&self) -> RateRatio {
        self.ratio
    }

    /// Output frames the next `process_f32*` call with `frames` input
    /// frames writes: `frames * ratio` for integer ratios, otherwise the
    /// count on the rational frame grid ([`RateRatio::frames_out`]).
    pub fn output_frames(&self, frames: usize) -> usize {
        if self.passthrough {
            frames
        } else {
            self.pipeline.output_frames(frames)
        }
    }

    /// Most output frames one call with `max_block` input frames can write.
    pub fn max_output_frames(&self) -> usize {
        self.ratio.max_frames_out(self.max_block())
    }

    /// Input frames processed, modulo `ratio.down`: where this chain is on
    /// the rational frame grid.
    pub fn input_pos(&self) -> u64 {
        self.pipeline.pos
    }
    /// Test support for the filter fingerprint tests
    /// (`tests/filter_fingerprints.rs`): the upsampler runtime this chain
    /// built (`None` when it does not upsample).
    #[doc(hidden)]
    pub fn upsampler_runtime_mut(&mut self) -> Option<&mut (dyn UpsamplerRuntime + 'static)> {
        self.pipeline.up.as_deref_mut()
    }

    pub fn latency_out_frames(&self) -> usize {
        if self.passthrough {
            0
        } else {
            self.pipeline.latency_out + self.limiter.as_ref().map_or(0, Stage::latency_frames)
        }
    }

    /// The convolution's own delay, input (graph-rate) frames: its IRs'
    /// bulk delay plus the convolver's partition block. 0 without
    /// convolution or on the passthrough path.
    pub fn conv_latency_frames(&self) -> usize {
        if self.passthrough {
            0
        } else {
            self.pipeline.conv_latency
        }
    }

    /// Output frames the chain still plays after its last input frame:
    /// [`Self::latency_out_frames`] plus a convolution IR's length (its
    /// output rings that long after its delay). The stream-end flush.
    pub fn tail_out_frames(&self) -> usize {
        if self.passthrough {
            0
        } else {
            self.pipeline.tail_out + self.limiter.as_ref().map_or(0, Stage::latency_frames)
        }
    }

    /// Output frames to allow for previous playback before a capped
    /// measurement. Includes EQ settling and the upsampler
    /// impulse beyond its delay, even after a filter state handover.
    pub fn pre_mute_out_frames(&self) -> usize {
        if self.passthrough {
            0
        } else {
            self.tail_out_frames()
                .saturating_add(self.pipeline.pre_mute_extra)
        }
    }

    /// Bytes of convolution state [`Self::inherit_filter_state`] would copy.
    pub fn conv_state_bytes(&self) -> usize {
        self.pipeline.conv_bytes
    }

    /// Output frames the convolution rings past the chain's latency (its
    /// IR, [`Self::tail_out_frames`] less [`Self::latency_out_frames`]): how
    /// long a fresh convolver takes to play its full response.
    pub fn conv_ring_frames(&self) -> usize {
        self.tail_out_frames()
            .saturating_sub(self.latency_out_frames())
    }

    /// Run the per-channel stages after crossfeed on `pool`'s workers (see
    /// the module docs, "Channel workers"). Off the audio thread (it
    /// allocates), before the chain's first block. Returns whether the
    /// chain now uses workers: not with one channel, on the passthrough
    /// path, without a worker, without per-channel work (unless a joint
    /// Harmonics stage has a split stereo chassis, or a fitted chassis
    /// with callbacks long enough to hand its right channel over, whose
    /// worker it then attaches), or with an upsampler that cannot split;
    /// it then runs exactly as before.
    pub fn attach_workers(&mut self, pool: &Arc<LanePool>) -> bool {
        !self.passthrough && self.pipeline.split(pool, true, true)
    }

    /// Attach a follower's own stereo pool, keeping shared-state
    /// Harmonics on the follower's audio thread.
    pub fn attach_follower_workers(
        &mut self,
        pool: &Arc<LanePool>,
        assigned: &Arc<std::sync::atomic::AtomicBool>,
    ) -> bool {
        if self.passthrough || self.channels() != 2 || !self.pipeline.split(pool, false, false) {
            return false;
        }
        if let Some(split) = &mut self.pipeline.split {
            split.follower = Some(tail::FollowerRender {
                assigned: Arc::clone(assigned),
                deadline: None,
                timed_out: false,
                incomplete: false,
            });
        }
        true
    }

    /// Begin a follower render, which may span several chain blocks.
    /// A window permits dispatch and bounds the wait for each block.
    pub fn set_follower_worker_window(&mut self, window: Option<std::time::Instant>) {
        if let Some(follower) = self
            .pipeline
            .split
            .as_mut()
            .and_then(|s| s.follower.as_mut())
        {
            follower.deadline = window.filter(|_| !follower.timed_out);
            follower.incomplete = false;
        }
    }

    /// Whether every block rendered since the caller set its worker window.
    pub fn follower_render_complete(&self) -> bool {
        self.pipeline
            .split
            .as_ref()
            .and_then(|split| split.follower.as_ref())
            .is_none_or(|follower| !follower.incomplete)
    }

    /// A retired follower chain can be freed once its lane has returned.
    pub fn follower_worker_pending(&self) -> bool {
        self.pipeline
            .split
            .as_ref()
            .is_some_and(|split| split.follower.is_some() && !split.all_idle())
    }

    /// A follower's lane panicked, so its chain cannot recover by waiting.
    pub fn follower_worker_poisoned(&self) -> bool {
        self.pipeline
            .split
            .as_ref()
            .is_some_and(|split| split.follower.is_some() && split.all_idle() && split.poisoned())
    }

    /// Overlap stereo upsampling and Harmonics using two upsampling workers.
    /// Harmonics with shared channel state runs as one stereo job on the
    /// audio thread. Call off the audio thread after attaching channel workers and before
    /// the first render. Adds a fixed delay of up to `block_frames` input
    /// frames (rounded up on the output grid). Read `max_block()` again:
    /// larger callbacks must be split into ordered chunks by the caller.
    pub fn enable_stage_overlap(&mut self, pool: &Arc<LanePool>, block_frames: usize) -> bool {
        self.pipeline
            .enable_stage_overlap(pool, block_frames.min(self.max_block))
    }

    pub fn uses_stage_overlap(&self) -> bool {
        self.stage_overlap_delay_out_frames() != 0
    }

    /// Fixed delay added by stage overlap, in output frames (0 if off).
    pub fn stage_overlap_delay_out_frames(&self) -> usize {
        self.pipeline
            .split
            .as_ref()
            .and_then(|s| s.overlap.as_ref())
            .map_or(0, overlap::StageOverlap::delay)
    }

    /// Main stereo playback only. A split for EQ or convolution alone is
    /// insufficient when the Harmonics graph still runs jointly. A joint
    /// line worker can decline a block and fall back to inline processing.
    pub fn custom_worker_attached(&self) -> bool {
        self.channels == 2
            && self.has_harmonics()
            && self.pipeline.harmonics.is_none()
            && self.pipeline.split.as_ref().is_some_and(|split| {
                !split.bare
                    && split.overlap.is_none()
                    && split.follower.is_none()
                    && split.lanes.len() == 2
                    && split.pool.is_started()
                    && !split.poisoned()
            })
    }

    /// Require an independent worker for the right channel during every
    /// render, including warm-up. Offline analyses need no such reservation.
    /// Never depend on an audible hold token to enforce this requirement.
    pub fn require_custom_worker(&mut self) {
        self.require_custom_worker = true;
        if !self.custom_worker_attached() {
            self.hold_custom_overload(self.custom_hold_token());
        }
    }

    /// The chain runs its per-channel stages on workers.
    pub fn uses_workers(&self) -> bool {
        self.pipeline.split.is_some()
    }

    /// This chain's worker deadline misses and over-budget inline
    /// fallbacks. Zero without workers.
    pub fn worker_late_blocks(&self) -> u64 {
        self.pipeline.late_blocks()
    }

    /// The word the final quantizer writes, bits.
    pub fn output_bits(&self) -> u32 {
        self.quantizer.bits()
    }

    /// True when the chain is configured for the bit-exact bypass path.
    /// Processing takes it when gain is settled at unity and input is transparent.
    ///
    /// The bypass is exactly transparent for inputs that originated as
    /// integers of 24 bits or less (what PipeWire's f32 carries without loss)
    /// written to a container with at least that many bits.
    pub fn is_bit_transparent(&self) -> bool {
        self.passthrough
    }

    /// The codec failed to produce a valid packet. Muted until a stream reset.
    pub fn codec_fault(&self) -> bool {
        self.pipeline.codec_fault
    }

    /// A new stream: [`Self::reset_to`] at 0, and the virtual DAC headroom
    /// store it uses forgets the music ([`crate::output::dac_headroom`]).
    pub fn reset(&mut self) {
        self.reset_to(0);
        self.pipeline.dac.reset();
    }

    /// [`Self::reset`], continuing the rational frame grid at `pos` input
    /// frames, so this chain writes the same output counts as another one
    /// that has processed `pos` frames (see [`Self::input_pos`]). Used when
    /// a chain joins a running stream next to another.
    pub fn reset_to(&mut self, pos: u64) {
        self.pipeline.reset_to(pos);
        if let Some(limiter) = &mut self.limiter {
            limiter.reset();
        }
        self.fall.clear();
        self.quantizer.reset();
    }
}

/// Dither seed used by default chains and tests. Use [`Chain::with_seed`]
/// to choose a different seed.
pub const DEFAULT_SEED: u64 = 0x5EED_0FA0_D100_0001;

impl Chain {
    /// Like [`Chain::new`], with an explicit quantizer seed.
    pub fn with_seed(spec: ChainSpec, seed: u64) -> Self {
        Self::try_new_with_seed(
            spec,
            seed,
            None,
            None,
            crate::upsampling::design::budget::RATIONAL_SWAP_PIPELINES,
            None,
        )
        .unwrap_or_else(|e| panic!("chain: {e}"))
    }
}

#[cfg(test)]
mod tests;
