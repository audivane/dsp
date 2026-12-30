//! The offline admission gate.
//!
//! In order, each failure a typed [`Reject`]:
//!
//! 1. **Structure**: every node connects to ground (no islands), every node
//!    has a DC return through resistors, inductors and voltage sources (the
//!    input source, the load when it conducts at DC, parts' linear elements
//!    and their declared DC paths count), and no loop is made of voltage
//!    sources and inductors alone.
//! 2. **Conditioning**: the run-rate MNA matrix, equilibrated, has a
//!    1-norm condition number under [`MAX_CONDITION`].
//! 3. **DC**: capped continuation finds and settles the operating point;
//!    every part is inside its ratings there.
//! 4. **Output DC**: at most [`MAX_OUTPUT_DC`] across the load at rest,
//!    after the run-rate settle.
//! 5. **Poles**: the tick map linearized at rest (the reactive histories,
//!    the load's sections and the parts' states, by central differences of
//!    the real solver) has spectral radius under `exp(`[`MAX_GROWTH`]`/rate)`,
//!    at the requested rate and double rate.
//! 6. **Renders** at both rates through a production [`Lane`]: silence,
//!    impulse, multitone, full-scale steps, overload and release. Any failed,
//!    runaway or skipped tick, an output beyond the deck's bound, drift at
//!    rest or unresolved ringing rejects. Bounded Expert playback may
//!    replace a pure convergence failure above the drive cap with a full
//!    protected stress suite. Release and validation failures still reject.
//! 7. **Response** at both rates, in the audio band only: assumes full input
//!    level up to [`SWEEP_TOP_HZ`] (20 kHz) and no further, since music
//!    carries little upper treble; playback's output ceiling and mandatory
//!    clamp cover anything above.
//!    The stability check (item 5) and the eigenvalues still cover the
//!    whole band. The same linearization, with the input and output,
//!    gives the small-signal gain. Candidate peaks are DC, the angle of
//!    every pole up to 20 kHz (from the eigenvalues of the tick map, so
//!    resonances below the grid or two in one grid bracket are found) and
//!    every local maximum of a log grid from [`SWEEP_LOW_HZ`] to 20 kHz,
//!    each refined by golden section within the band. A production lane
//!    then plays a sine at the declared input peak at the worst interior
//!    peak and at every peak whose small-signal output would exceed the
//!    bound, for five time constants of the poles nearby. When that
//!    cannot reach steady state within the probe's window, a small-signal
//!    prediction over the bound refuses. Last, a stepped sine at the input
//!    peak sweeps [`STEP_LOW_HZ`] to 20 kHz at 1/12 octave (plus the
//!    peaks in that band), phase continuous, each step five time
//!    constants of the rest poles nearby and at least 10 ms: it catches
//!    resonances that only drive exposes (a junction that conducts at
//!    rest and switches off for part of each cycle). Any failed, skipped
//!    or runaway tick refuses. Each rate's sweep plays whole on one lane
//!    (a split sweep's warm-up cannot know how long a large-signal state,
//!    a clamp holding a capacitor, takes to settle). Any output beyond
//!    [`MAX_OUTPUT_OVER_PEAK`] times the declared output peak refuses.
//!
//! **Admission is a screen, not a proof.** It plays a finite set of
//! signals at the declared level; music, other levels and other operating
//! points can still go beyond it (a drive-dependent resonance below the
//! sweep's step time, a level between the probes). Playback must keep an
//! independent output ceiling and a mandatory clamp; [`Admitted`] reports
//! what admission played ([`Admitted::output_peak`]) as the ceiling's
//! starting point, not as a guarantee.
//!
//! Requested rates are 44.1 or 48 kHz times a power of two, from
//! [`MIN_RATE`] to [`MAX_RATE`]. The render set, probes and sweep at both
//! rates may play at most [`MAX_TICKS`] solver ticks, checked before they
//! run; the whole job is also capped at [`JOB_SECONDS`] of wall clock (a
//! backstop), checked inside every rate-dependent loop. The lane
//! still validates every tick in playback.

use super::compile::{
    Compiled, DEADLINE_TICKS, Deadline, Plan, Rest, TerminalLoad, operating_point,
};
use super::deck::{Deck, Node, PartKind, on_nodes};
use super::lane::{Lane, LaneStats, TickKind};
use super::linalg::{eigenvalues, equilibrated_condition, spectral_radius, transfer};
use crate::Complex64;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
use crate::upsampling::design::budget::build_threads;
use std::f64::consts::TAU;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// The browser build's design budget: one thread. Custom circuits are
/// refused there before construction, so the gate never runs.
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
fn build_threads() -> usize {
    1
}

