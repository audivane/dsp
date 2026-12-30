//! Two three-stage class AB power amps. Reference is based on Self's 50 W emitter-follower
//! design (Electronics World, February 1994, Fig. 4). Vintage uses a
//! resistor-loaded Lin input stage. Feedback is taken
//! before the output coil. The two rail values are positive magnitudes.
//!
//! The output is in physical speaker volts. The intended input calibration
//! is 1.5 V peak for a full-scale sine, about 50 W into the 8 ohm nominal load.
//! Every transistor, including the Vbe multiplier, is in the nodal solve.
//! The tail and VAS supply transistors use a fixed bias reference with
//! finite output resistance and collector-junction compliance.

// Each module instantiates the same solver source with different array
// lengths and unrolled indices. Sharing one compiled module would erase
// these constants from the Newton loop.
#![allow(clippy::duplicate_mod)]

pub(in crate::harmonics::circuit) mod components;
#[cfg(all(test, feature = "qualification"))]
mod fallback_audit;
mod reference;
mod supply;
mod vintage;
use super::load::LoadFit;
use super::se_triode::Stats;
#[cfg(test)]
pub(super) use audivane_protocol::circuit::SS_FEEDBACK_REFERENCE as REFERENCE;
use audivane_protocol::circuit::{FeedbackAmpCircuit as Parts, FeedbackFrontEnd};
pub(super) use supply::Supply;
#[cfg(feature = "classab-research-solver")]
mod trace;
#[cfg(feature = "classab-research-solver")]
pub use trace::{TRACE_COLUMNS, take_trace};
pub(super) const ITER: usize = 16;
pub(super) const CLIP_ITER: usize = 64;
const OVERLOAD_ITER: usize = 12;
// Shorter than a 128-frame callback at the adaptive rates. Use a period
// that does not keep probing the same phase of a repeating input.
const NORMAL_RETRY_INTERVAL: u8 = 97;
const NORMAL_RETRY_PASSES: u8 = 2;
const SLEW_RETRY_ITER: usize = 7;
const RAIL_RESERVE: f64 = 64.0;
// A rail transition can borrow evaluations that the preceding samples
// left unused under the lane cap. The ledger holds at most this many.
pub(super) const BORROW_MAX: usize = 32;
// Borrowed evaluations first extend the Newton seed. The remainder is
// held back for the substep retry, which clipping entry needs.
const BORROW_EXTEND: usize = 16;
// Borrow only while the lane keeps this share of its credit reserve.
// Sustained clipping drains the credit, and borrowed work would turn
// its misses into credit skips sooner.
const BORROW_CREDIT_SHARE: f64 = 0.5;
// Release rate of the source drive peak follower: about 10 ms.
const DRIVE_PEAK_RELEASE: f64 = 100.0;
// A lane that skipped within this many fades is short of credit: its
// bounded render keeps following the estimate instead of crossfading into
// each short run of solves (each skip leaves the solved state a sample
// behind the source).
const CREDIT_SHORT_FADES: usize = 2;
const RELEASE_DRIVE: f64 = 0.7;
const CLIP_SOURCE_STEP: f64 = 0.16;
const FAST_RAIL_STEP: f64 = 0.75;
pub(super) const DRIVE_V: f64 = 1.5;
pub(super) const SPEAKER_V: f64 = 28.284271247461902;

#[derive(Clone, Debug)]
pub(crate) enum FeedbackAmp {
    Reference(Box<reference::FeedbackAmp>),
    Vintage(Box<vintage::FeedbackAmp>),
}
#[derive(Clone, Debug)]
pub(crate) enum Snapshot {
    Reference(reference::Snapshot),
    Vintage(vintage::Snapshot),
}

