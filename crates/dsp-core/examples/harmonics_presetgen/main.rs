//! Offline harmonic-preset generator: device equations to Chebyshev tables.
//!
//! For each preset the static transfer curve is solved over the stated grid
//! swing, projected onto Chebyshev terms `T2..T9` with a DCT at Chebyshev
//! nodes, and normalised so the fundamental of a full-scale sine is 1. The
//! printed `h2..h9` values are then the signed levels in dBc at 0 dBFS (the
//! model is static: no frequency dependence). The levels at -6, -12 and -20
//! dBFS follow from the same table (parallel Chebyshev terms, linear path
//! calibrated for unit full-scale fundamental), so they check the level law
//! the engine will actually produce.
//!
//! Run:
//!
//! ```text
//! cargo run --release -p audivane-dsp-core --example harmonics_presetgen
//! cargo test -p audivane-dsp-core --example harmonics_presetgen
//! ```
//!
//! Output is JSON on stdout:
//!
//! ```text
//! { "schema": ..., "reference": ..., "conventions": ..., "presets": [ ... ] }
//! ```
//!
//! Signed dBc convention: amplitude `a_k = -sign(x) * 10^(-|x|/20)`; a negative
//! value is the same polarity as the fundamental, a positive value is inverted.
//! The values are floored at the engine's -120 dB minimum.
//!
//! Tube equations and parameters: Norman Koren, "Improved vacuum tube models
//! for SPICE simulations",
//! <https://www.normankoren.com/Audio/Tubemodspice_article.html>. The page
//! carries a copyright notice ("Images and text copyright (C) 2000-2012 by
//! Norman Koren") but states no licence or terms of use. Only the published
//! equations and numeric parameter values are used here, with attribution;
//! no text or images are copied.

mod clip_fit;
#[cfg(test)]
#[path = "../../tests/common/mod.rs"]
mod common;
mod devices;
mod json;
mod load_law;
mod presets;
mod projection;
#[cfg(test)]
mod tests;
#[cfg(test)]
use common::harmonics_wiring as wiring;

/// Highest harmonic order in a preset.
const ORDERS: usize = 9;

/// `load`: the load law ([`load_law`]); else the presets.
fn main() {
    if std::env::args().nth(1).as_deref() == Some("load") {
        print!("{}", load_law::emit());
    } else {
        print!("{}", json::emit_json(&presets::presets()));
    }
}