/// Largest equilibrated condition number of the run-rate MNA matrix.
pub const MAX_CONDITION: f64 = 1e12;
/// Largest output voltage at rest, V.
pub const MAX_OUTPUT_DC: f64 = 0.010;
/// Fastest tolerated growth of a linearized mode, 1/s (an e-fold per
/// second). Slower apparent growth is within the linearization's noise.
pub const MAX_GROWTH: f64 = 1.0;
/// Wall-clock cap on one admission, s: a backstop against a hang only.
/// [`MAX_TICKS`] decides, the same on every machine (at the fixtures'
/// slowest serial 1.7 us a tick, the budget is under 300 s on one thread).
pub const JOB_SECONDS: f64 = 600.0;
/// The most solver ticks admission plays: renders, probes and sweep at
/// both rates. Five times the fixtures' most (`set-spk` at 768 kHz, 31.8 M).
pub const MAX_TICKS: usize = 160_000_000;
/// The supported solver rates, Hz: the Standard tier to the Highest.
pub const MIN_RATE: f64 = 176_400.0;
pub const MAX_RATE: f64 = 768_000.0;
/// Largest output in the response probe over the declared output peak.
pub const MAX_OUTPUT_OVER_PEAK: f64 = 4.0;
/// The response search, probes and stepped sweep: lowest and highest
/// frequency, Hz. Admission assumes full input level up to 20 kHz only;
/// the playback ceiling and clamp cover the rest.
pub const SWEEP_LOW_HZ: f64 = 5.0;
pub const SWEEP_TOP_HZ: f64 = 20_000.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenderTest {
    Silence,
    Impulse,
    Multitone,
    Steps,
    Overload,
    /// Unbounded convergence failure on a driven sample above the Expert cap.
    Overdrive,
    Release,
    /// The response probe's sine at a resonance.
    Resonance,
    /// The large-signal stepped sine sweep.
    Sweep,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenderFault {
    /// A tick no attempt solved.
    Failed,
    /// A tick without credit.
    Skipped,
    /// A converged point outside the deck's bounds.
    Runaway,
    /// The output wanders from rest on silence or after release.
    Drift,
    /// The output still rings at the end of the window.
    Ringing,
}

/// Why a deck is not admitted.
#[derive(Clone, Debug, PartialEq)]
pub enum Reject {
    /// This deck exceeds the fixed playback kernel.
    OfflineOnly,
    /// The node does not connect to ground at all.
    Island {
        node: String,
    },
    /// The node has no DC return.
    FloatingDc {
        node: String,
    },
    /// The part closes a loop of voltage sources and inductors.
    SourceLoop {
        part: String,
    },
    Singular,
    IllConditioned {
        condition: f64,
    },
    /// The load could not be fitted at this rate.
    Load(String),
    NoOperatingPoint,
    NotSettled,
    Rating {
        part: String,
        reason: String,
    },
    OutputDc {
        volts: f64,
    },
    /// The rate is not 44.1 or 48 kHz times a power of two in
    /// [`MIN_RATE`]..=[`MAX_RATE`].
    Rate {
        rate: f64,
    },
    /// The linearized tick map's poles could not be found.
    Analysis {
        rate: f64,
    },
    Unstable {
        rate: f64,
        radius: f64,
    },
    /// The output at a resonance exceeds the bound: `peak_v` measured (or
    /// predicted by the small-signal `gain` when the probe could not
    /// resolve the build-up) against `bound_v`.
    Resonance {
        rate: f64,
        hz: f64,
        gain: f64,
        peak_v: f64,
        bound_v: f64,
    },
    Render {
        rate: f64,
        test: RenderTest,
        fault: RenderFault,
    },
    /// Admission would play more than [`MAX_TICKS`] solver ticks.
    Budget {
        ticks: usize,
    },
    Timeout,
    /// The caller cancelled the admission (a newer import, shutdown).
    Cancelled,
}

impl fmt::Display for Reject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let khz = |r: &f64| r / 1000.0;
        match self {
            Self::Island { node } => write!(f, "Node {node} is not connected to ground."),
            Self::FloatingDc { node } => write!(f, "Node {node} has no DC return."),
            Self::SourceLoop { part } => {
                write!(
                    f,
                    "{} closes a loop of sources and inductors.",
                    part.to_uppercase()
                )
            }
            Self::OfflineOnly => write!(
                f,
                "This deck exceeds the live circuit limits. Use Quick fit."
            ),
            Self::Singular => write!(f, "The circuit matrix is singular."),
            Self::IllConditioned { condition } => {
                write!(
                    f,
                    "The circuit matrix is ill-conditioned ({condition:.1e})."
                )
            }
            Self::Load(e) => write!(f, "The load cannot be modelled: {e}."),
            Self::NoOperatingPoint => write!(f, "No DC operating point."),
            Self::NotSettled => write!(f, "The operating point does not settle."),
            Self::Rating { part, reason } => write!(f, "{} {reason}.", part.to_uppercase()),
            Self::OutputDc { volts } => {
                write!(f, "Output sits at {:.1} mV DC, above 10 mV.", volts * 1e3)
            }
            Self::Rate { rate } => write!(
                f,
                "Custom circuits run at {:.1} to {:.0} kHz, 44.1 or 48 kHz times a power of \
                 two, not {rate} Hz.",
                khz(&MIN_RATE),
                khz(&MAX_RATE)
            ),
            Self::Unstable { rate, .. } => {
                write!(f, "No stable operating point at {:.1} kHz.", khz(rate))
            }
            Self::Analysis { rate } => write!(
                f,
                "The circuit's response could not be analysed at {:.1} kHz.",
                khz(rate)
            ),
            Self::Resonance {
                hz,
                peak_v,
                bound_v,
                ..
            } => write!(
                f,
                "A resonance at {hz:.0} Hz reaches {peak_v:.1} V at the input peak, above \
                 {bound_v:.1} V."
            ),
            Self::Render { rate, test, fault } => {
                write!(
                    f,
                    "{fault:?} in the {test:?} render at {:.1} kHz.",
                    khz(rate)
                )
            }
            Self::Budget { ticks } => write!(
                f,
                "Admission would play {:.1} M solver ticks, above the {:.1} M budget: the \
                 circuit's slow poles need long probes. Try a lower rate.",
                *ticks as f64 / 1e6,
                MAX_TICKS as f64 / 1e6
            ),
            Self::Timeout => write!(f, "Admission took too long."),
            Self::Cancelled => write!(f, "Admission was cancelled."),
        }
    }
}

impl std::error::Error for Reject {}

/// The response probe's worst resonance at one rate.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Response {
    /// Where the small-signal gain peaks, Hz.
    pub hz: f64,
    /// The small-signal gain there (output over input).
    pub gain: f64,
    /// The largest output deviation from rest a production lane played
    /// for a sine at the declared input peak, over every probed
    /// frequency, V.
    pub peak_v: f64,
    /// Ticks the probe played.
    pub ticks: usize,
    /// The largest output deviation from rest in the stepped sweep, V.
    pub sweep_peak_v: f64,
    /// Ticks the stepped sweep played.
    pub sweep_ticks: usize,
}

/// Per-rate results of an admitted deck.
#[derive(Clone, Debug)]
pub struct RateReport {
    pub rate: f64,
    /// Spectral radius of the linearized tick map.
    pub radius: f64,
    pub response: Response,
    /// The largest output deviation from rest over the render set
    /// (silence, impulse, multitone, steps, 4x overload and release), V.
    pub render_peak_v: f64,
    /// Over the render set, the response probes and the stepped sweep.
    pub stats: LaneStats,
}

#[derive(Clone, Debug)]
pub struct Admitted {
    /// Only true after both rates passed the entire bounded-drive suite.
    pub(crate) bounded: bool,
    /// The deck at the requested rate.
    pub compiled: Compiled,
    /// The deck at double rate.
    pub double: Compiled,
    pub condition: f64,
    pub reports: [RateReport; 2],
}

impl Admitted {
    pub fn lane(&self) -> Lane {
        Lane::new(&self.compiled)
    }

    /// The largest output the response probe and stepped sweep played
    /// at the declared input peak at either rate, V.
    pub fn probe_peak(&self) -> f64 {
        self.reports
            .iter()
            .map(|r| r.response.peak_v.max(r.response.sweep_peak_v))
            .fold(0.0, f64::max)
    }

    /// The largest output deviation from rest over the render set at
    /// either rate, V. The overload and step renders legitimately go
    /// beyond the probes: a playback ceiling must clear this.
    pub fn render_peak(&self) -> f64 {
        self.reports
            .iter()
            .map(|r| r.render_peak_v)
            .fold(0.0, f64::max)
    }

    /// Everything admission played, V: [`Self::probe_peak`] and
    /// [`Self::render_peak`]. Admission is a screen, not a proof: music
    /// can exceed it, so playback keeps its own ceiling and clamp.
    pub fn output_peak(&self) -> f64 {
        self.probe_peak().max(self.render_peak())
    }
}

/// `rate` and its double, if `rate` is supported.
fn rates(rate: f64) -> Result<[f64; 2], Reject> {
    let power_of_two = |k: f64| k.fract() == 0.0 && (k as u64).is_power_of_two();
    let supported = (MIN_RATE..=MAX_RATE).contains(&rate)
        && [44_100.0, 48_000.0].iter().any(|b| power_of_two(rate / b));
    let double = 2.0 * rate;
    if supported && double.is_finite() {
        Ok([rate, double])
    } else {
        Err(Reject::Rate { rate })
    }
}

/// Run the gate on a finished deck driving `load`, at solver rate `rate`,
/// the render set and response probe on the machine's design threads
/// ([`build_threads`]).
pub fn admit(deck: &Deck, load: &TerminalLoad, rate: f64) -> Result<Admitted, Reject> {
    admit_with(deck, load, rate, build_threads())
}

/// [`admit`], stopping with [`Reject::Cancelled`] soon after `cancel` is
/// set: every job on every worker checks it with the job deadline.
pub fn admit_cancellable(
    deck: &Deck,
    load: &TerminalLoad,
    rate: f64,
    cancel: &AtomicBool,
) -> Result<Admitted, Reject> {
    admit_until(
        deck,
        load,
        rate,
        build_threads(),
        Deadline::new(JOB_SECONDS, Some(cancel)),
    )
}

/// [`admit`] on `threads` workers. The verdict does not depend on them.
pub(super) fn admit_with(
    deck: &Deck,
    load: &TerminalLoad,
    rate: f64,
    threads: usize,
) -> Result<Admitted, Reject> {
    admit_until(deck, load, rate, threads, Deadline::new(JOB_SECONDS, None))
}