// Keep the topology match outside the specialized nodal solves.
macro_rules! dispatch {
    ($(
        $(#[$attr:meta])*
        fn $name:ident($receiver:ty $(, $arg:ident: $ty:ty)*) -> $ret:ty;
    )*) => {
        $(
            $(#[$attr])*
            #[inline]
            pub(super) fn $name(self: $receiver, $($arg: $ty),*) -> $ret {
                match self {
                    Self::Reference(amp) => amp.$name($($arg),*),
                    Self::Vintage(amp) => amp.$name($($arg),*),
                }
            }
        )*
    };
}

impl FeedbackAmp {
    pub(super) fn new_for_chassis(
        parts: Parts,
        load: &crate::harmonics::output_stage::Load,
        rate: f64,
        chassis_lanes: usize,
    ) -> Result<Self, String> {
        let load = LoadFit::new(load, 1.0, rate.recip())?;
        Self::new(parts, load, rate, chassis_lanes)
    }

    pub(super) fn new(
        parts: Parts,
        load: LoadFit,
        rate: f64,
        chassis_lanes: usize,
    ) -> Result<Self, String> {
        match parts.front_end {
            FeedbackFrontEnd::Reference => {
                reference::FeedbackAmp::new(parts, load, rate, chassis_lanes)
                    .map(Box::new)
                    .map(Self::Reference)
            }
            FeedbackFrontEnd::Vintage => {
                vintage::FeedbackAmp::new(parts, load, rate, chassis_lanes)
                    .map(Box::new)
                    .map(Self::Vintage)
            }
        }
    }

    pub(super) fn snapshot(&self) -> Snapshot {
        match self {
            Self::Reference(a) => Snapshot::Reference(a.snapshot()),
            Self::Vintage(a) => Snapshot::Vintage(a.snapshot()),
        }
    }
    pub(super) fn restore(&mut self, snapshot: &Snapshot) {
        match (self, snapshot) {
            (Self::Reference(a), Snapshot::Reference(s)) => a.restore(s),
            (Self::Vintage(a), Snapshot::Vintage(s)) => a.restore(s),
            _ => unreachable!("snapshot belongs to a different feedback topology"),
        }
    }
    pub(super) fn same_signal_state(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Reference(a), Self::Reference(b)) => a.same_signal_state(b),
            (Self::Vintage(a), Self::Vintage(b)) => a.same_signal_state(b),
            _ => false,
        }
    }
    pub(super) fn copy_signal_state(&mut self, other: &Self) {
        match (self, other) {
            (Self::Reference(a), Self::Reference(b)) => a.copy_signal_state(b),
            (Self::Vintage(a), Self::Vintage(b)) => a.copy_signal_state(b),
            _ => unreachable!("feedback lanes must have the same topology"),
        }
    }
    pub(super) fn stats(&self) -> Stats {
        match self {
            Self::Reference(a) => a.stats,
            Self::Vintage(a) => a.stats,
        }
    }
    pub(super) fn set_stats(&mut self, stats: Stats) {
        match self {
            Self::Reference(a) => a.stats = stats,
            Self::Vintage(a) => a.stats = stats,
        }
    }
    #[cfg(all(test, feature = "qualification"))]
    fn audit(&self) -> &fallback_audit::FallbackAudit {
        match self {
            Self::Reference(a) => &a.fallback_audit,
            Self::Vintage(a) => &a.fallback_audit,
        }
    }
    #[cfg(all(test, feature = "qualification"))]
    fn audit_mut(&mut self) -> &mut fallback_audit::FallbackAudit {
        match self {
            Self::Reference(a) => &mut a.fallback_audit,
            Self::Vintage(a) => &mut a.fallback_audit,
        }
    }
    dispatch! {
        #[cfg(feature = "offline-coupled-load")]
        fn coupled_idle_v(&Self) -> f64;
        #[cfg(feature = "offline-coupled-load")]
        fn coupled_trial(&mut Self, input: f64, j: f64, shared: bool) -> Option<f64>;
        fn mains_hz(&Self) -> f64;
        fn held(&Self) -> f64;
        fn set_playback_rate(&mut Self, output: f64, circuit: f64) -> ();
        fn overload_rendering(&Self) -> bool;
        fn heavy_rail_drive(&Self, input: f64, rails: Option<[f64; 2]>, overload_drive: f64) -> bool;
        fn adaptive_overload(&Self) -> bool;
        fn normal_retry_due(&Self) -> bool;
        fn begin_callback(&mut Self) -> ();
        #[cfg(test)]
        fn borrow_ledger(&Self) -> usize;
        fn lane_cap(&Self) -> usize;
        fn spend_credit(&mut Self, credit: f64, evaluations: usize) -> f64;
        fn tick_normalized(&mut Self, input: f64, external: Option<[f64; 2]>, cap: usize, work_limit: usize) -> (Option<f64>, usize, bool);
        fn skipped(&mut Self, input: f64, external: Option<[f64; 2]>) -> f64;
        fn rail(&Self) -> [f64; 2];
        #[cfg(test)]
        fn mains_phase(&Self) -> f64;
        fn draw(&Self) -> ([f64; 2], [f64; 2]);
        fn supply_mut(&mut Self) -> (&mut Supply, f64);
        fn advance_supply(&mut Self, draw: [f64; 2]) -> ();
        #[cfg(test)]
        fn tick(&mut Self, input: f64, external: Option<[f64; 2]>, cap: usize) -> (Option<f64>, usize);
    }
}
