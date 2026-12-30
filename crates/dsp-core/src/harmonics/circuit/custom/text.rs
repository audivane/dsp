//! Deck text: the file contract's parser and canonical printer.
//!
//! [`parse`] checks the file's size, line count and line length before it
//! reads a single statement, then maps each statement to one
//! [`DeckBuilder`] call, so every value and size rule stays in the
//! builder. The `.in` and `.out` statements are built first wherever they
//! appear, so a deck's node order is the same whether it came from text,
//! from [`print`]ed text or from the protocol. Every problem is a
//! [`Diagnostic`] carrying its line.
//!
//! [`print`] writes the canonical text: `.in`, `.out`, the parts in deck
//! order, `.end`, lower case, single spaces, each number the shortest
//! decimal that reads back to the same value. Parsing printed text gives
//! the same deck, and printing it again gives the same text.

use super::deck::{
    BuildError, Deck, DeckBuilder, GROUND, Line, OutputLevel, PartKind, Size, SourceMap,
};
use super::registry::{MODELS, ModelError, ModelId, lookup};
use std::collections::HashSet;
use std::fmt;

#[cfg(test)]
pub(crate) mod tests;

/// Largest file, bytes.
pub const MAX_BYTES: usize = 16 * 1024;
/// Most lines.
pub const MAX_LINES: usize = 256;
/// Longest line, bytes (without its line break).
pub const MAX_LINE_BYTES: usize = 256;
/// Most diagnostics one parse reports.
pub const MAX_DIAGNOSTICS: usize = 20;

/// One problem with a deck, worded for the user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diagnostic {
    /// The 1-based line it belongs to, if any.
    pub line: Option<Line>,
    /// The element ID (lower case, or `.in`, `.out`) it names, if any.
    pub element: Option<String>,
    /// The node it names, if any.
    pub node: Option<String>,
    /// The whole sentence, starting `Line N, ` when it has a line.
    pub message: String,
}

impl Diagnostic {
    pub(super) fn at(line: Option<Line>, message: impl fmt::Display) -> Self {
        let message = match line {
            Some(n) => format!("Line {n}, {message}"),
            None => message.to_string(),
        };
        Self {
            line,
            element: None,
            node: None,
            message,
        }
    }

    fn element(mut self, id: &str) -> Self {
        self.element = Some(id.into());
        self
    }

    pub(super) fn node(mut self, node: &str) -> Self {
        self.node = Some(node.into());
        self
    }
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

/// A parsed deck and where each statement came from.
#[derive(Clone, Debug)]
pub struct Parsed {
    pub deck: Deck,
    pub source: SourceMap,
}

/// Why text did not parse.
#[derive(Clone, Debug, PartialEq)]
pub struct ParseError {
    /// In line order (file-level problems first), at most
    /// [`MAX_DIAGNOSTICS`].
    pub diagnostics: Vec<Diagnostic>,
    /// The size the readable statements add up to; `None` when the file
    /// broke a file-level limit and nothing was read.
    pub size: Option<Size>,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (j, d) in self.diagnostics.iter().enumerate() {
            if j > 0 {
                f.write_str(" ")?;
            }
            write!(f, "{d}")?;
        }
        Ok(())
    }
}

impl std::error::Error for ParseError {}

/// A number token that is not a number in the file's notation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NumberError {
    Syntax,
    /// Letters after the number or its multiplier (`100kohm`, `1f`).
    Unit,
    Overflow,
    /// A nonzero number that rounds to zero or below the normal range.
    Underflow,
}

const MULTIPLIERS: [(&str, i64); 7] = [
    ("meg", 6),
    ("p", -12),
    ("n", -9),
    ("u", -6),
    ("m", -3),
    ("k", 3),
    ("g", 9),
];