/// [`admit_with`] under `deadline`. A cancelled run is
/// [`Reject::Cancelled`] whichever refusal a worker reported first.
fn admit_until(
    deck: &Deck,
    load: &TerminalLoad,
    rate: f64,
    threads: usize,
    deadline: Deadline<'_>,
) -> Result<Admitted, Reject> {
    let result = admit_run(deck, load, rate, threads, deadline);
    if result.is_err() && deadline.cancelled() {
        return Err(Reject::Cancelled);
    }
    result
}

// An offline deck may also reach these public APIs directly. Reject it
// before any fixed-size DK scratch is populated.
fn check_playback_size(deck: &Deck) -> Result<(), Reject> {
    let s = deck.size();
    let max = if deck.uses_sparse() {
        super::Size::EXPERT
    } else {
        super::Size::LIMITS
    };
    if !s.fits(max) {
        return Err(Reject::OfflineOnly);
    }
    Ok(())
}

fn admit_run(
    deck: &Deck,
    load: &TerminalLoad,
    rate: f64,
    threads: usize,
    deadline: Deadline<'_>,
) -> Result<Admitted, Reject> {
    let [rate, double_rate] = rates(rate)?;
    check_playback_size(deck)?;
    let plan = Arc::new(Plan::new(deck));
    let fit = load.fit(1.0 / rate).map_err(Reject::Load)?;
    let g_dc = fit.dc_conductance();
    let (condition, mut compiled, mut double) = if !deck.uses_sparse() {
        structure(deck, g_dc > 1e-12)?;
        let condition = conditioning(&plan, fit.g0, rate)?;
        let rest = operating_point(&plan, g_dc, deadline)?;
        ratings(deck, &plan, &rest)?;
        let compiled = Compiled::new(plan.clone(), &rest, load, rate)?;
        let double = Compiled::new(plan, &rest, load, double_rate)?;
        (condition, compiled, double)
    } else {
        check_structure(deck, g_dc > 1e-12, true)?;
        let (rest, rest_out) =
            super::sparse_nodal::operating_point_sparse(deck, &plan, g_dc, deadline)?;
        let fit_half = fit.at_step(0.5 / rate).map_err(Reject::Load)?;
        let fit_dbl = load.fit(1.0 / double_rate).map_err(Reject::Load)?;
        let fit_dbl_half = fit_dbl.at_step(0.5 / double_rate).map_err(Reject::Load)?;
        let c1 = super::sparse_nodal::SparseCompiled::from_rest(
            plan.clone(),
            &rest,
            rest_out,
            fit,
            fit_half,
            rate,
        )?;
        let c2 = super::sparse_nodal::SparseCompiled::from_rest(
            plan,
            &rest,
            rest_out,
            fit_dbl,
            fit_dbl_half,
            double_rate,
        )?;
        let mut condition = 0.0_f64;
        for c in [&c1, &c2] {
            let value = c.jacobian_condition().ok_or(Reject::Singular)?;
            if !value.is_finite() || value > MAX_CONDITION {
                return Err(Reject::IllConditioned { condition: value });
            }
            condition = condition.max(value);
        }
        (
            condition,
            Compiled::from_sparse(c1),
            Compiled::from_sparse(c2),
        )
    };
    // The DC point is an equilibrium of the run-rate map too: check its
    // poles before settling, so a growing mode is named as such.
    let lin = [
        linearize(&compiled, deadline)?,
        linearize(&double, deadline)?,
    ];
    let radius = [poles(&lin[0], rate)?, poles(&lin[1], double_rate)?];
    compiled.settle(deadline)?;
    double.settle(deadline)?;
    if deck.uses_sparse() && double.rest_out.abs() > MAX_OUTPUT_DC {
        return Err(Reject::OutputDc {
            volts: double.rest_out,
        });
    }
    if compiled.rest_out.abs() > MAX_OUTPUT_DC {
        return Err(Reject::OutputDc {
            volts: compiled.rest_out,
        });
    }
    let bounded = deck.bounded();
    let reports = qualify(
        [&compiled, &double],
        &lin,
        radius,
        deadline,
        threads,
        bounded,
    )?;
    Ok(Admitted {
        bounded,
        compiled,
        double,
        condition,
        reports,
    })
}

/// Compile without the gate (DC continuation and settle only), for
/// offline references and benches of decks already admitted.
pub fn compile(deck: &Deck, load: &TerminalLoad, rate: f64) -> Result<Compiled, Reject> {
    let deadline = Deadline::new(JOB_SECONDS, None);
    let [rate, _] = rates(rate)?;
    check_playback_size(deck)?;
    if deck.uses_sparse() {
        return super::sparse_nodal::SparseCompiled::compile(deck, load, rate, deadline)
            .map(Compiled::from_sparse);
    }
    let plan = Arc::new(Plan::new(deck));
    let fit = load.fit(1.0 / rate).map_err(Reject::Load)?;
    let rest = operating_point(&plan, fit.dc_conductance(), deadline)?;
    let mut c = Compiled::new(plan, &rest, load, rate)?;
    c.settle(deadline)?;
    Ok(c)
}

struct Union(Vec<usize>);

impl Union {
    fn new(n: usize) -> Self {
        Self((0..n).collect())
    }
    fn find(&mut self, x: usize) -> usize {
        let mut r = x;
        while self.0[r] != r {
            r = self.0[r];
        }
        let mut x = x;
        while self.0[x] != r {
            let next = self.0[x];
            self.0[x] = r;
            x = next;
        }
        r
    }
    /// False if `a` and `b` were already joined.
    fn join(&mut self, a: usize, b: usize) -> bool {
        let (a, b) = (self.find(a), self.find(b));
        self.0[a] = b;
        a != b
    }
}

fn structure(deck: &Deck, load_conducts: bool) -> Result<(), Reject> {
    check_structure(deck, load_conducts, false)
}

pub(super) fn check_structure(deck: &Deck, load_conducts: bool, nodal: bool) -> Result<(), Reject> {
    let n = deck.nodes() + 1;
    let input = deck.input.node;
    let out = deck.output.node;
    let mut all = Union::new(n);
    let mut dc = Union::new(n);
    let mut sources = Union::new(n);
    all.join(input, 0);
    dc.join(input, 0);
    sources.join(input, 0);
    all.join(out, 0);
    if load_conducts {
        dc.join(out, 0);
    }
    for part in &deck.parts {
        let id = || part.id.clone();
        match &part.kind {
            &PartKind::R { a, b, .. } => {
                all.join(a, b);
                dc.join(a, b);
            }
            &PartKind::C { a, b, .. } => {
                all.join(a, b);
            }
            &PartKind::L { a, b, .. }
            | &PartKind::V {
                plus: a, minus: b, ..
            } => {
                all.join(a, b);
                dc.join(a, b);
                if !sources.join(a, b) {
                    return Err(Reject::SourceLoop { part: id() });
                }
            }
            &PartKind::I { from, to, .. } => {
                all.join(from, to);
            }
            &PartKind::Pot {
                top, wiper, bottom, ..
            } => {
                for (a, b) in [(top, wiper), (wiper, bottom)] {
                    all.join(a, b);
                    dc.join(a, b);
                }
            }
            PartKind::Device { nodes, model } => {
                use crate::harmonics::circuit::solver::dk::Elem;
                for &b in &nodes[1..] {
                    all.join(nodes[0], b);
                }
                for e in model.elements() {
                    match on_nodes(e, nodes) {
                        Elem::R(a, b, _) => {
                            dc.join(a, b);
                        }
                        Elem::C(..) => {}
                        Elem::L(a, b, _) => {
                            dc.join(a, b);
                            if !sources.join(a, b) {
                                return Err(Reject::SourceLoop { part: id() });
                            }
                        }
                    }
                }
                // The offline nodal Jacobian includes conducting channels.
                // An ideal tail can return through the channel, while a
                // floating gate or base still needs a separate bias path.
                if nodal {
                    match model.letter() {
                        'j' | 'm' | 'q' if nodes.len() == 3 => {
                            dc.join(nodes[0], nodes[2]);
                        }
                        'd' if nodes.len() == 2 => {
                            dc.join(nodes[0], nodes[1]);
                        }
                        _ => {}
                    }
                }
                for &(a, b) in model.dc_paths() {
                    dc.join(nodes[a], nodes[b]);
                }
            }
        }
    }
    let name = |node: Node| deck.node_name(node).to_string();
    for node in 1..n {
        if all.find(node) != all.find(0) {
            return Err(Reject::Island { node: name(node) });
        }
    }
    for node in 1..n {
        if dc.find(node) != dc.find(0) {
            return Err(Reject::FloatingDc { node: name(node) });
        }
    }
    Ok(())
}

