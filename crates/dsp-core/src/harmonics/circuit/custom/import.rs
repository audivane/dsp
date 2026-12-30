//! Import: deck text to a checked draft, off the audio thread.
//!
//! [`import`] parses the text, builds the deck and runs the offline gate
//! ([`admit_cancellable`]) at the requested solver rate and double rate, under the
//! gate's own job deadline. Every problem comes back as a [`Diagnostic`]
//! with its line where it has one: parse and build errors from the
//! statement, gate refusals from the part or node they name.

use super::compile::TerminalLoad;
use super::deck::{OutputLevel, Size, SourceMap};
use super::gate::{
    Admitted, MAX_RATE, MIN_RATE, Reject, RenderFault, RenderTest, admit_cancellable,
};
use super::text::{Diagnostic, Parsed, parse};
use super::wire::wire_from_deck;
use crate::harmonics::circuit::resample::selected_rate;
use crate::harmonics::output_stage::Load;
use audivane_protocol::ipc::{
    CustomCircuitDraft, CustomCircuitSize, CustomDiagnostic, CustomGate, CustomResponse,
};
use audivane_protocol::{CircuitSolverRate, LoadRef, is_output_rate};
use std::sync::atomic::AtomicBool;

/// What the gate made of a draft.
#[derive(Debug)]
pub enum Gate {
    /// The text has errors; the gate did not run.
    NotRun,
    Admitted(Box<Admitted>),
    /// Expert check retained for Apply and local timing.
    Ready(std::sync::Arc<super::play::Ready>),
    /// Refused; the reason is also a diagnostic.
    Refused(Reject),
}

/// A checked draft.
#[derive(Debug)]
pub struct Draft {
    /// The deck and its source lines, when the text parsed and built.
    pub parsed: Option<Parsed>,
    /// The size against the limits, when the file was readable.
    pub size: Option<Size>,
    pub diagnostics: Vec<Diagnostic>,
    pub gate: Gate,
    /// The solver rate the gate ran at, Hz.
    pub rate: Option<f64>,
}

/// The load resistors `.out` may drive, Ohm: the range a stored load
/// accepts.
const LOAD_OHM: (f64, f64) = (0.1, 1e6);

/// What `.out` drives, from the protocol's load reference.
/// A resistor must lie in the range every stored load accepts.
pub fn terminal_load(load: &LoadRef) -> Result<TerminalLoad, String> {
    match load {
        LoadRef::Resistor { ohm } if (LOAD_OHM.0..=LOAD_OHM.1).contains(ohm) => {
            Ok(TerminalLoad::Resistor(*ohm))
        }
        LoadRef::Resistor { .. } => Err("the load resistor must be between 0.1 Ω and 1 MΩ".into()),
        other => Load::from_ref(other).map(TerminalLoad::Curve),
    }
}

/// The solver rate, Hz, a custom circuit runs at for `tier` at `output`
/// Hz. Custom circuits require Standard or higher.
pub fn solver_rate(output: f64, tier: CircuitSolverRate) -> Result<f64, String> {
    // Checked before the tier so a rate the engine never plays is not
    // reported as a solver rate.
    let dac = output.fract() == 0.0
        && (0.0..=f64::from(u32::MAX)).contains(&output)
        && is_output_rate(output as u32);
    if !dac {
        return Err(format!(
            "{output} Hz is not an output rate. Output rates are 44.1 or 48 kHz times a power of two, up to 3072 kHz."
        ));
    }
    // Auto starts and stops at Standard; the governor's reduced tier
    // never goes below the floor.
    let tier = match tier {
        CircuitSolverRate::Auto | CircuitSolverRate::Reduced => CircuitSolverRate::Standard,
        // Match output can land below Standard after a later output rate
        // change, so playback refuses it; the draft matches.
        CircuitSolverRate::Low | CircuitSolverRate::Output => {
            return Err(super::play::STANDARD_OR_HIGHER.into());
        }
        tier => tier,
    };
    let (standard, _) = selected_rate(output, CircuitSolverRate::Standard)?;
    let (rate, _) = selected_rate(output, tier)?;
    if rate < standard {
        return Err(super::play::STANDARD_OR_HIGHER.into());
    }
    // The rates the gate admits at: 44.1 or 48 kHz times a power of two,
    // Standard to Highest.
    let power_of_two = |k: f64| k.fract() == 0.0 && (k as u64).is_power_of_two();
    let supported = (MIN_RATE..=MAX_RATE).contains(&rate)
        && [44_100.0, 48_000.0].iter().any(|b| power_of_two(rate / b));
    if !supported {
        return Err(Reject::Rate { rate }.to_string());
    }
    Ok(rate)
}

/// `192` or `176.4`.
fn khz(rate: f64) -> String {
    format!("{}", (rate / 100.0).round() / 10.0)
}