/// A signed finite decimal with an optional exponent and an optional
/// multiplier (p, n, u, m, k, meg, g; case-insensitive, `M` is milli).
/// Returns the value and whether the multiplier was milli.
pub fn number(token: &str) -> Result<(f64, bool), NumberError> {
    let t = token.as_bytes();
    let mut k = 0;
    let negative = match t.first() {
        Some(b'-') => {
            k = 1;
            true
        }
        Some(b'+') => {
            k = 1;
            false
        }
        _ => false,
    };
    let digits = |k: &mut usize| {
        let start = *k;
        while *k < t.len() && t[*k].is_ascii_digit() {
            *k += 1;
        }
        &token[start..*k]
    };
    let int = digits(&mut k);
    let frac = if t.get(k) == Some(&b'.') {
        k += 1;
        digits(&mut k)
    } else {
        ""
    };
    if int.is_empty() && frac.is_empty() {
        return Err(NumberError::Syntax);
    }
    let mut exp: i64 = 0;
    if matches!(t.get(k), Some(b'e' | b'E')) {
        let save = k;
        k += 1;
        let sign = match t.get(k) {
            Some(b'-') => {
                k += 1;
                -1
            }
            Some(b'+') => {
                k += 1;
                1
            }
            _ => 1,
        };
        let e = digits(&mut k);
        if e.is_empty() {
            // `1e` or `1ex`: letters after the number.
            k = save;
        } else {
            // Far past any finite double either way; keeps the sum exact.
            exp = sign * e.parse::<i64>().unwrap_or(1_000_000).min(1_000_000);
        }
    }
    let rest = token[k..].to_ascii_lowercase();
    let mut milli = false;
    if !rest.is_empty() {
        let Some(&(suffix, e)) = MULTIPLIERS.iter().find(|(s, _)| rest.starts_with(s)) else {
            return Err(if rest.bytes().all(|b| b.is_ascii_alphabetic()) {
                NumberError::Unit
            } else {
                NumberError::Syntax
            });
        };
        let after = &rest[suffix.len()..];
        if !after.is_empty() {
            return Err(if after.bytes().all(|b| b.is_ascii_alphabetic()) {
                NumberError::Unit
            } else {
                NumberError::Syntax
            });
        }
        milli = suffix == "m";
        exp += e;
    }
    let int = if int.is_empty() { "0" } else { int };
    let frac = if frac.is_empty() { "0" } else { frac };
    let value: f64 = format!("{int}.{frac}e{exp}")
        .parse()
        .map_err(|_| NumberError::Syntax)?;
    let nonzero = int.bytes().chain(frac.bytes()).any(|b| b != b'0');
    if value.is_infinite() {
        return Err(NumberError::Overflow);
    }
    if nonzero && !value.is_normal() {
        return Err(NumberError::Underflow);
    }
    let value = if negative { -value } else { value };
    Ok((if value == 0.0 { 0.0 } else { value }, milli))
}

/// A value read from a token.
#[derive(Clone, Copy, Debug)]
struct Value {
    v: f64,
    /// Written with the milli multiplier (`1M` is 1 milli, not mega).
    milli: bool,
}

#[derive(Clone, Debug)]
enum Stmt {
    In {
        node: String,
        rin: Value,
        peak: Value,
    },
    Out {
        node: String,
        level: OutputLevel,
        peak: Value,
    },
    /// R, C, L, V, I: two nodes and one value.
    Two {
        letter: char,
        id: String,
        a: String,
        b: String,
        value: Value,
    },
    Pot {
        id: String,
        nodes: [String; 3],
        ohm: Value,
        fraction: Value,
    },
    Device {
        id: String,
        nodes: Vec<String>,
        model: ModelId,
        overrides: audivane_protocol::circuit::CustomOverrides,
    },
}

/// The grammar line of each element letter, for "expects" messages.
fn syntax(letter: char) -> Option<&'static str> {
    Some(match letter {
        'r' => "R… a b ohm",
        'c' => "C… a b farad",
        'l' => "L… a b henry",
        'v' => "V… plus minus DC volts",
        'i' => "I… from to DC amps",
        'p' => "P… top wiper bottom ohm fraction",
        'd' => "D… anode cathode silicon|tube",
        't' => "T… plate grid cathode high_mu|medium_mu|low_mu_power|otl_mu2",
        'u' => "U… plate grid screen cathode pp_pentode",
        'q' => "Q… collector base emitter small_n|small_p|driver_n|driver_p|power_n|power_p",
        'j' => "J… drain gate source jfet_n|jfet_p|j113_v1",
        'm' => "M… drain gate source class_a_n|class_a_p",
        'x' => "X… plate rail out 0 se_4k8",
        _ => return None,
    })
}

const LETTERS: &str = "R, C, L, V, I, P, D, T, U, Q, J, M or X";

/// An element ID as the user sees it.
fn shown(id: &str) -> String {
    if id.starts_with('.') {
        id.into()
    } else {
        id.to_ascii_uppercase()
    }
}

/// `a, b or c`.
fn either(items: &[&str]) -> String {
    match items {
        [] => String::new(),
        [one] => (*one).into(),
        [init @ .., last] => format!("{} or {last}", init.join(", ")),
    }
}