/// The equilibrated condition number of the run-rate MNA matrix.
fn conditioning(plan: &Plan, load_g: f64, rate: f64) -> Result<f64, Reject> {
    let m = plan.nodes + plan.vsrc.len();
    let a = linear_matrix(plan, load_g, rate);
    let condition = equilibrated_condition(&a, m).ok_or(Reject::Singular)?;
    if condition > MAX_CONDITION {
        return Err(Reject::IllConditioned { condition });
    }
    Ok(condition)
}

/// The uncondensed MNA system, including ideal source currents. Sparse
/// admission adds the active device Jacobian at the accepted DC point.
pub(super) fn linear_matrix(plan: &Plan, load_g: f64, rate: f64) -> Vec<f64> {
    use crate::harmonics::circuit::solver::dk::Elem;
    let h = 1.0 / rate;
    let n = plan.nodes;
    let m = n + plan.vsrc.len();
    let mut a = vec![0.0; m * m];
    let mut stamp = |x: usize, y: usize, g: f64| {
        if x > 0 {
            a[(x - 1) * m + x - 1] += g;
        }
        if y > 0 {
            a[(y - 1) * m + y - 1] += g;
        }
        if x > 0 && y > 0 {
            a[(x - 1) * m + y - 1] -= g;
            a[(y - 1) * m + x - 1] -= g;
        }
    };
    for e in &plan.elems {
        match *e {
            Elem::R(x, y, r) => stamp(x, y, 1.0 / r),
            Elem::C(x, y, c) => stamp(x, y, 2.0 * c / h),
            Elem::L(x, y, l) => stamp(x, y, h / (2.0 * l)),
        }
    }
    stamp(plan.out, 0, load_g);
    for (s, &(x, y)) in plan.vsrc.iter().enumerate() {
        let r = n + s;
        if x > 0 {
            a[r * m + x - 1] += 1.0;
            a[(x - 1) * m + r] += 1.0;
        }
        if y > 0 {
            a[r * m + y - 1] -= 1.0;
            a[(y - 1) * m + r] -= 1.0;
        }
    }
    a
}

fn ratings(deck: &Deck, plan: &Plan, rest: &Rest) -> Result<(), Reject> {
    for s in plan.slots.iter() {
        let p = s.port..s.port + s.ports;
        s.model
            .rating(
                &rest.bank.v[p.clone()],
                &rest.bank.i[p],
                &rest.bank.state[s.state..s.state + s.states],
            )
            .map_err(|reason| Reject::Rating {
                part: deck.parts[s.part].id.clone(),
                reason,
            })?;
    }
    Ok(())
}

/// What stops a job early: the admission deadline, or a refusal by a job
/// earlier in the serial order (whose verdict wins regardless).
#[derive(Clone, Copy)]
struct Watch<'a> {
    deadline: Deadline<'a>,
    first: &'a AtomicUsize,
    order: usize,
}

impl Watch<'_> {
    fn check(&self) -> Result<(), Reject> {
        if self.deadline.passed() || self.first.load(Ordering::Relaxed) < self.order {
            Err(Reject::Timeout)
        } else {
            Ok(())
        }
    }
}

/// One independent piece of the render set and response probe at rate
/// `r` (0 the requested rate, 1 double).
#[derive(Clone, Copy, Debug)]
enum Job {
    Render(usize, RenderTest),
    /// The analysis's own verdict, computed before the jobs run.
    Analysis(usize),
    Probe(usize, usize),
    Sweep(usize),
}

enum Done {
    Render(LaneStats, f64),
    Analysis,
    Probe(LaneStats, f64, usize),
    Sweep(Swept),
}

