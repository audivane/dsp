//! Nodal DK-method solver for the runtime circuits.
//!
//! A circuit is a netlist of linear resistors, capacitors and inductors,
//! voltage and current sources, and nonlinear ports. Each reactive element
//! is discretised by its companion model (trapezoidal at the run rate,
//! backward Euler for the DC settle, where its damping kills every mode);
//! the linear system is then constant, so its inverse is folded once into
//! the maps from (element histories, sources, port currents) to (port
//! voltages, element voltages, outputs). Per sample only the nonlinear
//! ports are solved: `v = p + K f(v)` by damped Newton (up to [`MAXK`]
//! ports), the rest is matrix-vector products. This is the K-method of
//! Borin, De Poli and Rocchesso and the nodal DK method of Holters and
//! Zoelzer ("Physical modelling of a wah-wah effect pedal as a case study
//! for application of the nodal DK method to circuits with variable
//! parts", DAFx 2011), without the variable-part update.
//!
//! # Bounded work
//!
//! Newton starts from the last two samples' points extrapolated after a
//! smooth sample (at most [`PREDICT_MAX`] iterations: a third fewer
//! iterations on music), else from the last point (extrapolation through a
//! knee overshoots), and runs at most [`Dk::max_iter`] iterations, each
//! step limited to a radius per port that starts at [`Dk::max_dv`] volts
//! and halves whenever a clipped step is reversed by the next (Newton
//! bouncing between two clipped points across a plate's knee would
//! otherwise cycle at a fixed radius). The device Jacobian is its diagonal
//! plus the few entries [`Nonlinear::offdiag`] names. A sample that does not
//! converge is **not committed**: committing an unconverged point wedged
//! the study's circuit (the magnetising flux follows the bad port voltages
//! and the output ran away to 1e13). [`Dk::solve`] then leaves the
//! physical state intact, available for a retry or playback recovery.

use super::newton::{self, Budget};
use crate::harmonics::circuit::devices::{MAXOFF, Nonlinear};
use std::ops::ControlFlow::{Break, Continue};

/// The first Newton step's radius per port, V (halved on each reversal of
/// a clipped step). Measured on the SE triode at the source limit: 40 V
/// took 9.1 iterations a sample on a 10 kHz tone, 160 V 5.4, more no
/// fewer.
pub const MAX_DV: f64 = 160.0;
/// The predictor runs after a sample that took at most this many
/// iterations (a smooth stretch).
pub const PREDICT_MAX: usize = 2;

/// Relative correction small enough to carry currents to first order.
const STEP_TOL: f64 = 1e-5;

/// Most nonlinear ports a circuit may have.
pub const MAXK: usize = 11;

/// Only exhausted iterations can be attributed to high drive during
/// qualification. A bad pivot or nonfinite trial is a numerical fault.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(in crate::harmonics::circuit) enum SolveStatus {
    Accepted,
    Exhausted,
    Numerical,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Integrator {
    Trapezoidal,
    BackwardEuler,
}

#[derive(Clone, Copy, Debug)]
pub enum Elem {
    R(usize, usize, f64),
    C(usize, usize, f64),
    L(usize, usize, f64),
}

/// Node 0 is ground; others are 1..=nodes.
#[derive(Clone, Debug, Default)]
pub struct Netlist {
    pub nodes: usize,
    pub elems: Vec<Elem>,
    /// `v_a - v_b = u[k]`.
    pub vsrc: Vec<(usize, usize)>,
    /// A current `u[nv + k]` drawn out of `a` and pushed into `b`.
    pub isrc: Vec<(usize, usize)>,
    /// Nonlinear ports: voltage `v_a - v_b`, current flowing from `a`
    /// through the device into `b`.
    pub ports: Vec<(usize, usize)>,
    /// Output voltages `v_a - v_b`.
    pub outputs: Vec<(usize, usize)>,
    /// Optional currents delivered by voltage sources, after voltage outputs.
    source_currents: Vec<usize>,
}

impl Netlist {
    pub fn node(&mut self) -> usize {
        self.nodes += 1;
        self.nodes
    }
    pub fn r(&mut self, a: usize, b: usize, ohm: f64) {
        self.elems.push(Elem::R(a, b, ohm));
    }
    pub fn c(&mut self, a: usize, b: usize, f: f64) {
        self.elems.push(Elem::C(a, b, f));
    }
    pub fn l(&mut self, a: usize, b: usize, h: f64) {
        self.elems.push(Elem::L(a, b, h));
    }
    /// A voltage source; its index in `u`.
    pub fn vsrc(&mut self, a: usize, b: usize) -> usize {
        self.vsrc.push((a, b));
        self.vsrc.len() - 1
    }
    /// A current source; its index among the current sources (in `u` after
    /// every voltage source: add [`Self::vsrc`]'s count once all are made).
    pub fn isrc(&mut self, a: usize, b: usize) -> usize {
        self.isrc.push((a, b));
        self.isrc.len() - 1
    }
    pub fn port(&mut self, a: usize, b: usize) -> usize {
        self.ports.push((a, b));
        self.ports.len() - 1
    }
    pub fn output(&mut self, a: usize, b: usize) -> usize {
        self.outputs.push((a, b));
        self.outputs.len() - 1
    }
    /// Observe current delivered by a voltage source to its positive terminal.
    pub(in crate::harmonics::circuit) fn supplied_current(&mut self, source: usize) {
        self.source_currents.push(source);
    }