/// Models of `letter` worth suggesting for `token`: those sharing the most
/// words with it, else all of them.
fn suggest(letter: char, token: &str) -> String {
    let models: Vec<&str> = MODELS
        .iter()
        .filter(|s| s.letter == letter)
        .map(|s| s.token)
        .collect();
    let words: Vec<&str> = token
        .split(|c: char| c == '_' || c.is_ascii_digit())
        .filter(|w| w.len() >= 2)
        .collect();
    let alike = |w: &str, part: &str| {
        w == part || (w.len().min(part.len()) >= 3 && (w.starts_with(part) || part.starts_with(w)))
    };
    let score = |m: &str| {
        m.split('_')
            .filter(|part| words.iter().any(|w| alike(w, part)))
            .count()
    };
    let best = models.iter().map(|m| score(m)).max().unwrap_or(0);
    let picked: Vec<&str> = if best > 0 {
        models
            .iter()
            .copied()
            .filter(|m| score(m) == best)
            .collect()
    } else {
        models
    };
    either(&picked)
}

/// SI text for a range end: `1 pF`, `0.1 F`, `100 MΩ`.
fn si(v: f64, unit: &str) -> String {
    if v == 0.0 {
        return if unit.is_empty() {
            "0".into()
        } else {
            format!("0 {unit}")
        };
    }
    let a = v.abs();
    let (scale, prefix) = if (0.01..1000.0).contains(&a) || unit.is_empty() {
        (1.0, "")
    } else {
        [
            (1e9, "G"),
            (1e6, "M"),
            (1e3, "k"),
            (1.0, ""),
            (1e-3, "m"),
            (1e-6, "µ"),
            (1e-9, "n"),
            (1e-12, "p"),
        ]
        .into_iter()
        .find(|(s, _)| a >= *s * 0.9999)
        .unwrap_or((1e-12, "p"))
    };
    let m = v / scale;
    let m = (m * 1e4).round() / 1e4;
    if unit.is_empty() {
        format!("{m}")
    } else {
        format!("{m} {prefix}{unit}")
    }
}

fn unit_of(what: &str) -> &'static str {
    match what {
        "resistance" => "Ω",
        "capacitance" => "F",
        "inductance" => "H",
        "voltage" | "peak" => "V",
        "current" => "A",
        _ => "",
    }
}

/// A builder error worded for its statement. `milli` names the values
/// written with the milli multiplier.
fn build_message(err: &BuildError, milli: &[&str], first: Option<Line>) -> String {
    match err {
        BuildError::BadName { name } => {
            format!("{name:?} is not a valid name. Use 1 to 32 of a-z, 0-9 and _.")
        }
        BuildError::DuplicateId { id } => match first {
            Some(n) => format!("{} is already defined on line {n}.", shown(id)),
            None => format!("{} is defined twice.", shown(id)),
        },
        BuildError::OutOfRange {
            id, what, min, max, ..
        } => {
            let unit = unit_of(what);
            // A single-value part needs no field name.
            let field = if id.starts_with('.') || id.starts_with('p') {
                format!(" {what}")
            } else {
                String::new()
            };
            let hint = if milli.contains(what) {
                " M means milli; write meg for mega."
            } else {
                ""
            };
            format!(
                "{}{field} outside {} to {}.{hint}",
                shown(id),
                si(*min, unit),
                si(*max, unit)
            )
        }
        BuildError::Repeated { what } => match first {
            Some(n) => format!("a second {what} (the first is on line {n})."),
            None => format!("a second {what}."),
        },
        BuildError::Blocked { id, model, reason } => {
            format!("{} {model} is not available: {reason}.", shown(id))
        }
        BuildError::Wiring { id, reason } => format!("{} {reason}.", shown(id)),
        BuildError::Shorted { id } => format!("{} has both ends on one node.", shown(id)),
        BuildError::WrongLetter { id, letter } => {
            format!(
                "{} must start with {}.",
                shown(id),
                letter.to_ascii_uppercase()
            )
        }
        other => format!("{other}."),
    }
}

/// The size limits a builder error reports, by kind.
fn limit_kind(err: &BuildError) -> Option<usize> {
    Some(match err {
        BuildError::TooManyNodes { .. } => 0,
        BuildError::TooManyPorts { .. } => 1,
        BuildError::TooManyReactives { .. } => 2,
        BuildError::TooManySources { .. } => 3,
        BuildError::TooManyParts { .. } => 4,
        BuildError::TooManyCouplings { .. } => 5,
        _ => return None,
    })
}