/// The render set and the response probe at both rates on `threads`
/// workers. The jobs are independent: each render, each probe and each
/// rate's stepped sweep (whole) starts from rest on its own lane. The
/// jobs and their order depend on the deck and rate alone, never on
/// `threads`, so the verdict and every reported peak are the same on any
/// number of threads: the verdict is the first refusal in the serial
/// order (rate, renders, analysis, probes, sweep), and a job stops early
/// only for a refusal earlier in that order or a panic. One thread runs
/// the jobs inline in that order. More than [`MAX_TICKS`] in all refuses
/// before any job runs.
fn qualify(
    cs: [&Compiled; 2],
    lins: &[Linear; 2],
    radius: [f64; 2],
    deadline: Deadline<'_>,
    threads: usize,
    bounded: bool,
) -> Result<[RateReport; 2], Reject> {
    let analyses = [0, 1].map(|r| analyse(cs[r], &lins[r], deadline));
    let mut jobs: Vec<(Job, usize)> = Vec::new();
    // Every job but the sweep, with its cost in ticks.
    for (r, c) in cs.iter().enumerate() {
        for test in RENDERS {
            let runs = if bounded && test == RenderTest::Overload {
                1 + BOUNDED_TESTS.len()
            } else {
                1
            };
            jobs.push((
                Job::Render(r, test),
                runs * (render_seconds(test) * c.rate).ceil() as usize,
            ));
        }
        jobs.push((Job::Analysis(r), 0));
        if let Ok(a) = &analyses[r] {
            for j in 0..a.probes.len() {
                let n = a.probe_ticks(j, c.rate).unwrap_or(0);
                jobs.push((Job::Probe(r, j), n));
            }
        }
    }
    // The serial order: each rate's sweep after its probes.
    let mut ordered = Vec::with_capacity(jobs.len());
    for (r, analysis) in analyses.iter().enumerate() {
        ordered.extend(jobs.iter().filter(|j| job_rate(j.0) == r).copied());
        if let Ok(a) = analysis {
            ordered.push((Job::Sweep(r), a.steps.iter().map(|s| s.ticks).sum()));
        }
    }
    let jobs = ordered;
    let ticks: usize = jobs.iter().map(|j| j.1).sum();
    if ticks > MAX_TICKS {
        return Err(Reject::Budget { ticks });
    }
    let first = AtomicUsize::new(usize::MAX);
    for (i, (job, _)) in jobs.iter().enumerate() {
        if let Job::Analysis(r) = *job
            && analyses[r].is_err()
        {
            first.fetch_min(i, Ordering::Relaxed);
        }
    }
    let run = |i: usize| -> Result<Done, Reject> {
        let watch = Watch {
            deadline,
            first: &first,
            order: i,
        };
        let out = match jobs[i].0 {
            Job::Render(r, RenderTest::Overload) if bounded => {
                bounded_overload(cs[r], watch).map(|(s, p)| Done::Render(s, p))
            }
            Job::Render(r, test) => render(cs[r], test, watch).map(|(s, p)| Done::Render(s, p)),
            Job::Analysis(r) => analyses[r]
                .as_ref()
                .map(|_| Done::Analysis)
                .map_err(Clone::clone),
            Job::Probe(r, j) => {
                let a = analyses[r].as_ref().map_err(Clone::clone)?;
                probe(cs[r], a, j, watch).map(|(s, p, n)| Done::Probe(s, p, n))
            }
            Job::Sweep(r) => {
                let a = analyses[r].as_ref().map_err(Clone::clone)?;
                sweep(cs[r], a, watch).map(Done::Sweep)
            }
        };
        if out.is_err() {
            first.fetch_min(i, Ordering::Relaxed);
        }
        out
    };
    let mut done: Vec<Option<Result<Done, Reject>>> = (0..jobs.len()).map(|_| None).collect();
    let workers = threads.clamp(1, jobs.len().max(1));
    if workers == 1 {
        for (i, slot) in done.iter_mut().enumerate() {
            if first.load(Ordering::Relaxed) < i {
                break;
            }
            *slot = Some(run(i));
        }
    } else {
        // Longest first, for balance.
        let mut queue: Vec<usize> = (0..jobs.len()).collect();
        queue.sort_by_key(|&i| std::cmp::Reverse(jobs[i].1));
        let next = AtomicUsize::new(0);
        let slots: Vec<std::sync::Mutex<Option<Result<Done, Reject>>>> = (0..jobs.len())
            .map(|_| std::sync::Mutex::new(None))
            .collect();
        std::thread::scope(|s| {
            for _ in 0..workers {
                s.spawn(|| {
                    // A panicking worker stops the others; the scope then
                    // passes the panic on.
                    let _stop = StopOnPanic(&first);
                    while let Some(&i) = queue.get(next.fetch_add(1, Ordering::Relaxed)) {
                        if first.load(Ordering::Relaxed) < i {
                            continue;
                        }
                        let out = run(i);
                        *slots[i].lock().unwrap_or_else(|e| e.into_inner()) = Some(out);
                    }
                });
            }
        });
        for (slot, cell) in done.iter_mut().zip(slots) {
            *slot = cell.into_inner().unwrap_or_else(|e| e.into_inner());
        }
    }
    // The first refusal in the serial order; every job before it ran.
    let mut reports = [0, 1].map(|r| RateReport {
        rate: cs[r].rate,
        radius: radius[r],
        response: Response {
            hz: analyses[r].as_ref().map_or(0.0, |a| a.hz),
            gain: analyses[r].as_ref().map_or(0.0, |a| a.gain),
            peak_v: 0.0,
            ticks: 0,
            sweep_peak_v: 0.0,
            sweep_ticks: 0,
        },
        render_peak_v: 0.0,
        stats: LaneStats::default(),
    });
    for (i, out) in done.into_iter().enumerate() {
        let r = job_rate(jobs[i].0);
        let rep = &mut reports[r];
        match out {
            Some(Err(e)) => return Err(e),
            None => return Err(Reject::Timeout),
            Some(Ok(Done::Render(stats, peak))) => {
                rep.stats += stats;
                rep.render_peak_v = rep.render_peak_v.max(peak);
            }
            Some(Ok(Done::Analysis)) => {}
            Some(Ok(Done::Probe(stats, played, n))) => {
                rep.stats += stats;
                rep.response.peak_v = rep.response.peak_v.max(played);
                rep.response.ticks += n;
            }
            Some(Ok(Done::Sweep(swept))) => {
                rep.stats += swept.stats;
                rep.response.sweep_peak_v = swept.peaks.iter().fold(0.0, |a, &b| a.max(b));
                rep.response.sweep_ticks = jobs[i].1;
            }
        }
    }
    Ok(reports)
}

/// Sets the first-refusal order to 0 when its worker unwinds.
struct StopOnPanic<'a>(&'a AtomicUsize);

impl Drop for StopOnPanic<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.store(0, Ordering::Relaxed);
        }
    }
}

fn job_rate(job: Job) -> usize {
    match job {
        Job::Render(r, _) | Job::Analysis(r) | Job::Probe(r, _) | Job::Sweep(r) => r,
    }
}

/// The tick map linearized at rest by central differences of the real
/// solver: `x' = A x + b u`, `y = c x + d u` over [`Lane::read_state`]'s
/// coordinates, `u` the input and `y` the output.
struct Linear {
    n: usize,
    a: Vec<f64>,
    b: Vec<f64>,
    c: Vec<f64>,
    d: f64,
}

fn linearize(c: &Compiled, deadline: Deadline<'_>) -> Result<Linear, Reject> {
    let mut lane = Lane::new(c);
    lane.offline(200, 1e-13);
    let n = lane.state_len();
    let mut x0 = vec![0.0; n];
    let mut scale = vec![0.0; n];
    lane.read_state(&mut x0);
    lane.state_scales(&mut scale);
    // One tick from state `x` at input `u`: the output and the new state.
    let mut step = |x: &[f64], u: f64, y: &mut [f64]| {
        lane.reset();
        lane.write_state(x);
        let out = lane.tick(u).out.ok_or(Reject::NotSettled)?;
        lane.read_state(y);
        Ok::<f64, Reject>(out)
    };
    let (mut x, mut yp, mut ym) = (x0.clone(), vec![0.0; n], vec![0.0; n]);
    let mut lin = Linear {
        n,
        a: vec![0.0; n * n],
        b: vec![0.0; n],
        c: vec![0.0; n],
        d: 0.0,
    };
    for j in 0..n {
        if deadline.passed() {
            return Err(Reject::Timeout);
        }
        let eps = 1e-4 * (scale[j] + x0[j].abs());
        x.copy_from_slice(&x0);
        x[j] = x0[j] + eps;
        let op = step(&x, 0.0, &mut yp)?;
        x[j] = x0[j] - eps;
        let om = step(&x, 0.0, &mut ym)?;
        for r in 0..n {
            lin.a[r * n + j] = (yp[r] - ym[r]) / (2.0 * eps);
        }
        lin.c[j] = (op - om) / (2.0 * eps);
    }
    let eps = 1e-4 * c.plan.input.peak_v;
    let op = step(&x0, eps, &mut yp)?;
    let om = step(&x0, -eps, &mut ym)?;
    for r in 0..n {
        lin.b[r] = (yp[r] - ym[r]) / (2.0 * eps);
    }
    lin.d = (op - om) / (2.0 * eps);
    Ok(lin)
}

/// Spectral radius of the linearized tick map at rest.
fn poles(lin: &Linear, rate: f64) -> Result<f64, Reject> {
    let radius = spectral_radius(&lin.a, lin.n);
    if !(radius.is_finite() && radius.ln() * rate <= MAX_GROWTH) {
        return Err(Reject::Unstable { rate, radius });
    }
    Ok(radius)
}

/// Grid points per octave of the small-signal sweep.
const SWEEP_PER_OCTAVE: f64 = 24.0;
/// Golden-section steps refining each candidate peak (the bracket shrinks
/// to about 1e-9 of its width).
const SWEEP_REFINE: usize = 44;
/// The most candidate peaks the large-signal probe plays.
const PROBES: usize = 8;
/// Where the probe plays when the response has no resonance, Hz.
const PROBE_BAND: (f64, f64) = (20.0, 20_000.0);
/// The probe plays at least this long, s, and this many periods.
const PROBE_MIN_S: f64 = 0.01;
const PROBE_PERIODS: f64 = 3.0;
/// The probe plays at most this long, s; beyond it the small-signal
/// prediction decides.
const PROBE_MAX_S: f64 = 0.5;
/// The probe plays this many time constants of the nearby poles
/// (build-up to within 1%).
const PROBE_TAUS: f64 = 5.0;
/// The large-signal stepped sweep: points per octave and its lowest
/// frequency, Hz (it ends at [`SWEEP_TOP_HZ`]).
const STEPS_PER_OCTAVE: f64 = 12.0;
pub const STEP_LOW_HZ: f64 = 5.0;
/// Each step plays at least this long, s.
const STEP_MIN_S: f64 = 0.01;