    /// Sources in `u`: voltage sources, then current sources.
    pub fn sources(&self) -> usize {
        self.vsrc.len() + self.isrc.len()
    }
}

/// The step the nonlinear models discretise their own states with.
#[derive(Clone, Copy, Debug)]
pub struct StepCtx {
    pub h: f64,
    pub integ: Integrator,
}

#[derive(Clone, Copy, Debug)]
struct Reactive {
    capacitor: bool,
    g: f64,
    /// Physical voltage and current (a to b) at the last sample.
    v: f64,
    i: f64,
}

/// The physical state of a solver: what [`Dk::state`] carries and a
/// snapshot restores.
#[derive(Clone, Debug)]
pub struct DkState {
    react: Vec<(f64, f64)>,
    v: [f64; MAXK],
}

#[derive(Clone, Debug)]
pub struct Dk {
    pub ctx: StepCtx,
    k: usize,
    ns: usize,
    nu: usize,
    no: usize,
    /// Rows: ports (k), reactive voltages (ns), outputs (no); columns:
    /// histories (ns), sources (nu), port currents (k).
    d: Rows,
    react: Vec<Reactive>,
    /// The port block of `d` (port voltages from port currents).
    kmat: [[f64; MAXK]; MAXK],
    /// Port voltages of the last accepted sample (the Newton guess).
    v: [f64; MAXK],
    /// Scratch: the column vector [histories; u; f].
    z: Vec<f64>,
    /// Relative residual under which the point is accepted.
    pub tol: f64,
    /// Maximum device evaluations in a standalone solve.
    pub max_iter: usize,
    /// Largest Newton step per port and iteration, volts.
    pub max_dv: f64,
    /// Start Newton from the last two points extrapolated (else the last).
    pub predict: bool,
    /// Verify the residual at the corrected voltages before committing.
    full_residual: bool,
    /// The accepted point before [`Self::v`].
    v_last: [f64; MAXK],
    /// Iterations the last accepted sample took.
    last_iters: usize,
}

/// The linear maps' rows. The port rows cover only the history and source
/// columns (the port block is [`Dk::kmat`]).
#[derive(Clone, Debug)]
enum Rows {
    /// Row major, `cols` wide.
    Dense { cols: usize, d: Vec<f64> },
    /// Only the exact nonzeros, ascending by column, so every dot product
    /// adds the same terms in the same order as the dense row (the dropped
    /// terms are exact zeros). Row `r` is `start[r]..start[r + 1]`.
    Sparse {
        start: Vec<u32>,
        col: Vec<u16>,
        val: Vec<f64>,
    },
}

impl Rows {
    /// Compress when at most this fraction of the visited entries is
    /// nonzero. Measured: the sparse tube chassis keep 20 to 33% and gain,
    /// the Class A map keeps about 84% and loses with indirect indexing.
    const SPARSE_MAX_DENSITY: f64 = 0.5;

    /// `d` row major, `cols` wide, its first `k` rows ports. `sparse`
    /// overrides the density choice (tests).
    fn new(d: Vec<f64>, cols: usize, k: usize, lin: usize, sparse: Option<bool>) -> Rows {
        let width = |r: usize| if r < k { lin } else { cols };
        let rows = d.len() / cols.max(1);
        let visited: usize = (0..rows).map(width).sum();
        let nonzero = (0..rows)
            .map(|r| {
                d[r * cols..r * cols + width(r)]
                    .iter()
                    .filter(|x| **x != 0.0)
                    .count()
            })
            .sum::<usize>();
        let sparse = sparse.unwrap_or(nonzero as f64 <= Self::SPARSE_MAX_DENSITY * visited as f64)
            && cols <= usize::from(u16::MAX)
            && nonzero <= u32::MAX as usize;
        if !sparse {
            return Rows::Dense { cols, d };
        }
        let mut start = Vec::with_capacity(rows + 1);
        let mut col = Vec::with_capacity(nonzero);
        let mut val = Vec::with_capacity(nonzero);
        start.push(0);
        for r in 0..rows {
            for (c, &x) in d[r * cols..r * cols + width(r)].iter().enumerate() {
                if x != 0.0 {
                    col.push(c as u16);
                    val.push(x);
                }
            }
            start.push(val.len() as u32);
        }
        Rows::Sparse { start, col, val }
    }

