#![cfg_attr(not(target_os = "wasi"), allow(dead_code))]
//! The local file player of the in-page engine.
//!
//! - [`model`]: queue, repeat/shuffle, seek mapping and the newline JSON
//!   control protocol (native-tested).
//! - [`feed`]: channel conversion, gapless/stream transitions, position as
//!   heard and the decode/write pump (native-tested).
//! - `service` (`wasm32-wasip1` only): the player control channel table and
//!   the feed thread writing into `SoftCore::global().writer(EP_DSP)`.

pub mod feed;
pub mod model;
mod render;
mod source;

#[cfg(target_os = "wasi")]
mod service;

#[cfg(target_os = "wasi")]
pub use service::start;