/// A pole of the linearized tick map: its frequency, Hz, its decay time
/// constant, s (infinite on or outside the unit circle) and its
/// half-power width, Hz.
#[derive(Clone, Copy, Debug)]
struct Pole {
    hz: f64,
    tau: f64,
    width: f64,
}

/// The slowest time constant among the poles that shape the response at
/// `hz`: within twice their half-power width or a 1/24 octave of it.
fn tau_at(poles: &[Pole], hz: f64) -> f64 {
    poles
        .iter()
        .filter(|p| (p.hz - hz).abs() <= (2.0 * p.width).max(hz * (2f64.powf(1.0 / 24.0) - 1.0)))
        .map(|p| p.tau)
        .fold(0.0, f64::max)
}

/// A candidate peak of the small-signal gain.
#[derive(Clone, Copy, Debug)]
struct Peak {
    hz: f64,
    gain: f64,
    /// A maximum inside the band, not an edge (DC, Nyquist or the grid's
    /// ends).
    interior: bool,
}

/// Golden section for the largest `f` in `[lo, hi]`, starting from the
/// best known point `best`.
fn golden(f: &impl Fn(f64) -> f64, mut lo: f64, mut hi: f64, mut best: (f64, f64)) -> (f64, f64) {
    let phi = (5f64.sqrt() - 1.0) / 2.0;
    let mut x1 = hi - phi * (hi - lo);
    let mut x2 = lo + phi * (hi - lo);
    let (mut g1, mut g2) = (f(x1), f(x2));
    for _ in 0..SWEEP_REFINE {
        if g1 > g2 {
            hi = x2;
            (x2, g2) = (x1, g1);
            x1 = hi - phi * (hi - lo);
            g1 = f(x1);
        } else {
            lo = x1;
            (x1, g1) = (x2, g2);
            x2 = lo + phi * (hi - lo);
            g2 = f(x2);
        }
    }
    for (x, g) in [(x1, g1), (x2, g2)] {
        if g > best.1 {
            best = (x, g);
        }
    }
    best
}

/// Find the resonances of the small-signal response, choose the probes
/// and lay out the stepped sweep (module docs, item 7).
fn analyse(c: &Compiled, lin: &Linear, deadline: Deadline<'_>) -> Result<Analysis, Reject> {
    let rate = c.rate;
    let nyquist = rate / 2.0;
    // The gain at `theta` rad/tick.
    let at = |theta: f64| {
        let z = Complex64::from_polar(1.0, theta);
        transfer(&lin.a, &lin.b, &lin.c, lin.d, lin.n, z)
    };
    let gain = |hz: f64| at(TAU * hz / rate);
    let timeout = || deadline.passed();
    // The audio band's top (module docs, item 7), below Nyquist at every
    // supported rate.
    let top = SWEEP_TOP_HZ.min(0.9 * nyquist);
    let theta_top = TAU * top / rate;
    let poles: Vec<Pole> = eigenvalues(&lin.a, lin.n)
        .ok_or(Reject::Analysis { rate })?
        .into_iter()
        .filter(|p| p.im >= 0.0)
        .map(|p| {
            let r = p.norm();
            let tau = if r < 1.0 {
                -1.0 / (rate * r.ln())
            } else {
                f64::INFINITY
            };
            Pole {
                hz: p.arg() * rate / TAU,
                tau,
                width: 1.0 / (std::f64::consts::PI * tau),
            }
        })
        .collect();
    // DC is an edge; every pole's angle in the band is refined within a
    // few of its half-power widths (resonances below the grid or two in one
    // grid bracket), never past the band's top.
    let mut peaks = vec![Peak {
        hz: 0.0,
        gain: at(0.0),
        interior: false,
    }];
    for p in poles.iter().filter(|p| p.hz <= top) {
        if timeout() {
            return Err(Reject::Timeout);
        }
        let theta = TAU * p.hz / rate;
        let half = (4.0 * TAU * p.width / rate).max(1e-9);
        let (lo, hi) = ((theta - half).max(0.0), (theta + half).min(theta_top));
        let (theta, g) = golden(&at, lo, hi, (theta, at(theta)));
        let hz = theta * rate / TAU;
        peaks.push(Peak {
            hz,
            gain: g,
            interior: hz > 0.0 && hz < top,
        });
    }
    // A log grid from SWEEP_LOW_HZ to the band's top, every local maximum
    // refined in log frequency.
    let points = ((top / SWEEP_LOW_HZ).log2() * SWEEP_PER_OCTAVE).ceil() as usize;
    let mut grid = Vec::with_capacity(points + 1);
    for k in 0..=points {
        if k % 64 == 0 && timeout() {
            return Err(Reject::Timeout);
        }
        let hz = (SWEEP_LOW_HZ * 2f64.powf(k as f64 / SWEEP_PER_OCTAVE)).min(top);
        grid.push((hz, gain(hz)));
    }
    for k in 0..grid.len() {
        let g = grid[k].1;
        let left = if k > 0 {
            grid[k - 1].1
        } else {
            f64::NEG_INFINITY
        };
        let right = grid.get(k + 1).map_or(f64::NEG_INFINITY, |p| p.1);
        if !(g >= left && g >= right) {
            continue;
        }
        if timeout() {
            return Err(Reject::Timeout);
        }
        let (lo, hi) = (
            grid[k.saturating_sub(1)].0.ln(),
            grid[(k + 1).min(grid.len() - 1)].0.ln(),
        );
        let (x, g) = golden(&|x: f64| gain(x.exp()), lo, hi, (grid[k].0.ln(), g));
        peaks.push(Peak {
            hz: x.exp(),
            gain: g,
            interior: k > 0 && k + 1 < grid.len(),
        });
    }
    peaks.sort_by(|a, b| b.gain.total_cmp(&a.gain));
    let peak_in = c.plan.input.peak_v;
    let bound = MAX_OUTPUT_OVER_PEAK * c.plan.out_peak;
    // Play every peak, edges included, whose small-signal output exceeds
    // the bound, and the worst interior one. Without resonance, play the
    // audio band's maximum.
    let mut probes: Vec<(f64, f64)> = Vec::with_capacity(PROBES);
    let distinct = |probes: &[(f64, f64)], hz: f64| {
        probes
            .iter()
            .all(|p: &(f64, f64)| (p.0 - hz).abs() > 1e-3 * hz.max(1.0))
    };
    let mut interior = false;
    for p in &peaks {
        let over = p.gain * peak_in > bound;
        let first = p.interior && !interior;
        if (over || first) && distinct(&probes, p.hz) {
            if probes.len() == PROBES {
                // More resonances above the bound than the probe plays.
                return Err(Reject::Resonance {
                    rate,
                    hz: p.hz,
                    gain: p.gain,
                    peak_v: p.gain * peak_in,
                    bound_v: bound,
                });
            }
            probes.push((p.hz, p.gain));
        }
        interior |= p.interior;
    }
    if !interior {
        let band = grid
            .iter()
            .filter(|p| (PROBE_BAND.0..=PROBE_BAND.1).contains(&p.0))
            .max_by(|a, b| a.1.total_cmp(&b.1));
        probes.extend(band.copied());
    }
    // The stepped sweep's frequencies and ticks.
    let mut hz: Vec<f64> = (0..)
        .map(|k| STEP_LOW_HZ * 2f64.powf(k as f64 / STEPS_PER_OCTAVE))
        .take_while(|&hz| hz <= top)
        .collect();
    hz.extend(
        peaks
            .iter()
            .map(|p| p.hz)
            .filter(|&hz| hz >= STEP_LOW_HZ && hz <= top),
    );
    hz.sort_by(f64::total_cmp);
    hz.dedup_by(|a, b| (*a - *b).abs() <= 1e-3 * *b);
    // Each step's phase at its start continues the last.
    let mut phase = 0.0;
    let steps = hz
        .into_iter()
        .map(|hz| {
            let s = (PROBE_TAUS * tau_at(&poles, hz)).clamp(STEP_MIN_S, PROBE_MAX_S);
            let n = (s * rate).ceil() as usize;
            let step = Step {
                hz,
                ticks: n,
                gain: gain(hz),
                phase,
            };
            phase = (phase + TAU * hz / rate * n as f64) % TAU;
            step
        })
        .collect();
    Ok(Analysis {
        hz: peaks[0].hz,
        gain: peaks[0].gain,
        poles,
        probes,
        steps,
        peak_in,
        bound,
    })
}