    /// `f(r - first, row r . z[..width])` for each row in `rows`, in
    /// order. `width` is `lin` for the port rows, else the full width.
    #[inline(always)]
    fn dots(
        &self,
        rows: std::ops::Range<usize>,
        width: usize,
        z: &[f64],
        mut f: impl FnMut(usize, f64),
    ) {
        match self {
            Rows::Dense { cols, d } => {
                for (i, r) in rows.enumerate() {
                    let row = &d[r * cols..r * cols + width];
                    f(i, row.iter().zip(&z[..width]).map(|(a, b)| a * b).sum());
                }
            }
            Rows::Sparse { start, col, val } => {
                for (i, r) in rows.enumerate() {
                    let span = start[r] as usize..start[r + 1] as usize;
                    let x: f64 = col[span.clone()]
                        .iter()
                        .zip(&val[span])
                        .map(|(&c, &a)| a * z[usize::from(c)])
                        .sum();
                    f(i, x);
                }
            }
        }
    }
}

/// Gaussian elimination with partial pivoting; `b` is `n x nrhs` row major.
/// `Err` when the matrix is singular (a netlist with a floating node).
fn lu_solve(a: &mut [f64], n: usize, b: &mut [f64], nrhs: usize) -> Result<(), String> {
    for col in 0..n {
        let mut piv = col;
        let mut best = a[col * n + col].abs();
        for r in col + 1..n {
            let x = a[r * n + col].abs();
            if x > best {
                best = x;
                piv = r;
            }
        }
        if best.partial_cmp(&1e-300) != Some(std::cmp::Ordering::Greater) {
            return Err(format!("singular circuit matrix (column {col})"));
        }
        if piv != col {
            for c in 0..n {
                a.swap(col * n + c, piv * n + c);
            }
            for c in 0..nrhs {
                b.swap(col * nrhs + c, piv * nrhs + c);
            }
        }
        let d = a[col * n + col];
        for r in col + 1..n {
            let m = a[r * n + col] / d;
            if m == 0.0 {
                continue;
            }
            for c in col..n {
                a[r * n + c] -= m * a[col * n + c];
            }
            for c in 0..nrhs {
                b[r * nrhs + c] -= m * b[col * nrhs + c];
            }
        }
    }
    for col in (0..n).rev() {
        let d = a[col * n + col];
        for c in 0..nrhs {
            let mut s = b[col * nrhs + c];
            for k in col + 1..n {
                s -= a[col * n + k] * b[k * nrhs + c];
            }
            b[col * nrhs + c] = s / d;
        }
    }
    Ok(())
}

/// Solve a `K x K` system in place with partial pivoting; false if
/// singular (or not finite).
#[inline]
pub(in crate::harmonics::circuit) fn solve_k<const K: usize>(
    a: &mut [[f64; K]; K],
    b: &mut [f64; K],
) -> bool {
    for col in 0..K {
        let mut piv = col;
        let mut best = a[col][col].abs();
        for (r, row) in a.iter().enumerate().skip(col + 1) {
            if row[col].abs() > best {
                best = row[col].abs();
                piv = r;
            }
        }
        if !best.is_finite() || best <= 1e-300 {
            return false;
        }
        if piv != col {
            a.swap(col, piv);
            b.swap(col, piv);
        }
        let (rows, below) = a.split_at_mut(col + 1);
        let pivot = &mut rows[col];
        let inv = pivot[col].recip();
        // The solved column is never read again below the pivot. Keep
        // the pivot reciprocal on the diagonal for back substitution.
        pivot[col] = inv;
        let tail = &pivot[col + 1..];
        let pivot_rhs = b[col];
        for (row, rhs) in below.iter_mut().zip(&mut b[col + 1..]) {
            let m = row[col] * inv;
            for (value, &upper) in row[col + 1..].iter_mut().zip(tail) {
                *value -= m * upper;
            }
            *rhs -= m * pivot_rhs;
        }
    }
    for col in (0..K).rev() {
        let mut s = b[col];
        for k in col + 1..K {
            s -= a[col][k] * b[k];
        }
        b[col] = s * a[col][col];
    }
    true
}

#[inline]
pub(in crate::harmonics::circuit) fn dense_step<const K: usize>(
    km: &[[f64; MAXK]; MAXK],
    jd: &[f64; MAXK],
    jo: &[f64; MAXOFF],
    r: &mut [f64; K],
    pattern: &[(usize, usize)],
) -> bool {
    // J = K Jf - I (Jf: its diagonal plus the pattern's
    // entries); solve J dv = -r.
    let mut jac = [[0.0; K]; K];
    for q in 0..K {
        for c in 0..K {
            jac[q][c] = km[q][c] * jd[c];
        }
        jac[q][q] -= 1.0;
    }
    for (&(t, c), &x) in pattern.iter().zip(jo) {
        for q in 0..K {
            jac[q][c] += km[q][t] * x;
        }
    }
    solve_k(&mut jac, r)
}

impl Dk {
    /// Fold `net` at step `h` (off the audio thread: allocates).
    pub fn new(net: &Netlist, h: f64, integ: Integrator) -> Result<Self, String> {
        Self::build(net, h, integ, None)
    }