fn limit_message(kind: usize, size: &Size, max: Size) -> String {
    match kind {
        0 => format!("{} nodes exceed {}.", size.nodes, max.nodes),
        1 => format!("{} nonlinear ports exceed {}.", size.ports, max.ports),
        2 => format!(
            "{} capacitors and inductors exceed {}.",
            size.reactives, max.reactives
        ),
        3 => format!(
            "{} sources with the input and load exceed {}.",
            size.sources, max.sources
        ),
        4 => format!("{} parts exceed {}.", size.parts, max.parts),
        _ => format!(
            "{} device couplings exceed {}.",
            size.couplings, max.couplings
        ),
    }
}

/// Running totals of everything readable, past the builder's limits, so a
/// limit error can say how far over the deck is.
#[derive(Default)]
struct Tally {
    nodes: HashSet<String>,
    internal: usize,
    size: Size,
}

impl Tally {
    fn node(&mut self, n: &str) {
        if n != GROUND && self.nodes.len() < 4 * MAX_LINES {
            self.nodes.insert(n.into());
        }
    }

    fn add(&mut self, stmt: &Stmt) {
        match stmt {
            Stmt::In { node, .. } | Stmt::Out { node, .. } => self.node(node),
            Stmt::Two { letter, a, b, .. } => {
                self.node(a);
                self.node(b);
                self.size.parts += 1;
                match letter {
                    'c' | 'l' => self.size.reactives += 1,
                    'v' | 'i' => self.size.sources += 1,
                    _ => {}
                }
            }
            Stmt::Pot { nodes, .. } => {
                nodes.iter().for_each(|n| self.node(n));
                self.size.parts += 1;
            }
            Stmt::Device { nodes, model, .. } => {
                nodes.iter().for_each(|n| self.node(n));
                self.size.parts += 1;
                let m = model.build();
                self.size.ports += m.ports().len();
                self.size.couplings += m.couplings().len();
                self.internal += m.internal_nodes().len();
                self.size.reactives += m
                    .elements()
                    .iter()
                    .filter(|e| !matches!(e, crate::harmonics::circuit::solver::dk::Elem::R(..)))
                    .count();
            }
        }
    }

    fn size(&self) -> Size {
        Size {
            nodes: self.nodes.len() + self.internal,
            // The input and the load history.
            sources: self.size.sources + 2,
            ..self.size
        }
    }
}

struct Reader {
    diagnostics: Vec<Diagnostic>,
}

impl Reader {
    fn error(&mut self, d: Diagnostic) {
        if self.diagnostics.len() < MAX_DIAGNOSTICS {
            self.diagnostics.push(d);
        }
    }

    fn value(&mut self, n: Line, id: &str, what: &str, token: &str) -> Option<Value> {
        if token.contains(['{', '}', '(', ')', '=', '\'', '*', '/']) {
            self.error(
                Diagnostic::at(
                    Some(n),
                    format!(
                        "{} {what} {token}: expressions are not supported.",
                        shown(id)
                    ),
                )
                .element(id),
            );
            return None;
        }
        match number(token) {
            Ok((v, milli)) => Some(Value { v, milli }),
            Err(e) => {
                let why = match e {
                    NumberError::Syntax => "is not a number.".to_string(),
                    NumberError::Unit => {
                        "has a unit. Write the number alone, for example 100k.".to_string()
                    }
                    NumberError::Overflow => "is too large.".to_string(),
                    NumberError::Underflow => "is too small.".to_string(),
                };
                self.error(
                    Diagnostic::at(Some(n), format!("{} {what} {token} {why}", shown(id)))
                        .element(id),
                );
                None
            }
        }
    }

