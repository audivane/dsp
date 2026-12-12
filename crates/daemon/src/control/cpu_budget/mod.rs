//! CPU admission for the upsampler: estimate what a design costs the audio
//! thread at the output rate it would run at, and refuse a new one this
//! machine cannot run in real time.
//!
//! The estimate is the design's own callback work
//! ([`audivane_dsp_core::upsampling::design::budget::Callback`]) priced with this machine's
//! measured rates for that kind of work ([`audivane_dsp_core::upsampling::cpu_bench`]),
//! times the channels and the pipelines running at once. Spectral and dot
//! rates depend on how much filter data each sweep touches (in cache or
//! streamed), so the benchmark measures several sizes and the estimate picks
//! the one for the design; loads are multiply-adds per second at the in-cache
//! dot rate. This module keeps what is machine-specific: the benchmark, the
//! sustained rate, the admission policy and its refusal.
//!
//! A design is admitted up to [`RT_BUDGET`]: the audio thread runs the rest
//! of the chain too, and a swap briefly runs two chains; what overloads
//! anyway goes to the fallback ([`super::overload`]).
//!
//! With channel workers on (`channel_workers`, the default), each channel's
//! upsampler runs on its own thread, so the load priced is the busiest
//! thread's ([`lanes`]); an A/B output compare's second quantizer stays on
//! the audio thread. Priced single-threaded when the workers could not
//! start, and on the master's conservative budget while a follower is
//! enabled. Followers have their own lane budget. [`thread_load`] is the
//! master figure for one filter, as
//! `check_design` and `upsampler_response` report it.
//!
//! A convolution filter matrix with a cross term runs whole on the audio
//! thread with the EQ before it (the lanes start at the upsampler): the
//! combined product with its transforms shared across entries
//! ([`audivane_dsp_core::upsampling::design::budget::matrix_convolution_secs_for_period`]),
//! plus the EQ's
//! sections on every channel
//! ([`audivane_dsp_core::upsampling::design::budget::biquad_secs`]), on top of that
//! thread's share of the upsamplers ([`room_convolution_load`]). Per-channel
//! convolution is priced on the busiest lane.
//!
//! The design workspace cap ([`init_design_workspace`]) is a quarter of the
//! total RAM within
//! [`audivane_dsp_core::upsampling::design::budget::DESIGN_WORKSPACE_FLOOR`] ..=
//! [`audivane_dsp_core::upsampling::design::budget::DESIGN_WORKSPACE_CEILING`], read at
//! start-up. Only client changes are admitted (`set_upsampler`, `set_config`,
//! `set_ab`, `set_convolution`, presets); the saved config at start is never
//! refused.
//!
//! The modules:
//!
//! - `machine`: the benchmark of this machine's rates, its RAM, the
//!   workspace cap and the budgets they set,
//! - `load`: what a chain costs the busiest thread,
//! - `cost`: a config's landings and their prices, the substitutes a rate
//!   falls back to,
//! - `plan`: the per-rate plan and its status rows,
//! - `admit`: the admission check and its refusals.

mod admit;
mod cost;
mod harmonics;
mod load;
mod machine;
mod plan;

#[cfg(test)]
mod tests;

pub use admit::{admit, admit_follower, refusal};
pub use cost::{
    Substitute, admission_case, design_fallbacks, design_substitute, fallback_upsamplers,
    landing_costs, played_at, worst_case,
};
pub use load::{
    Worst, binaural_load, lanes, room_convolution_load, second_quantizer_load, thread_load,
    upsampler_load,
};
pub use machine::{
    RT_BUDGET, engine_limits, init_design_workspace, machine, measured, sustained_macs, total_ram,
    warm,
};
pub use plan::{khz, plan_rates};

pub(crate) use cost::{callback_period, follower_landing_cost, realized_landing_cost};

pub(crate) use harmonics::add_prices as add_harmonics_prices;
#[cfg(test)]
pub(crate) use harmonics::seed_price as seed_harmonics_price;