    /// [`Self::new`], with `sparse` overriding the row layout's density
    /// choice.
    fn build(
        net: &Netlist,
        h: f64,
        integ: Integrator,
        sparse: Option<bool>,
    ) -> Result<Self, String> {
        let n = net.nodes;
        let nv = net.vsrc.len();
        let m = n + nv;
        let k = net.ports.len();
        if k == 0 || k > MAXK {
            return Err(format!(
                "a circuit needs 1 to {MAXK} nonlinear ports (got {k})"
            ));
        }
        let mut a = vec![0.0; m * m];
        let idx = |node: usize| if node == 0 { None } else { Some(node - 1) };
        let stamp = |a: &mut Vec<f64>, x: usize, y: usize, g: f64| {
            if let Some(i) = idx(x) {
                a[i * m + i] += g;
            }
            if let Some(j) = idx(y) {
                a[j * m + j] += g;
            }
            if let (Some(i), Some(j)) = (idx(x), idx(y)) {
                a[i * m + j] -= g;
                a[j * m + i] -= g;
            }
        };
        let mut react = Vec::new();
        let mut react_nodes = Vec::new();
        for e in &net.elems {
            match *e {
                Elem::R(x, y, r) => stamp(&mut a, x, y, 1.0 / r),
                Elem::C(x, y, c) => {
                    let g = match integ {
                        Integrator::Trapezoidal => 2.0 * c / h,
                        Integrator::BackwardEuler => c / h,
                    };
                    stamp(&mut a, x, y, g);
                    react.push(Reactive {
                        capacitor: true,
                        g,
                        v: 0.0,
                        i: 0.0,
                    });
                    react_nodes.push((x, y));
                }
                Elem::L(x, y, l) => {
                    let g = match integ {
                        Integrator::Trapezoidal => h / (2.0 * l),
                        Integrator::BackwardEuler => h / l,
                    };
                    stamp(&mut a, x, y, g);
                    react.push(Reactive {
                        capacitor: false,
                        g,
                        v: 0.0,
                        i: 0.0,
                    });
                    react_nodes.push((x, y));
                }
            }
        }
        for (s, &(x, y)) in net.vsrc.iter().enumerate() {
            let r = n + s;
            if let Some(i) = idx(x) {
                a[r * m + i] += 1.0;
                a[i * m + r] += 1.0;
            }
            if let Some(j) = idx(y) {
                a[r * m + j] -= 1.0;
                a[j * m + r] -= 1.0;
            }
        }
        let ns = react.len();
        let nu = net.sources();
        let cols = ns + nu + k;
        let mut b = vec![0.0; m * cols];
        let put = |b: &mut Vec<f64>, node: usize, col: usize, v: f64| {
            if let Some(i) = idx(node) {
                b[i * cols + col] += v;
            }
        };
        for (j, (r, &(x, y))) in react.iter().zip(&react_nodes).enumerate() {
            // Capacitor: i = G v - J (J into a); inductor: i = G v + J.
            let s = if r.capacitor { 1.0 } else { -1.0 };
            put(&mut b, x, j, s);
            put(&mut b, y, j, -s);
        }
        for s in 0..nv {
            b[(n + s) * cols + ns + s] = 1.0;
        }
        for (s, &(x, y)) in net.isrc.iter().enumerate() {
            put(&mut b, x, ns + nv + s, -1.0);
            put(&mut b, y, ns + nv + s, 1.0);
        }
        for (p, &(x, y)) in net.ports.iter().enumerate() {
            put(&mut b, x, ns + nu + p, -1.0);
            put(&mut b, y, ns + nu + p, 1.0);
        }
        lu_solve(&mut a, m, &mut b, cols)?;
        let mut sel: Vec<(usize, usize)> = net.ports.clone();
        sel.extend(react_nodes.iter().copied());
        sel.extend(net.outputs.iter().copied());
        let no = net.outputs.len() + net.source_currents.len();
        let mut d = vec![0.0; (sel.len() + net.source_currents.len()) * cols];
        for (r, &(x, y)) in sel.iter().enumerate() {
            for c in 0..cols {
                let vx = idx(x).map_or(0.0, |i| b[i * cols + c]);
                let vy = idx(y).map_or(0.0, |i| b[i * cols + c]);
                d[r * cols + c] = vx - vy;
            }
        }
        for (i, &source) in net.source_currents.iter().enumerate() {
            let row = (sel.len() + i) * cols;
            let current = (n + source) * cols;
            for c in 0..cols {
                d[row + c] = -b[current + c];
            }
        }
        // Entries that are zero in exact arithmetic come out of the LU as
        // tiny remnants (often subnormal, which costs ~100 cycles per
        // multiply): flush them against the row's scale.
        for row in d.chunks_mut(cols) {
            let big = row.iter().fold(0.0f64, |a, &b| a.max(b.abs()));
            for x in row.iter_mut() {
                if x.abs() < big * 1e-15 {
                    *x = 0.0;
                }
            }
        }
        if !d.iter().all(|x| x.is_finite()) {
            return Err("the circuit's linear maps are not finite".into());
        }
        let mut kmat = [[0.0; MAXK]; MAXK];
        for (q, row) in kmat.iter_mut().enumerate().take(k) {
            for (t, x) in row.iter_mut().enumerate().take(k) {
                *x = d[q * cols + ns + nu + t];
            }
        }
        Ok(Dk {
            kmat,
            ctx: StepCtx { h, integ },
            k,
            ns,
            nu,
            no,
            d: Rows::new(d, cols, k, ns + nu, sparse),
            react,
            v: [0.0; MAXK],
            z: vec![0.0; cols],
            tol: 1e-9,
            max_iter: 60,
            max_dv: MAX_DV,
            predict: true,
            full_residual: true,
            v_last: [0.0; MAXK],
            last_iters: usize::MAX,
        })
    }