    /// One statement's tokens (lower case, at least one).
    fn statement(&mut self, n: Line, t: &[String]) -> Option<Stmt> {
        let head = t[0].as_str();
        let expects = |r: &mut Self, id: &str, grammar: &str| {
            r.error(
                Diagnostic::at(Some(n), format!("{} expects {grammar}.", shown(id))).element(id),
            );
            None
        };
        if let Some(directive) = head.strip_prefix('.') {
            return match directive {
                "in" => {
                    if t.len() != 4 {
                        return expects(self, ".in", ".in node Rin_ohm peak_V");
                    }
                    let rin = self.value(n, ".in", "resistance", &t[2]);
                    let peak = self.value(n, ".in", "peak", &t[3]);
                    Some(Stmt::In {
                        node: t[1].clone(),
                        rin: rin?,
                        peak: peak?,
                    })
                }
                "out" => {
                    if t.len() != 4 {
                        return expects(self, ".out", ".out node line|speaker peak_V");
                    }
                    let level = match t[2].as_str() {
                        "line" => Some(OutputLevel::Line),
                        "speaker" => Some(OutputLevel::Speaker),
                        other => {
                            self.error(
                                Diagnostic::at(
                                    Some(n),
                                    format!(".out level {other} must be line or speaker."),
                                )
                                .element(".out"),
                            );
                            None
                        }
                    };
                    let peak = self.value(n, ".out", "peak", &t[3]);
                    Some(Stmt::Out {
                        node: t[1].clone(),
                        level: level?,
                        peak: peak?,
                    })
                }
                _ => {
                    self.error(Diagnostic::at(
                        Some(n),
                        format!(
                            "{head} is not supported. A deck has .in, .out, parts and a final .end."
                        ),
                    ));
                    None
                }
            };
        }
        if head.starts_with('+') {
            self.error(Diagnostic::at(
                Some(n),
                "continuation lines are not supported. Put each statement on one line.",
            ));
            return None;
        }
        if head.starts_with([';', '#', '$', '/']) {
            self.error(Diagnostic::at(
                Some(n),
                "comments are whole lines starting with *.",
            ));
            return None;
        }
        let id = head;
        let letter = id.chars().next().unwrap_or(' ');
        let Some(grammar) = syntax(letter) else {
            self.error(Diagnostic::at(
                Some(n),
                format!("{head} is not a part. Part IDs start with {LETTERS}."),
            ));
            return None;
        };
        let element = |r: &mut Self, message: String| {
            r.error(Diagnostic::at(Some(n), message).element(id));
        };
        match letter {
            'r' | 'c' | 'l' => {
                if t.len() != 4 {
                    return expects(self, id, grammar);
                }
                let what = match letter {
                    'r' => "resistance",
                    'c' => "capacitance",
                    _ => "inductance",
                };
                let value = self.value(n, id, what, &t[3])?;
                Some(Stmt::Two {
                    letter,
                    id: id.into(),
                    a: t[1].clone(),
                    b: t[2].clone(),
                    value,
                })
            }
            'v' | 'i' => {
                if t.len() != 5 {
                    return expects(self, id, grammar);
                }
                if t[3] != "dc" {
                    element(
                        self,
                        format!("{} must be DC, written {grammar}.", shown(id)),
                    );
                    return None;
                }
                let what = if letter == 'v' { "voltage" } else { "current" };
                let value = self.value(n, id, what, &t[4])?;
                Some(Stmt::Two {
                    letter,
                    id: id.into(),
                    a: t[1].clone(),
                    b: t[2].clone(),
                    value,
                })
            }
            'p' => {
                if t.len() != 6 {
                    return expects(self, id, grammar);
                }
                let ohm = self.value(n, id, "resistance", &t[4]);
                let fraction = self.value(n, id, "fraction", &t[5]);
                Some(Stmt::Pot {
                    id: id.into(),
                    nodes: [t[1].clone(), t[2].clone(), t[3].clone()],
                    ohm: ohm?,
                    fraction: fraction?,
                })
            }
            _ => {
                // Every model of a letter has the same terminals.
                let terminals = MODELS
                    .iter()
                    .find(|s| s.letter == letter)
                    .map_or(0, |s| s.terminals.len());
                if t.len() < terminals + 2
                    || (t.len() > terminals + 2 && !matches!(letter, 'j' | 'q' | 'm'))
                {
                    return expects(self, id, grammar);
                }
                let token = t[terminals + 1].as_str();
                match lookup(letter, token) {
                    Ok(model) => {
                        let mut overrides = audivane_protocol::circuit::CustomOverrides::default();
                        for pair in &t[terminals + 2..] {
                            let Some((key, raw)) = pair.split_once('=') else {
                                return expects(self, id, grammar);
                            };
                            let value = self.value(n, id, key, raw)?.v;
                            let slot = match key {
                                "idss" => &mut overrides.idss,
                                "vp" => &mut overrides.vp,
                                "lambda" => &mut overrides.lambda,
                                "cgs" => &mut overrides.cgs,
                                "cgd" => &mut overrides.cgd,
                                "bf" => &mut overrides.bf,
                                "k" => &mut overrides.k,
                                "vt" => &mut overrides.vt,
                                _ => {
                                    self.error(
                                        Diagnostic::at(
                                            Some(n),
                                            format!("{id} unknown override {key}."),
                                        )
                                        .element(id),
                                    );
                                    return None;
                                }
                            };
                            if slot.replace(value).is_some() {
                                self.error(
                                    Diagnostic::at(
                                        Some(n),
                                        format!("{id} repeated override {key}."),
                                    )
                                    .element(id),
                                );
                                return None;
                            }
                        }
                        Some(Stmt::Device {
                            overrides,
                            id: id.into(),
                            nodes: t[1..=terminals].to_vec(),
                            model,
                        })
                    }
                    Err(ModelError::Unknown { .. }) => {
                        let other = MODELS
                            .iter()
                            .find(|s| s.token == token)
                            .map(|s| {
                                format!(" {token} is a {} model.", s.letter.to_ascii_uppercase())
                            })
                            .unwrap_or_default();
                        element(
                            self,
                            format!(
                                "{} unknown model.{other} Try {}.",
                                shown(id),
                                suggest(letter, token)
                            ),
                        );
                        None
                    }
                    Err(ModelError::Blocked { token, reason }) => {
                        element(
                            self,
                            format!("{} {token} is not available: {reason}.", shown(id)),
                        );
                        None
                    }
                }
            }
        }
    }
}