/// A refusal worded for the draft: the gate's own wording, with the
/// render and stability faults spelled out.
pub(super) fn worded(reject: &Reject) -> String {
    match reject {
        Reject::Unstable { rate, .. } => {
            format!("No stable operating point at {} kHz.", khz(*rate))
        }
        Reject::Render { rate, test, fault } => {
            let what = match fault {
                RenderFault::Failed => "The solver fails",
                RenderFault::Skipped => "The solver runs out of its evaluation budget",
                RenderFault::Runaway => "The circuit runs away",
                RenderFault::Drift => "The output drifts from rest",
                RenderFault::Ringing => "The output keeps ringing",
            };
            let when = match test {
                RenderTest::Silence => "on silence",
                RenderTest::Impulse => "after an impulse",
                RenderTest::Multitone => "on a multitone",
                RenderTest::Steps => "on full-scale steps",
                RenderTest::Overload => "in overload",
                RenderTest::Overdrive => "above the bounded input range during overload",
                RenderTest::Release => "after overload",
                RenderTest::Resonance => "on a sine at its resonance",
                RenderTest::Sweep => "in the stepped sine sweep",
            };
            format!("{what} {when} at {} kHz.", khz(*rate))
        }
        other => other.to_string(),
    }
}

/// The line a gate refusal belongs to: the part or node it names.
fn refusal(reject: &Reject, source: &SourceMap) -> Diagnostic {
    let text = worded(reject);
    let (line, element, node) = match reject {
        Reject::Island { node } | Reject::FloatingDc { node } => {
            (source.node_line(node), None, Some(node.as_str()))
        }
        Reject::SourceLoop { part } | Reject::Rating { part, .. } => {
            (source.line(part), Some(part.as_str()), None)
        }
        _ => (None, None, None),
    };
    // "Line 5, node g has no DC return." keeps an element ID's case.
    let text = match (line, text.as_bytes()) {
        (Some(_), [first, second, ..]) if second.is_ascii_lowercase() => {
            format!("{}{}", first.to_ascii_lowercase() as char, &text[1..])
        }
        _ => text,
    };
    let mut d = Diagnostic::at(line, text);
    d.element = element.map(String::from);
    if let Some(node) = node {
        d = d.node(node);
    }
    d
}

/// Parse, build and gate `text` at solver rate `rate` ([`solver_rate`]),
/// driving the load `load` picks for the deck's output level.
/// Setting `cancel` stops the gate early with [`Reject::Cancelled`].
pub fn import(
    text: &str,
    rate: Result<f64, String>,
    load: impl FnOnce(OutputLevel) -> Result<TerminalLoad, String>,
    cancel: &AtomicBool,
) -> Draft {
    import_with(text, rate, load, cancel, None)
}

pub fn import_with(
    text: &str,
    rate: Result<f64, String>,
    load: impl FnOnce(OutputLevel) -> Result<TerminalLoad, String>,
    cancel: &AtomicBool,
    policy: Option<audivane_protocol::CustomCircuitExpert>,
) -> Draft {
    let result = match policy {
        None => parse(text),
        Some(mode) => super::text::parse_expert(text, mode),
    };
    let parsed = match result {
        Ok(parsed) => parsed,
        Err(e) => {
            return Draft {
                parsed: None,
                size: e.size,
                diagnostics: e.diagnostics,
                gate: Gate::NotRun,
                rate: None,
            };
        }
    };
    let size = Some(parsed.deck.size());
    let target = rate.and_then(|rate| {
        let load = load(parsed.deck.output().level)
            .map_err(|e| format!("The load cannot be modelled: {e}."))?;
        Ok((rate, load))
    });
    let (diagnostics, gate, rate) = match target {
        Err(e) => (vec![Diagnostic::at(None, e)], Gate::NotRun, None),
        Ok((rate, load)) if policy.is_some() => {
            match super::play::checked_import(&parsed.deck, &load, rate, cancel) {
                Ok(Ok(ready)) => (Vec::new(), Gate::Ready(ready), Some(rate)),
                Ok(Err(message)) => (vec![Diagnostic::at(None, message)], Gate::NotRun, None),
                Err(reject) => (
                    vec![refusal(&reject, &parsed.source)],
                    Gate::Refused(reject),
                    Some(rate),
                ),
            }
        }
        Ok((rate, load)) => match admit_cancellable(&parsed.deck, &load, rate, cancel) {
            Ok(admitted) => (Vec::new(), Gate::Admitted(Box::new(admitted)), Some(rate)),
            Err(reject) => (
                vec![refusal(&reject, &parsed.source)],
                Gate::Refused(reject),
                Some(rate),
            ),
        },
    };
    Draft {
        parsed: Some(parsed),
        size,
        diagnostics,
        gate,
        rate,
    }
}

pub fn wire_size(s: Size) -> CustomCircuitSize {
    let n = |x: usize| u32::try_from(x).unwrap_or(u32::MAX);
    CustomCircuitSize {
        nodes: n(s.nodes),
        nonlinear_ports: n(s.ports),
        reactives: n(s.reactives),
        sources: n(s.sources),
        parts: n(s.parts),
        couplings: n(s.couplings),
    }
}