    /// The physical state (element voltages and currents, port voltages).
    pub fn state(&self) -> DkState {
        DkState {
            react: self.react.iter().map(|r| (r.v, r.i)).collect(),
            v: self.v,
        }
    }

    /// Restore a state from [`Self::state`] of a solver of the same netlist
    /// (any step: the state is physical). Real-time safe (no allocation).
    pub fn set_state(&mut self, s: &DkState) {
        self.set_signal_state(s, None);
    }

    pub(in crate::harmonics::circuit) fn set_signal_state(
        &mut self,
        s: &DkState,
        rectifier: Option<usize>,
    ) {
        // Embedded supplies stamp the reservoir, choke and filter first.
        // Keep their histories and the rectifier's previous voltage.
        let supply_rows = if rectifier.is_some() { 3 } else { 0 };
        for (r, &(v, i)) in self.react.iter_mut().zip(&s.react).skip(supply_rows) {
            r.v = v;
            r.i = i;
        }
        let rect_voltage = rectifier.map(|p| self.v[p]);
        self.v = s.v;
        if let Some((port, voltage)) = rectifier.zip(rect_voltage) {
            self.v[port] = voltage;
        }
        self.v_last = self.v;
        self.last_iters = usize::MAX;
    }

    /// Capacitors and inductors, in netlist order.
    pub(in crate::harmonics::circuit) fn reactives(&self) -> usize {
        self.react.len()
    }

    /// Reactive element `j`'s physical voltage and current (a to b).
    pub(in crate::harmonics::circuit) fn reactive(&self, j: usize) -> (f64, f64) {
        (self.react[j].v, self.react[j].i)
    }

    /// Reactive element `j`'s companion conductance at this step.
    pub(in crate::harmonics::circuit) fn reactive_conductance(&self, j: usize) -> f64 {
        self.react[j].g
    }

    /// Set reactive element `j`'s physical voltage and current.
    pub(in crate::harmonics::circuit) fn set_reactive(&mut self, j: usize, v: f64, i: f64) {
        self.react[j].v = v;
        self.react[j].i = i;
    }

    #[cfg(test)]
    pub(in crate::harmonics::circuit) fn port_voltage(&self, port: usize) -> f64 {
        self.v[port]
    }

    pub(in crate::harmonics::circuit) fn rectified_supply_histories(&self) -> [(f64, f64); 3] {
        std::array::from_fn(|index| {
            let r = &self.react[index];
            (r.v, r.i)
        })
    }

    pub(in crate::harmonics::circuit) fn set_rectified_supply_histories(
        &mut self,
        histories: [(f64, f64); 3],
        rectifier: usize,
        voltage: f64,
    ) {
        for (r, (v, i)) in self.react.iter_mut().zip(histories) {
            r.v = v;
            r.i = i;
        }
        self.v[rectifier] = voltage;
        self.v_last[rectifier] = voltage;
    }

    /// Take the physical state of `other`, a solver of the same netlist at
    /// any step (a substep solver). Real-time safe.
    #[inline]
    pub fn copy_state_from(&mut self, other: &Dk) {
        for (r, o) in self.react.iter_mut().zip(&other.react) {
            r.v = o.v;
            r.i = o.i;
        }
        self.v = other.v;
        self.v_last = other.v;
        self.last_iters = usize::MAX;
    }

    /// Carry the physical state and the extrapolator between identical
    /// playback solvers. Substeps instead start with a fresh extrapolator.
    pub(in crate::harmonics::circuit) fn inherit_state(&mut self, other: &Self) {
        self.copy_state_from(other);
        self.v_last = other.v_last;
        self.last_iters = other.last_iters;
    }

    /// [`Self::inherit_state`] and the residual check: a playback lane
    /// handed to an identical solver on another thread.
    pub(in crate::harmonics::circuit) fn inherit_lane(&mut self, other: &Self) {
        self.inherit_state(other);
        self.full_residual = other.full_residual;
    }

    pub(in crate::harmonics::circuit) fn require_full_residual(&mut self, required: bool) {
        self.full_residual = required;
    }