/// The file-level limits and character rules, checked on the raw bytes
/// before anything is read. Returns the lines.
fn lines(text: &str) -> Result<Vec<&str>, Diagnostic> {
    if text.len() > MAX_BYTES {
        return Err(Diagnostic::at(
            None,
            format!(
                "The file is {} bytes. The limit is 16 KiB ({MAX_BYTES} bytes).",
                text.len()
            ),
        ));
    }
    let body = text.strip_suffix('\n').unwrap_or(text);
    let count = if text.is_empty() {
        0
    } else {
        body.split('\n').count()
    };
    if count > MAX_LINES {
        return Err(Diagnostic::at(
            None,
            format!("The file has {count} lines. The limit is {MAX_LINES}."),
        ));
    }
    let mut out = Vec::with_capacity(count);
    if text.is_empty() {
        return Ok(out);
    }
    for (j, line) in body.split('\n').enumerate() {
        let n = j as Line + 1;
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.len() > MAX_LINE_BYTES {
            return Err(Diagnostic::at(
                Some(n),
                format!(
                    "the line is {} bytes. The limit is {MAX_LINE_BYTES}.",
                    line.len()
                ),
            ));
        }
        if !line.is_ascii() {
            return Err(Diagnostic::at(
                Some(n),
                "the line has a character outside ASCII.",
            ));
        }
        if line.bytes().any(|b| b.is_ascii_control() && b != b'\t') {
            return Err(Diagnostic::at(Some(n), "the line has a control character."));
        }
        out.push(line);
    }
    Ok(out)
}

/// Parse deck text into a finished [`Deck`] and its [`SourceMap`].
pub fn parse(text: &str) -> Result<Parsed, ParseError> {
    parse_with(text, DeckBuilder::new())
}

/// Parse a deck using the larger offline renderer limits.
pub fn parse_offline(text: &str) -> Result<Parsed, ParseError> {
    parse_with(text, DeckBuilder::offline())
}

/// Explicit native Expert request. The text itself never opts in.
pub fn parse_expert(
    text: &str,
    policy: audivane_protocol::CustomCircuitExpert,
) -> Result<Parsed, ParseError> {
    parse_with(text, DeckBuilder::expert(policy))
}