/// Fit in isolation. The larger parser's deck never enters the live wire format.
/// Returned gain includes the load, so a second output divider would be wrong.
pub fn quick_draft(
    text: &str,
    load: impl FnOnce(OutputLevel) -> LoadRef,
    cancel: &AtomicBool,
) -> CustomCircuitDraft {
    use audivane_protocol::{HarmonicsInputJack, HarmonicsJackLevel, HarmonicsOutputJack};
    let mut reply = CustomCircuitDraft {
        machine_check: None,
        bounded_available: false,
        quick_fit: None,
        circuit: None,
        input: None,
        output: None,
        size: None,
        limits: wire_size(Size::OFFLINE),
        diagnostics: Vec::new(),
        gate: CustomGate::NotRun,
        cost: None,
    };
    let parsed = match super::text::parse_offline(text) {
        Ok(parsed) => parsed,
        Err(e) => {
            reply.size = e.size.map(wire_size);
            reply.diagnostics = e.diagnostics.iter().map(wire_diagnostic).collect();
            return reply;
        }
    };
    let deck = &parsed.deck;
    reply.size = Some(wire_size(deck.size()));
    let input = deck.input();
    let level = deck.output().level;
    let start = std::time::Instant::now();
    let stopped = || {
        cancel.load(std::sync::atomic::Ordering::Relaxed)
            || start.elapsed().as_secs_f64() >= super::JOB_SECONDS
    };
    let fit = super::quick_fit::fit(deck, &load(level), &stopped).and_then(|fit| {
        let peak = input.peak_v * 10_f64.powf(fit.gain_db / 20.0);
        let (lo, hi) = super::PEAK_VOLTS;
        if !(lo..=hi).contains(&peak) {
            return Err(
                "The measured output is outside the supported jack voltage range.".to_string(),
            );
        }
        Ok((fit, peak))
    });
    match fit {
        Ok((fit, peak)) => {
            reply.quick_fit = Some(Box::new(fit));
            reply.input = Some(HarmonicsInputJack {
                id: "in".into(),
                level: HarmonicsJackLevel::Line,
                nominal_peak_v: input.peak_v,
                impedance: LoadRef::Resistor { ohm: input.rin_ohm },
            });
            reply.output = Some(HarmonicsOutputJack {
                id: "out".into(),
                level: match level {
                    OutputLevel::Line => HarmonicsJackLevel::Line,
                    OutputLevel::Speaker => HarmonicsJackLevel::Speaker,
                },
                nominal_peak_v: peak,
                impedance_ohm: 0.0,
            });
        }
        Err(message) => reply
            .diagnostics
            .push(wire_diagnostic(&Diagnostic::at(None, message))),
    }
    reply
}

fn wire_diagnostic(d: &Diagnostic) -> CustomDiagnostic {
    CustomDiagnostic {
        line: d.line,
        element: d.element.clone(),
        node: d.node.clone(),
        message: d.message.clone(),
    }
}

impl Draft {
    /// The draft as the daemon replies it. The price stays absent until
    /// custom circuit playback measures it.
    pub fn to_wire(&self) -> CustomCircuitDraft {
        let stored = self
            .parsed
            .as_ref()
            .and_then(|p| wire_from_deck(&p.deck).ok());
        let (circuit, jacks) = match stored {
            Some((circuit, jacks)) => (Some(Box::new(circuit)), Some(jacks)),
            None => (None, None),
        };
        let report = |a: &Admitted, rate| CustomGate::Admitted {
            solver_rate_hz: rate,
            condition: a.condition,
            probe_peak_v: a.probe_peak(),
            output_peak_v: a.output_peak(),
            responses: a
                .reports
                .iter()
                .map(|r| CustomResponse {
                    solver_rate_hz: r.rate,
                    hz: r.response.hz,
                    gain: r.response.gain,
                    peak_v: r.response.peak_v,
                    sweep_peak_v: r.response.sweep_peak_v,
                })
                .collect(),
        };
        let gate = match (&self.gate, self.rate) {
            (Gate::Admitted(a), Some(rate)) => report(a, rate),
            (Gate::Ready(ready), Some(rate)) => report(&ready.admitted, rate),
            (Gate::Refused(_), Some(rate)) => CustomGate::Refused {
                solver_rate_hz: rate,
            },
            _ => CustomGate::NotRun,
        };
        CustomCircuitDraft {
            machine_check: None,
            bounded_available: self
                .parsed
                .as_ref()
                .is_some_and(|p| p.deck.expert() && !p.deck.bounded())
                && matches!(
                    self.gate,
                    Gate::Refused(Reject::Render {
                        test: RenderTest::Overdrive,
                        fault: RenderFault::Failed,
                        ..
                    })
                ),
            quick_fit: None,
            circuit,
            input: jacks.as_ref().map(|j| j.input.clone()),
            output: jacks.map(|j| j.output),
            size: self.size.map(wire_size),
            limits: wire_size(if self.parsed.as_ref().is_some_and(|p| p.deck.expert()) {
                Size::EXPERT
            } else {
                Size::LIMITS
            }),
            diagnostics: self.diagnostics.iter().map(wire_diagnostic).collect(),
            gate,
            cost: None,
        }
    }
}

#[cfg(test)]
mod tests;