    /// Damped Newton on `v = p + K f(v)` with the sizes known at compile
    /// time (the loops unroll); `f` holds the currents at the accepted `v`.
    #[inline]
    fn newton<const K: usize, const SPLIT: usize, N: Nonlinear>(
        &self,
        p: &[f64; MAXK],
        v: &mut [f64; MAXK],
        f: &mut [f64; MAXK],
        nl: &N,
        max_iter: usize,
        linear_step: impl Fn(&[[f64; MAXK]; MAXK], &[f64; MAXK], &[f64; MAXOFF], &mut [f64; K]) -> bool,
    ) -> (usize, SolveStatus, usize) {
        let km = &self.kmat;
        let pattern = nl.offdiag();
        // Halve the radius if a clipped correction reverses direction
        // across a knee.
        let mut radius = self.max_dv;
        let mut last = [0.0; K];
        let mut clipped = false;
        let mut predictor_iters = 0;
        let mut budget = Budget::new(max_iter);
        let mut jd = [0.0; MAXK];
        let mut jo = [0.0; MAXOFF];
        let result = newton::solve(&mut budget, max_iter, |_, iter, can_correct| {
            let verifying = N::CURRENT_ONLY && predictor_iters != 0;
            if verifying {
                nl.eval_currents(self.ctx, &v[..K], &mut f[..K]);
            } else {
                nl.eval(self.ctx, &v[..K], &mut f[..K], &mut jd, &mut jo);
            }
            let mut r = [0.0; K];
            if SPLIT == 0 {
                for q in 0..K {
                    let mut kf = 0.0;
                    for t in 0..K {
                        kf += km[q][t] * f[t];
                    }
                    r[q] = p[q] + kf - v[q];
                }
            } else {
                // Construction verifies that both off-diagonal K
                // blocks are zero, so only evaluate the known rows.
                for q in 0..SPLIT {
                    let kf = km[q][..SPLIT]
                        .iter()
                        .zip(&f[..SPLIT])
                        .map(|(a, b)| a * b)
                        .sum::<f64>();
                    r[q] = p[q] + kf - v[q];
                }
                for q in SPLIT..K {
                    let kf = km[q][SPLIT..K]
                        .iter()
                        .zip(&f[SPLIT..K])
                        .map(|(a, b)| a * b)
                        .sum::<f64>();
                    r[q] = p[q] + kf - v[q];
                }
            }
            if !r.iter().all(|r| r.is_finite()) {
                return Break(SolveStatus::Numerical);
            }
            if r.iter()
                .zip(&v[..K])
                .all(|(r, v)| r.abs() < self.tol * (1.0 + v.abs()))
            {
                if predictor_iters == 0 {
                    predictor_iters = iter;
                }
                return Break(SolveStatus::Accepted);
            }
            if !can_correct {
                return Break(SolveStatus::Exhausted);
            }
            predictor_iters = 0;
            if verifying {
                // The small-step estimate did not satisfy the residual.
                // Spend another evaluation at the same point for its slopes.
                return Continue(newton::Next::Evaluate);
            }
            for x in &mut r {
                *x = -*x;
            }
            if !linear_step(km, &jd, &jo, &mut r) {
                return Break(SolveStatus::Numerical);
            }
            if clipped && r.iter().zip(last).map(|(dv, last)| dv * last).sum::<f64>() < 0.0 {
                radius *= 0.5;
            }
            let largest = r.iter().fold(0.0_f64, |max, x| max.max(x.abs()));
            // The uncorrected point, for the devices' limiting.
            let before = if N::LIMITS { *v } else { [0.0; MAXK] };
            clipped = largest > radius;
            if clipped {
                let scale = radius / largest;
                for q in 0..K {
                    last[q] = scale * r[q];
                    v[q] += last[q];
                }
            } else {
                // Keep the extrapolation trigger tied to the number of
                // corrections at which the old step-size test would pass.
                if r.iter()
                    .zip(&v[..K])
                    .all(|(r, v)| r.abs() < STEP_TOL * (1.0 + v.abs()))
                {
                    predictor_iters = iter;
                }
                for q in 0..K {
                    v[q] += r[q];
                }
                if predictor_iters != 0 && !self.full_residual {
                    // Every correction has a fresh factorization. Carry
                    // currents to first order, then let solve_with check
                    // the resulting voltages and currents before commit.
                    for t in 0..K {
                        f[t] += jd[t] * r[t];
                    }
                    for (&(row, column), &slope) in pattern.iter().zip(&jo) {
                        f[row] += slope * r[column];
                    }
                    return Break(SolveStatus::Accepted);
                }
            }
            if N::LIMITS {
                nl.limit(&before[..K], &mut v[..K]);
            }
            if !v[..K].iter().all(|v| v.is_finite()) {
                return Break(SolveStatus::Numerical);
            }
            Continue(newton::Next::Evaluate)
        });
        (
            budget.used(),
            result.unwrap_or(SolveStatus::Exhausted),
            predictor_iters,
        )
    }

    #[inline]
    fn newton_dense<const K: usize, N: Nonlinear>(
        &self,
        p: &[f64; MAXK],
        v: &mut [f64; MAXK],
        f: &mut [f64; MAXK],
        nl: &N,
        max_iter: usize,
    ) -> (usize, SolveStatus, usize) {
        let pattern = nl.offdiag();
        self.newton::<K, 0, N>(p, v, f, nl, max_iter, |km, jd, jo, r| {
            dense_step(km, jd, jo, r, pattern)
        })
    }

    pub(in crate::harmonics::circuit) fn port_map(&self) -> &[[f64; MAXK]; MAXK] {
        &self.kmat
    }