fn parse_with(text: &str, mut builder: DeckBuilder) -> Result<Parsed, ParseError> {
    let lines = lines(text).map_err(|d| ParseError {
        diagnostics: vec![d],
        size: None,
    })?;
    let mut reader = Reader {
        diagnostics: Vec::new(),
    };
    let mut stmts: Vec<(Line, Stmt)> = Vec::new();
    let mut end: Option<Line> = None;
    let mut tally = Tally::default();
    for (j, line) in lines.iter().enumerate() {
        let n = j as Line + 1;
        let tokens: Vec<String> = line
            .split_ascii_whitespace()
            .map(str::to_ascii_lowercase)
            .collect();
        let Some(head) = tokens.first() else {
            continue;
        };
        if head.starts_with('*') {
            continue;
        }
        if let Some(at) = end {
            reader.error(Diagnostic::at(
                Some(n),
                format!("a statement after .end (line {at}). .end must be last."),
            ));
            continue;
        }
        if head == ".end" {
            if tokens.len() > 1 {
                reader.error(Diagnostic::at(Some(n), ".end takes nothing after it."));
            }
            end = Some(n);
            continue;
        }
        let before = reader.diagnostics.len();
        if let Some(stmt) = reader.statement(n, &tokens) {
            tally.add(&stmt);
            stmts.push((n, stmt));
        } else if n == 1
            && let Some(d) = reader.diagnostics.get_mut(before)
        {
            // SPICE reads line 1 as a title; a deck does not.
            d.message.push_str(" Title lines are not supported.");
        }
    }

    // `.in` and `.out` first, wherever they are, then the parts in order.
    stmts.sort_by_key(|(_, s)| match s {
        Stmt::In { .. } => 0,
        Stmt::Out { .. } => 1,
        _ => 2,
    });
    let max = builder.limits();
    let mut source = SourceMap::new();
    let mut limits: [Option<Line>; 6] = [None; 6];
    for (n, stmt) in &stmts {
        let n = *n;
        let (subject, nodes, result, milli): (&str, Vec<&str>, _, Vec<&str>) = match stmt {
            Stmt::In { node, rin, peak } => (
                ".in",
                vec![node.as_str()],
                builder.set_input(node, rin.v, peak.v),
                [("resistance", rin), ("peak", peak)]
                    .into_iter()
                    .filter(|(_, v)| v.milli)
                    .map(|(w, _)| w)
                    .collect(),
            ),
            Stmt::Out { node, level, peak } => (
                ".out",
                vec![node.as_str()],
                builder.set_output(node, *level, peak.v),
                if peak.milli { vec!["peak"] } else { vec![] },
            ),
            Stmt::Two {
                letter,
                id,
                a,
                b,
                value,
            } => {
                let (result, what) = match letter {
                    'r' => (builder.resistor(id, a, b, value.v), "resistance"),
                    'c' => (builder.capacitor(id, a, b, value.v), "capacitance"),
                    'l' => (builder.inductor(id, a, b, value.v), "inductance"),
                    'v' => (builder.voltage(id, a, b, value.v), "voltage"),
                    _ => (builder.current(id, a, b, value.v), "current"),
                };
                (
                    id.as_str(),
                    vec![a.as_str(), b.as_str()],
                    result,
                    if value.milli { vec![what] } else { vec![] },
                )
            }
            Stmt::Pot {
                id,
                nodes,
                ohm,
                fraction,
            } => (
                id.as_str(),
                nodes.iter().map(String::as_str).collect(),
                builder.pot(id, &nodes[0], &nodes[1], &nodes[2], ohm.v, fraction.v),
                [("resistance", ohm), ("fraction", fraction)]
                    .into_iter()
                    .filter(|(_, v)| v.milli)
                    .map(|(w, _)| w)
                    .collect(),
            ),
            Stmt::Device {
                id,
                nodes,
                model,
                overrides,
            } => {
                let refs: Vec<&str> = nodes.iter().map(String::as_str).collect();
                let result = builder.part_with_overrides(id, &refs, *model, *overrides);
                (id.as_str(), refs, result, vec![])
            }
        };
        match result {
            Ok(()) => {
                source.record(subject, n);
                for node in nodes {
                    source.record_node(node, n);
                }
            }
            Err(err) => {
                if let Some(kind) = limit_kind(&err) {
                    limits[kind].get_or_insert(n);
                    continue;
                }
                let first = source.locate(&err);
                let mut d = Diagnostic::at(Some(n), build_message(&err, &milli, first));
                if subject.starts_with('.') || err.subject().is_some() {
                    d = d.element(subject);
                }
                if let BuildError::BadName { name } = &err
                    && name != subject
                {
                    d = d.node(name);
                }
                reader.error(d);
            }
        }
    }
    let size = tally.size();
    for (kind, line) in limits.iter().enumerate() {
        if let Some(n) = line {
            reader.error(Diagnostic::at(Some(*n), limit_message(kind, &size, max)));
        }
    }
    let has_in = stmts.iter().any(|(_, s)| matches!(s, Stmt::In { .. }));
    let has_out = stmts.iter().any(|(_, s)| matches!(s, Stmt::Out { .. }));
    if reader.diagnostics.is_empty() {
        if !has_in {
            reader.error(Diagnostic::at(None, "No .in. Add .in node Rin_ohm peak_V."));
        }
        if !has_out {
            reader.error(Diagnostic::at(
                None,
                "No .out. Add .out node line|speaker peak_V.",
            ));
        }
    }
    if end.is_none() {
        reader.error(Diagnostic::at(
            None,
            "No .end. The last statement must be .end.",
        ));
    }
    if !reader.diagnostics.is_empty() {
        let mut diagnostics = reader.diagnostics;
        diagnostics.sort_by_key(|d| d.line.unwrap_or(Line::MAX));
        return Err(ParseError {
            diagnostics,
            size: Some(size),
        });
    }
    match builder.finish() {
        Ok(deck) => Ok(Parsed { deck, source }),
        Err(err) => {
            let line = source.locate(&err);
            let message = match &err {
                BuildError::Missing {
                    what: "nonlinear part",
                } => "No nonlinear part. Add at least one D, T, U, Q, J, M or X.".to_string(),
                _ => build_message(&err, &[], None),
            };
            let mut d = Diagnostic::at(line, message);
            if let Some(subject) = err.subject() {
                d = d.element(subject);
            }
            Err(ParseError {
                diagnostics: vec![d],
                size: Some(size),
            })
        }
    }
}