/// One step of the stepped sweep.
#[derive(Clone, Copy, Debug)]
struct Step {
    hz: f64,
    ticks: usize,
    /// The small-signal gain at `hz`.
    gain: f64,
    /// The sine's phase at the step's first tick, rad.
    phase: f64,
}

/// The response probe's plan at one rate.
struct Analysis {
    /// The worst small-signal peak and its gain.
    hz: f64,
    gain: f64,
    poles: Vec<Pole>,
    /// Frequencies to play, Hz, and their small-signal gains.
    probes: Vec<(f64, f64)>,
    steps: Vec<Step>,
    peak_in: f64,
    bound: f64,
}

impl Analysis {
    /// Ticks probe `j` plays, or `None` when the prediction decides it.
    fn probe_ticks(&self, j: usize, rate: f64) -> Option<usize> {
        let (hz, g) = self.probes[j];
        let mut want = (PROBE_TAUS * tau_at(&self.poles, hz)).max(PROBE_MIN_S);
        if hz > 0.0 {
            want = want.max(PROBE_PERIODS / hz);
        }
        let decided = !g.is_finite() || (want > PROBE_MAX_S && g * self.peak_in > self.bound);
        (!decided).then(|| (want.min(PROBE_MAX_S) * rate).ceil() as usize)
    }
}

/// Play probe `j` at the declared input peak from rest: the lane's stats,
/// the largest |y - rest| and the ticks played.
fn probe(
    c: &Compiled,
    a: &Analysis,
    j: usize,
    watch: Watch,
) -> Result<(LaneStats, f64, usize), Reject> {
    let rate = c.rate;
    let (hz, g) = a.probes[j];
    let reject = |peak_v| Reject::Resonance {
        rate,
        hz,
        gain: g,
        peak_v,
        bound_v: a.bound,
    };
    let Some(n) = a.probe_ticks(j, rate) else {
        // Not finite, or not to steady state within the window: the
        // prediction decides.
        return Err(reject(if g.is_finite() {
            g * a.peak_in
        } else {
            f64::INFINITY
        }));
    };
    let mut lane = Lane::new(c);
    let rest = lane.rest_output();
    let w = TAU * hz / rate;
    let mut played = 0.0f64;
    for t in 0..n {
        if t % DEADLINE_TICKS == 0 {
            watch.check()?;
        }
        // At DC the "sine" is a step to the input peak.
        let x = if hz <= 0.0 { 1.0 } else { (w * t as f64).sin() };
        let tick = lane.tick(a.peak_in * x);
        match tick.out {
            Some(y) => played = played.max((y - rest).abs()),
            None => {
                return Err(Reject::Render {
                    rate,
                    test: RenderTest::Resonance,
                    fault: fault(tick.kind),
                });
            }
        }
    }
    if played > a.bound {
        return Err(reject(played));
    }
    Ok((lane.stats, played, n))
}

/// The stepped sweep (module docs, item 7): a sine at the input peak,
/// phase continuous from rest, up to [`SWEEP_TOP_HZ`]. The stats and each
/// step's largest |y - rest|.
fn sweep(c: &Compiled, a: &Analysis, watch: Watch) -> Result<Swept, Reject> {
    let rate = c.rate;
    let mut lane = Lane::new(c);
    let rest = lane.rest_output();
    let mut peaks = Vec::with_capacity(a.steps.len());
    for step in &a.steps {
        let w = TAU * step.hz / rate;
        let mut played = 0.0f64;
        for t in 0..step.ticks {
            if t % DEADLINE_TICKS == 0 {
                watch.check()?;
            }
            let tick = lane.tick(a.peak_in * (step.phase + w * t as f64).sin());
            match tick.out {
                Some(y) => played = played.max((y - rest).abs()),
                None => {
                    return Err(Reject::Render {
                        rate,
                        test: RenderTest::Sweep,
                        fault: fault(tick.kind),
                    });
                }
            }
        }
        if played > a.bound {
            return Err(Reject::Resonance {
                rate,
                hz: step.hz,
                gain: step.gain,
                peak_v: played,
                bound_v: a.bound,
            });
        }
        peaks.push(played);
    }
    Ok(Swept {
        stats: lane.stats,
        peaks,
    })
}

/// The sweep's result: [`sweep`].
struct Swept {
    stats: LaneStats,
    peaks: Vec<f64>,
}

fn fault(kind: TickKind) -> RenderFault {
    match kind {
        TickKind::Skipped => RenderFault::Skipped,
        TickKind::Runaway => RenderFault::Runaway,
        _ => RenderFault::Failed,
    }
}

/// Seconds of each render.
const SILENCE_S: f64 = 0.05;
const IMPULSE_S: f64 = 0.2;
const MULTITONE_S: f64 = 0.1;
const STEP_S: f64 = 0.05;
const OVERLOAD_S: f64 = 0.05;
const RELEASE_S: f64 = 0.3;
/// The overload drive over the declared input peak.
const OVERLOAD: f64 = 4.0;
/// The tail of an impulse response may keep this share of its peak.
const RINGING: f64 = 1e-3;

/// The render set, each render from rest with a fresh credit window.
const RENDERS: [RenderTest; 5] = [
    RenderTest::Silence,
    RenderTest::Impulse,
    RenderTest::Multitone,
    RenderTest::Steps,
    RenderTest::Overload,
];

/// Seconds a render plays (the overload includes its release).
fn render_seconds(test: RenderTest) -> f64 {
    match test {
        RenderTest::Silence => SILENCE_S,
        RenderTest::Impulse => IMPULSE_S,
        RenderTest::Multitone => MULTITONE_S,
        RenderTest::Steps => 3.0 * STEP_S,
        RenderTest::Overload => OVERLOAD_S + RELEASE_S,
        RenderTest::Overdrive | RenderTest::Release | RenderTest::Resonance | RenderTest::Sweep => {
            0.0
        }
    }
}

/// Run `x(t)` for `n` ticks, `|y - rest|` per tick into `dev`.
fn play(
    lane: &mut Lane,
    rate: f64,
    test: RenderTest,
    n: usize,
    x: &dyn Fn(usize) -> f64,
    dev: &mut Vec<f64>,
    watch: Watch,
) -> Result<(), Reject> {
    let rest = lane.rest_output();
    dev.clear();
    for t in 0..n {
        if t % DEADLINE_TICKS == 0 {
            watch.check()?;
        }
        let tick = lane.tick(x(t));
        match tick.out {
            Some(y) => dev.push((y - rest).abs()),
            None => {
                return Err(Reject::Render {
                    rate,
                    test,
                    fault: fault(tick.kind),
                });
            }
        }
    }
    Ok(())
}

/// Unity to the declared peak. The quadratic shoulder has unit slope at
/// its entrance and zero slope at 1.5 times peak, with a 1.25 plateau.
pub(super) const DRIVE_CAP: f64 = 1.25;