    /// One sample: sources `u` (not finite: taken as 0), at most `max_iter`
    /// Newton iterations (capped at [`Self::max_iter`]). On convergence the
    /// state moves on, `nl` commits and `out` holds the outputs; otherwise
    /// nothing changes (module docs, "Bounded work"). Returns the
    /// iterations used and whether the sample was accepted. Real-time safe.
    pub fn solve<N: Nonlinear>(
        &mut self,
        u: &[f64],
        nl: &mut N,
        out: &mut [f64],
        max_iter: usize,
    ) -> (usize, bool) {
        let (used, status) = self.solve_checked(u, nl, out, max_iter);
        (used, status == SolveStatus::Accepted)
    }

    #[inline]
    pub(in crate::harmonics::circuit) fn solve_checked<N: Nonlinear>(
        &mut self,
        u: &[f64],
        nl: &mut N,
        out: &mut [f64],
        max_iter: usize,
    ) -> (usize, SolveStatus) {
        self.solve_with(u, nl, out, max_iter, |dk, p, v, f, nl, max_iter| {
            match dk.k {
                1 => dk.newton_dense::<1, N>(p, v, f, nl, max_iter),
                2 => dk.newton_dense::<2, N>(p, v, f, nl, max_iter),
                3 => dk.newton_dense::<3, N>(p, v, f, nl, max_iter),
                4 => dk.newton_dense::<4, N>(p, v, f, nl, max_iter),
                5 => dk.newton_dense::<5, N>(p, v, f, nl, max_iter),
                6 => dk.newton_dense::<6, N>(p, v, f, nl, max_iter),
                7 => dk.newton_dense::<7, N>(p, v, f, nl, max_iter),
                8 => dk.newton_dense::<8, N>(p, v, f, nl, max_iter),
                9 => dk.newton_dense::<9, N>(p, v, f, nl, max_iter),
                10 => dk.newton_dense::<10, N>(p, v, f, nl, max_iter),
                _ => dk.newton_dense::<MAXK, N>(p, v, f, nl, max_iter),
            }
        })
    }

    /// Keep the DK history update and Newton safeguards when a circuit can
    /// freshly factor its Jacobian with a circuit-specific linear solver.
    pub(in crate::harmonics::circuit) fn solve_with_linear_step<
        N: Nonlinear,
        const K: usize,
        const SPLIT: usize,
    >(
        &mut self,
        u: &[f64],
        nl: &mut N,
        out: &mut [f64],
        max_iter: usize,
        linear_step: impl Fn(&[[f64; MAXK]; MAXK], &[f64; MAXK], &[f64; MAXOFF], &mut [f64; K]) -> bool,
    ) -> (usize, bool) {
        debug_assert_eq!(K, self.k);
        let (used, status) = self.solve_with(u, nl, out, max_iter, |dk, p, v, f, nl, max_iter| {
            dk.newton::<K, SPLIT, N>(p, v, f, nl, max_iter, linear_step)
        });
        (used, status == SolveStatus::Accepted)
    }