/// A number in canonical text: the shortest decimal that reads back to
/// `v`, with an engineering multiplier outside 1e-3..1e3.
pub fn number_text(v: f64) -> String {
    if v == 0.0 {
        return "0".into();
    }
    let s = format!("{:e}", v.abs());
    let (mantissa, exp) = s.split_once('e').unwrap_or((&s, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let e3 = if (-3..3).contains(&exp) {
        0
    } else {
        (exp.div_euclid(3) * 3).clamp(-12, 9)
    };
    let point = exp - e3 + 1;
    let len = digits.len() as i32;
    let body = if point <= 0 {
        format!("0.{}{digits}", "0".repeat((-point) as usize))
    } else if point >= len {
        format!("{digits}{}", "0".repeat((point - len) as usize))
    } else {
        let (a, b) = digits.split_at(point as usize);
        format!("{a}.{b}")
    };
    let suffix = match e3 {
        -12 => "p",
        -9 => "n",
        -6 => "u",
        -3 => "m",
        3 => "k",
        6 => "meg",
        9 => "g",
        _ => "",
    };
    let sign = if v < 0.0 { "-" } else { "" };
    format!("{sign}{body}{suffix}")
}

/// A deck part [`print`] cannot write: a research model outside the
/// registry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unprintable {
    pub id: String,
}

impl fmt::Display for Unprintable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} is not a registry model", shown(&self.id))
    }
}

impl std::error::Error for Unprintable {}

/// The deck's canonical text.
pub fn print(deck: &Deck) -> Result<String, Unprintable> {
    use std::fmt::Write;
    let node = |n| deck.node_name(n);
    let num = number_text;
    let mut s = String::new();
    let input = deck.input;
    let output = deck.output;
    let level = match output.level {
        OutputLevel::Line => "line",
        OutputLevel::Speaker => "speaker",
    };
    let _ = writeln!(
        s,
        ".in {} {} {}",
        node(input.node),
        num(input.rin_ohm),
        num(input.peak_v)
    );
    let _ = writeln!(
        s,
        ".out {} {level} {}",
        node(output.node),
        num(output.peak_v)
    );
    for part in &deck.parts {
        let id = &part.id;
        let _ = match &part.kind {
            &PartKind::R { a, b, ohm } => writeln!(s, "{id} {} {} {}", node(a), node(b), num(ohm)),
            &PartKind::C { a, b, farad } => {
                writeln!(s, "{id} {} {} {}", node(a), node(b), num(farad))
            }
            &PartKind::L { a, b, henry } => {
                writeln!(s, "{id} {} {} {}", node(a), node(b), num(henry))
            }
            &PartKind::V { plus, minus, volts } => {
                writeln!(s, "{id} {} {} dc {}", node(plus), node(minus), num(volts))
            }
            &PartKind::I { from, to, amps } => {
                writeln!(s, "{id} {} {} dc {}", node(from), node(to), num(amps))
            }
            &PartKind::Pot {
                top,
                wiper,
                bottom,
                ohm,
                fraction,
            } => writeln!(
                s,
                "{id} {} {} {} {} {}",
                node(top),
                node(wiper),
                node(bottom),
                num(ohm),
                num(fraction)
            ),
            PartKind::Device { nodes, .. } => {
                let model = part
                    .registry
                    .ok_or_else(|| Unprintable { id: id.clone() })?;
                let spec = model.spec();
                let _ = write!(s, "{id}");
                for &n in &nodes[..spec.terminals.len()] {
                    let _ = write!(s, " {}", node(n));
                }
                let _ = write!(s, " {}", spec.token);
                for (key, value) in super::registry::settings(&part.overrides) {
                    if let Some(v) = value {
                        let _ = write!(s, " {key}={}", num(v));
                    }
                }
                writeln!(s)
            }
        };
    }
    s.push_str(".end\n");
    Ok(s)
}