#[inline]
pub(super) fn bounded_drive(input: f64, peak: f64) -> f64 {
    if input.abs() <= peak {
        return input;
    }
    if !input.is_finite() {
        return 0.0;
    }
    let t = (input.abs() / peak - 1.0).min(0.5);
    (peak * (1.0 + t * (1.0 - t))).copysign(input)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stress {
    Unbounded,
    AtCap,
    Protected,
    Bursts,
    Steps,
}

const BOUNDED_TESTS: [Stress; 4] = [
    Stress::AtCap,
    Stress::Protected,
    Stress::Bursts,
    Stress::Steps,
];

/// Qualify the same candidate even when a client requests bounded mode
/// directly. Never inherit the incomplete results of a failed admission.
fn bounded_overload(c: &Compiled, watch: Watch) -> Result<(LaneStats, f64), Reject> {
    match overload(c, watch, Stress::Unbounded) {
        Ok(_)
        | Err(Reject::Render {
            test: RenderTest::Overdrive,
            fault: RenderFault::Failed,
            ..
        }) => {}
        Err(e) => return Err(e),
    }
    let mut total = LaneStats::default();
    let mut peak = 0.0f64;
    for test in BOUNDED_TESTS {
        let (stats, top) = overload(c, watch, test)?;
        total += stats;
        peak = peak.max(top);
    }
    Ok((total, peak))
}

fn failure_phase(
    phase: RenderTest,
    stress: Stress,
    drive: f64,
    peak: f64,
    tick: super::lane::Tick,
) -> RenderTest {
    if phase == RenderTest::Overload
        && stress == Stress::Unbounded
        && drive.abs() > DRIVE_CAP * peak
        && tick.kind == TickKind::Failed
        && tick.invalid == 0
        && tick.reason.is_none()
    {
        RenderTest::Overdrive
    } else {
        phase
    }
}

fn overload(c: &Compiled, watch: Watch, stress: Stress) -> Result<(LaneStats, f64), Reject> {
    let mut lane = Lane::new(c);
    let rate = c.rate;
    let peak = c.plan.input.peak_v;
    let samples = |s: f64| (s * rate).round() as usize;
    let over = samples(OVERLOAD_S);
    let release = samples(RELEASE_S);
    let w = TAU * 1000.0 / rate;
    let rest = lane.rest_output();
    let mut dev = Vec::with_capacity(over + release);
    let bound = c.plan.volt_bound();
    for t in 0..over + release {
        if t % DEADLINE_TICKS == 0 {
            watch.check()?;
        }
        let drive = if t >= over {
            0.0
        } else {
            let phase = w * t as f64;
            match stress {
                Stress::Unbounded => OVERLOAD * peak * phase.sin(),
                Stress::AtCap => DRIVE_CAP * peak * phase.sin(),
                Stress::Protected => bounded_drive(OVERLOAD * peak * phase.sin(), peak),
                Stress::Bursts if (t / samples(0.005)).is_multiple_of(2) => {
                    bounded_drive(16.0 * peak * (6.0 * phase).sin(), peak)
                }
                Stress::Bursts => 0.0,
                Stress::Steps => {
                    let sign = if (t / samples(0.005)).is_multiple_of(2) {
                        1.0
                    } else {
                        -1.0
                    };
                    bounded_drive(sign * 16.0 * peak, peak)
                }
            }
        };
        let tick = lane.tick(drive);
        let phase = if t < over {
            RenderTest::Overload
        } else {
            RenderTest::Release
        };
        let Some(y) = tick.out else {
            let test = failure_phase(phase, stress, drive, peak, tick);
            return Err(Reject::Render {
                rate,
                test,
                fault: fault(tick.kind),
            });
        };
        let d = (y - rest).abs();
        if !d.is_finite() || d > bound {
            return Err(Reject::Render {
                rate,
                test: phase,
                fault: RenderFault::Runaway,
            });
        }
        dev.push(d);
    }
    let window = samples(0.02);
    let mean = |s: &[f64]| s.iter().sum::<f64>() / s.len() as f64;
    let mid = over + release / 2;
    let d_mid = mean(&dev[mid - window..mid]);
    let d_end = mean(&dev[dev.len() - window..]);
    if d_end > MAX_OUTPUT_DC && d_end > 0.8 * d_mid {
        return Err(Reject::Render {
            rate,
            test: RenderTest::Release,
            fault: RenderFault::Drift,
        });
    }
    Ok((lane.stats, dev.into_iter().fold(0.0, f64::max)))
}

/// One render of the set (module docs, item 6) from rest: the lane's
/// stats and the largest |y - rest|.
fn render(c: &Compiled, test: RenderTest, watch: Watch) -> Result<(LaneStats, f64), Reject> {
    if test == RenderTest::Overload {
        return overload(c, watch, Stress::Unbounded);
    }
    let rate = c.rate;
    let peak = c.plan.input.peak_v;
    let mut lane = Lane::new(c);
    let samples = |s: f64| (s * rate).round() as usize;
    let fail = |test, fault| Reject::Render { rate, test, fault };
    let mut dev = Vec::new();
    match test {
        RenderTest::Silence => {
            play(
                &mut lane,
                rate,
                test,
                samples(SILENCE_S),
                &|_| 0.0,
                &mut dev,
                watch,
            )?;
            if dev.iter().any(|&d| d > MAX_OUTPUT_DC) {
                return Err(fail(test, RenderFault::Drift));
            }
        }
        RenderTest::Impulse => {
            let x = |t| if t == 0 { peak } else { 0.0 };
            play(
                &mut lane,
                rate,
                test,
                samples(IMPULSE_S),
                &x,
                &mut dev,
                watch,
            )?;
            let top = dev.iter().fold(0.0f64, |a, &b| a.max(b));
            let tail = &dev[dev.len() - samples(0.02)..];
            let rms = (tail.iter().map(|d| d * d).sum::<f64>() / tail.len() as f64).sqrt();
            if rms > (RINGING * top).max(1e-4) {
                return Err(fail(test, RenderFault::Ringing));
            }
        }
        RenderTest::Multitone => {
            // Nine tones from 31 Hz to 16 kHz with fixed phases, at the
            // input peak.
            let tones: Vec<(f64, f64)> = (0..9)
                .map(|j| {
                    let f = 31.25 * 2f64.powf(j as f64 * 9.0 / 8.0);
                    (TAU * f / rate, 1.7 * j as f64)
                })
                .collect();
            let mt = |t: usize| {
                tones
                    .iter()
                    .map(|&(w, ph)| (w * t as f64 + ph).sin())
                    .sum::<f64>()
            };
            let mut mt_peak = 0.0f64;
            for t in 0..samples(MULTITONE_S) {
                if t % DEADLINE_TICKS == 0 {
                    watch.check()?;
                }
                mt_peak = mt_peak.max(mt(t).abs());
            }
            let x = |t| peak * mt(t) / mt_peak;
            play(
                &mut lane,
                rate,
                test,
                samples(MULTITONE_S),
                &x,
                &mut dev,
                watch,
            )?;
        }
        RenderTest::Steps => {
            let step = samples(STEP_S);
            let x = |t| match t / step {
                0 => peak,
                1 => -peak,
                _ => 0.0,
            };
            play(&mut lane, rate, test, 3 * step, &x, &mut dev, watch)?;
        }
        RenderTest::Overload
        | RenderTest::Overdrive
        | RenderTest::Release
        | RenderTest::Resonance
        | RenderTest::Sweep => unreachable!("diagnostic phase, not a standalone render"),
    }
    let top = dev.iter().fold(0.0f64, |a, &b| a.max(b));
    Ok((lane.stats, top))
}

#[cfg(test)]
mod tests;