    #[inline]
    fn solve_with<N: Nonlinear>(
        &mut self,
        u: &[f64],
        nl: &mut N,
        out: &mut [f64],
        max_iter: usize,
        newton: impl FnOnce(
            &Self,
            &[f64; MAXK],
            &mut [f64; MAXK],
            &mut [f64; MAXK],
            &N,
            usize,
        ) -> (usize, SolveStatus, usize),
    ) -> (usize, SolveStatus) {
        let (k, ns, nu) = (self.k, self.ns, self.nu);
        let cols = self.z.len();
        let max_iter = max_iter.min(self.max_iter);
        let trap = self.ctx.integ == Integrator::Trapezoidal;
        for (j, r) in self.react.iter().enumerate() {
            self.z[j] = if trap {
                r.g * r.v + r.i
            } else if r.capacitor {
                r.g * r.v
            } else {
                r.i
            };
        }
        for (s, &x) in u.iter().enumerate().take(nu) {
            self.z[ns + s] = if x.is_finite() { x } else { 0.0 };
        }
        let lin = ns + nu;
        let mut p = [0.0; MAXK];
        self.d.dots(0..k, lin, &self.z, |r, x| p[r] = x);
        let mut v = self.v;
        if self.predict && self.last_iters <= PREDICT_MAX {
            for q in 0..k {
                v[q] += v[q] - self.v_last[q];
            }
        }
        let mut f = [0.0; MAXK];
        let (iters, status, predictor_iters) = newton(self, &p, &mut v, &mut f, nl, max_iter);
        if status != SolveStatus::Accepted {
            return (iters, status);
        }
        if !v[..k].iter().chain(&f[..k]).all(|x| x.is_finite()) {
            return (iters, SolveStatus::Numerical);
        }
        self.z[lin..lin + k].copy_from_slice(&f[..k]);
        let (z, react) = (&self.z, &mut self.react);
        self.d.dots(k..k + ns, cols, z, |j, vj| {
            let r = &mut react[j];
            let hist = z[j];
            r.i = if r.capacitor {
                r.g * vj - hist
            } else {
                r.g * vj + hist
            };
            r.v = vj;
        });
        let no = self.no.min(out.len());
        self.d
            .dots(k + ns..k + ns + no, cols, &self.z, |o, y| out[o] = y);
        nl.commit(self.ctx, &v[..k], &f[..k]);
        self.v_last = self.v;
        self.v = v;
        self.last_iters = predictor_iters;
        (iters, SolveStatus::Accepted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harmonics::circuit::devices::Nonlinear;

    #[test]
    fn solve_k_keeps_pivot_signs_and_rejects_a_singular_column() {
        let mut a = [[0.0, 2.0, 1.0], [-3.0, 1.0, 2.0], [1.0, -4.0, 0.0]];
        let mut b = [0.0, 3.0, 9.0];
        assert!(solve_k(&mut a, &mut b));
        for (x, want) in b.into_iter().zip([1.0, -2.0, 4.0]) {
            assert!((x - want).abs() < 1e-14, "{x} vs {want}");
        }

        let mut a = [[0.0, 1.0], [0.0, -1.0]];
        assert!(!solve_k(&mut a, &mut [0.0; 2]));
        assert!(!solve_k(&mut [[f64::INFINITY]], &mut [1.0]));
    }

    #[test]
    fn singular_newton_step_is_distinct_from_hitting_the_iteration_cap() {
        struct NegativeResistance;
        impl Nonlinear for NegativeResistance {
            fn eval(
                &self,
                _: StepCtx,
                v: &[f64],
                i: &mut [f64],
                jd: &mut [f64; MAXK],
                _: &mut [f64; MAXOFF],
            ) {
                i[0] = 1.0 - v[0];
                jd[0] = -1.0;
            }

            fn commit(&mut self, _: StepCtx, _: &[f64], _: &[f64]) {
                panic!("singular circuit cannot commit");
            }
        }

        let mut net = Netlist::default();
        let node = net.node();
        net.r(node, 0, 1.0);
        net.port(node, 0);
        net.output(node, 0);
        let mut dk = Dk::new(&net, 1.0 / 192_000.0, Integrator::Trapezoidal).unwrap();
        let mut out = [0.0];
        assert_eq!(
            dk.solve_checked(&[], &mut NegativeResistance, &mut out, 1),
            (1, SolveStatus::Exhausted)
        );
        assert_eq!(
            dk.solve_checked(&[], &mut NegativeResistance, &mut out, 2),
            (1, SolveStatus::Numerical)
        );
        assert_eq!(
            dk.solve(&[], &mut NegativeResistance, &mut out, 2),
            (1, false)
        );
    }

    /// A diode clipper: source, 1 k, two antiparallel diodes and 10 nF.
    #[derive(Clone)]
    struct Diodes;
    impl Nonlinear for Diodes {
        fn eval(
            &self,
            _: StepCtx,
            v: &[f64],
            i: &mut [f64],
            jd: &mut [f64; MAXK],
            _: &mut [f64; MAXOFF],
        ) {
            const IS: f64 = 1e-12;
            const VT: f64 = 0.02585;
            let x = (v[0] / VT).clamp(-80.0, 80.0);
            i[0] = 2.0 * IS * x.sinh();
            jd[0] = 2.0 * IS * x.cosh() / VT;
        }
        fn commit(&mut self, _: StepCtx, _: &[f64], _: &[f64]) {}
    }

    #[test]
    fn a_diode_clipper_clips_and_an_unconverged_sample_changes_nothing() {
        let mut n = Netlist::default();
        let a = n.node();
        let b = n.node();
        n.vsrc(a, 0);
        n.r(a, b, 1e3);
        n.c(b, 0, 10e-9);
        n.port(b, 0);
        n.output(b, 0);
        // The source node's row is mostly exact zeros.
        n.output(a, 0);
        let h = 1.0 / 96_000.0;
        let mut dk = Dk::build(&n, h, Integrator::Trapezoidal, Some(true)).unwrap();
        let mut dense = Dk::build(&n, h, Integrator::Trapezoidal, Some(false)).unwrap();
        assert!(matches!(
            (&dk.d, &dense.d),
            (Rows::Sparse { .. }, Rows::Dense { .. })
        ));
        let mut out = [0.0; 2];
        let mut dense_out = [0.0; 2];
        let mut peak = 0.0f64;
        for s in 0..9600 {
            let x = 5.0 * (std::f64::consts::TAU * 100.0 * s as f64 / 96_000.0).sin();
            let (_, ok) = dk.solve(&[x], &mut Diodes, &mut out, 60);
            assert!(ok);
            dense.solve(&[x], &mut Diodes, &mut dense_out, 60);
            assert_eq!(out.map(f64::to_bits), dense_out.map(f64::to_bits));
            peak = peak.max(out[0].abs());
        }
        assert!(peak > 0.5 && peak < 0.8, "{peak}");
        let before = dk.state();
        let (_, ok) = dk.solve(&[1e9], &mut Diodes, &mut out, 1);
        assert!(!ok);
        assert_eq!(dk.state().v, before.v);
        assert_eq!(dk.state().react, before.react);
    }
}
