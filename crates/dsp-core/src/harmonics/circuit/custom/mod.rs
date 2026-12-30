//! Custom circuits: a file-defined amplifier compiled onto the nodal DK
//! solver.
//!
//! A [`DeckBuilder`] builds a deck part by part with typed values and the
//! design's size limits (24 non-ground nodes, 8 nonlinear ports, 8 capacitors and
//! inductors, 8 sources with the input and load history, 64 parts, 10
//! device couplings); [`DeckBuilder::finish`] returns the immutable
//! [`Deck`]. [`admit`] runs the offline gate and returns the deck
//! [`Compiled`] at the requested and double rate, or a typed [`Reject`].
//! Each channel runs its own [`Lane`]: per tick, damped Newton on the
//! nonlinear ports with full residual checks, 32 evaluations for the full
//! step, 64 shared by a half-step retry, a 16-evaluation average over 128
//! ticks, and every trial validated in scratch before it commits.
//!
//! The deck's input is an ideal voltage source at the `.in` node (the
//! post-divider jack voltage); the output is the `.out` node's voltage
//! across the external load ([`TerminalLoad`]), which is fitted and stamped
//! at the output node as stock circuits stamp theirs. Volts in, volts out.
//!
//! Playback ([`play`]) wraps a lane for the audio thread: the jack
//! calibration, the output ceiling and clamp, the fault policy (hold,
//! fade, restore, latch) and the admission verdicts the daemon preflights.
//!
//! Nonlinear parts plug in through [`Model`] (see [`model`] for the adapter
//! contract). The adapters live in [`parts`]; the [`registry`] names every
//! model the file contract lists ([`ModelId`]) with its letter, terminals,
//! ports, factory, support status and wiring rules.

mod compile;
mod deck;
pub mod fixtures;
mod gate;
pub mod import;
mod lane;
mod linalg;
#[cfg(not(target_arch = "wasm32"))]
pub mod machine;
pub mod model;
pub mod offline;
pub mod parts;
pub mod play;
pub mod quick_fit;
#[cfg(any(test, feature = "custom-circuit-research"))]
pub mod reference;
pub mod registry;
mod sparse_nodal;
#[cfg(test)]
mod tests;
pub mod text;
pub mod wire;

pub use compile::{Compiled, TerminalLoad};
pub use deck::{
    BuildError, Deck, DeckBuilder, FARAD, HENRY, INPUT_OHM, Input, Line, MAX_AMPS, MAX_COUPLINGS,
    MAX_NODES, MAX_PARTS, MAX_PORTS, MAX_REACTIVES, MAX_SOURCES, MAX_VOLTS, OHM, Output,
    OutputLevel, PEAK_VOLTS, POT_FLOOR, Size, SourceMap,
};
pub use gate::{
    Admitted, JOB_SECONDS, MAX_CONDITION, MAX_GROWTH, MAX_OUTPUT_DC, MAX_OUTPUT_OVER_PEAK,
    MAX_RATE, MAX_TICKS, MIN_RATE, RateReport, Reject, RenderFault, RenderTest, Response,
    SWEEP_LOW_HZ, SWEEP_TOP_HZ, admit, admit_cancellable, compile,
};
pub use import::{Draft, Gate, import, solver_rate, terminal_load};
pub use lane::{
    AVERAGE_EVALS, Invalid, Lane, LaneStats, PAIR_EVALS, TICK_EVALS, Tick, TickKind, WINDOW_TICKS,
};
pub use model::Model;
pub use parts::bjt::{Bjt, BjtModel};
pub use parts::diode::{Diode, DiodeLaw};
pub use parts::mosfet::{Mosfet, MosfetModel};
pub use parts::pentode::Pentode;
pub use parts::triode::{Triode, TriodeModel};
pub use parts::xfmr::{Transformer, TransformerModel};
pub use parts::{bjt, jfet, mosfet, pentode, xfmr};
pub use registry::{ModelError, ModelId, Spec, Support, Wiring, lookup};
pub use text::{Diagnostic, ParseError, Parsed, parse, parse_offline, print};
pub use wire::{CustomModelRef, DeckJacks, WireError, deck_from_wire, install, wire_from_deck};
