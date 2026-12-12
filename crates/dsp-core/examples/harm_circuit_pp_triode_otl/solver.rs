//! Nodal DK solver for the reference circuits, derived from the study's
//! `harm_circuit_study/dk.rs` (left unchanged so parallel branches don't
//! conflict). Differences: ideal transformers (so a centre-tapped primary
//! and its secondary are real nodes), up to 16 nonlinear ports (a whole
//! push-pull amp in one solve), a Newton loop specialised for every port
//! count, a sparse Jacobian product, and errors instead of panics for
//! circuits that user parameters can make singular.
//!
//! Linear resistors, capacitors and inductors are discretised by their
//! companion models (trapezoidal at the audio rate, backward Euler for the
//! DC settle); the linear system is then constant, so its inverse is folded
//! once into the maps from (element histories, sources, port currents) to
//! (port voltages, element voltages, outputs). Per sample only the
//! nonlinear ports are solved: `v = p + K f(v)` by damped Newton. This is
//! the nodal DK method of Holters and Zoelzer (DAFx 2011).

/// Most nonlinear ports a circuit may have.
pub const MAXK: usize = 16;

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
    /// Ideal transformers `(a, b, c, d, t)`: `v_a - v_b = t (v_c - v_d)`,
    /// and the winding currents balance (`i_ab + i_cd / t = 0`, each
    /// current entering the first-named terminal).
    pub xfmr: Vec<(usize, usize, usize, usize, f64)>,
    /// Nonlinear ports: voltage `v_a - v_b`, current flowing from `a`
    /// through the device into `b`.
    pub ports: Vec<(usize, usize)>,
    /// Output voltages `v_a - v_b`.
    pub outputs: Vec<(usize, usize)>,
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
    pub fn vsrc(&mut self, a: usize, b: usize) -> usize {
        self.vsrc.push((a, b));
        self.vsrc.len() - 1
    }
    pub fn isrc(&mut self, a: usize, b: usize) -> usize {
        self.isrc.push((a, b));
        self.isrc.len() - 1
    }
    pub fn xfmr(&mut self, a: usize, b: usize, c: usize, d: usize, t: f64) {
        self.xfmr.push((a, b, c, d, t));
    }
    pub fn port(&mut self, a: usize, b: usize) -> usize {
        self.ports.push((a, b));
        self.ports.len() - 1
    }
    pub fn output(&mut self, a: usize, b: usize) -> usize {
        self.outputs.push((a, b));
        self.outputs.len() - 1
    }
}

/// The step the nonlinear models discretise their own states with.
#[derive(Clone, Copy, Debug)]
pub struct StepCtx {
    pub h: f64,
    pub integ: Integrator,
}

/// The nonlinear ports' currents `f(v)` and Jacobian.
pub trait Nonlinear {
    /// Currents into `i` and `d i_r / d v_c` into `jac[r][c]` (cleared by
    /// the caller).
    fn eval(&self, ctx: StepCtx, v: &[f64], i: &mut [f64], jac: &mut [[f64; MAXK]; MAXK]);
    /// The sample is accepted at port voltages `v`.
    fn commit(&mut self, ctx: StepCtx, v: &[f64]);
}

#[derive(Clone, Copy, Debug)]
struct Reactive {
    capacitor: bool,
    g: f64,
    /// Physical voltage and current (a to b) at the last sample.
    v: f64,
    i: f64,
}

#[derive(Clone, Debug)]
pub struct Dk {
    pub ctx: StepCtx,
    k: usize,
    ns: usize,
    nu: usize,
    no: usize,
    cols: usize,
    /// Rows: ports (k), reactive voltages (ns), outputs (no); columns:
    /// histories (ns), sources (nu), port currents (k). Row major.
    d: Vec<f64>,
    react: Vec<Reactive>,
    /// The port block of `d` (port voltages from port currents).
    kmat: [[f64; MAXK]; MAXK],
    /// Port voltages of the last sample (the Newton guess).
    v: [f64; MAXK],
    /// Scratch: the column vector [J; u; f].
    z: Vec<f64>,
    pub tol: f64,
    /// Relative Newton step under which the point is accepted.
    pub step_tol: f64,
    pub max_iter: usize,
    /// Largest Newton step per port and iteration, volts.
    pub max_dv: f64,
    pub stats: Stats,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
    pub samples: u64,
    pub iterations: u64,
    pub max_iterations: usize,
    pub failures: u64,
    pub sanitized: u64,
}

fn lu_solve(a: &mut [f64], n: usize, b: &mut [f64], nrhs: usize) -> Result<(), String> {
    // Gaussian elimination with partial pivoting; b is n x nrhs row major.
    let scale = a.iter().fold(0.0f64, |m, x| m.max(x.abs()));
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
        if best.partial_cmp(&(scale * 1e-18)) != Some(std::cmp::Ordering::Greater) {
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
/// singular.
#[inline]
fn solve_k<const K: usize>(a: &mut [[f64; K]; K], b: &mut [f64; K]) -> bool {
    for col in 0..K {
        let mut piv = col;
        let mut best = a[col][col].abs();
        for (r, row) in a.iter().enumerate().skip(col + 1) {
            if row[col].abs() > best {
                best = row[col].abs();
                piv = r;
            }
        }
        // Also false for NaN.
        if best.partial_cmp(&1e-300) != Some(std::cmp::Ordering::Greater) {
            return false;
        }
        a.swap(col, piv);
        b.swap(col, piv);
        let inv = 1.0 / a[col][col];
        for r in col + 1..K {
            let m = a[r][col] * inv;
            if m == 0.0 {
                continue;
            }
            for c in col..K {
                a[r][c] -= m * a[col][c];
            }
            b[r] -= m * b[col];
        }
    }
    for col in (0..K).rev() {
        let mut s = b[col];
        for k in col + 1..K {
            s -= a[col][k] * b[k];
        }
        b[col] = s / a[col][col];
    }
    true
}

/// Newton for each port count, so the loops unroll to the circuit's size.
macro_rules! newton_by_size {
    ($self:ident, $k:expr, $p:expr, $v:expr, $f:expr, $nl:expr; $($n:literal)*) => {
        match $k {
            $($n => $self.newton::<$n, N>($p, $v, $f, $nl),)*
            _ => unreachable!("port count checked in Dk::new"),
        }
    };
}

impl Dk {
    pub fn new(net: &Netlist, h: f64, integ: Integrator) -> Result<Self, String> {
        let n = net.nodes;
        let nv = net.vsrc.len();
        let nx = net.xfmr.len();
        let m = n + nv + nx;
        let k = net.ports.len();
        if !(1..=MAXK).contains(&k) {
            return Err(format!("{k} nonlinear ports (1 to {MAXK} supported)"));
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
            let (x, y, value) = match *e {
                Elem::R(x, y, v) | Elem::C(x, y, v) | Elem::L(x, y, v) => (x, y, v),
            };
            if !(value.is_finite() && value > 0.0) {
                return Err(format!("element value {value} between nodes {x} and {y}"));
            }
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
        let couple = |a: &mut Vec<f64>, row: usize, node: usize, w: f64| {
            if let Some(i) = idx(node) {
                a[row * m + i] += w;
                a[i * m + row] += w;
            }
        };
        for (s, &(x, y)) in net.vsrc.iter().enumerate() {
            couple(&mut a, n + s, x, 1.0);
            couple(&mut a, n + s, y, -1.0);
        }
        for (s, &(pa, pb, sc, sd, t)) in net.xfmr.iter().enumerate() {
            // Branch current j into `a`; the other winding carries -t j
            // into `c`. Constraint row: v_a - v_b - t (v_c - v_d) = 0.
            let row = n + nv + s;
            couple(&mut a, row, pa, 1.0);
            couple(&mut a, row, pb, -1.0);
            couple(&mut a, row, sc, -t);
            couple(&mut a, row, sd, t);
        }
        let ns = react.len();
        let nu = nv + net.isrc.len();
        let cols = ns + nu + k;
        // B: m x cols.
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
        // Selector rows.
        let mut sel: Vec<(usize, usize)> = net.ports.clone();
        sel.extend(react_nodes.iter().copied());
        sel.extend(net.outputs.iter().copied());
        let no = net.outputs.len();
        let mut d = vec![0.0; sel.len() * cols];
        for (r, &(x, y)) in sel.iter().enumerate() {
            for c in 0..cols {
                let vx = idx(x).map_or(0.0, |i| b[i * cols + c]);
                let vy = idx(y).map_or(0.0, |i| b[i * cols + c]);
                d[r * cols + c] = vx - vy;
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
            cols,
            d,
            react,
            v: [0.0; MAXK],
            z: vec![0.0; cols],
            tol: 1e-9,
            step_tol: 1e-7,
            max_iter: 60,
            max_dv: 40.0,
            stats: Stats::default(),
        })
    }

    /// Carry the physical state (element voltages and currents, port
    /// voltages) into a solver for the same netlist, at any step.
    pub fn take_state(&mut self, other: &Dk) {
        for (a, b) in self.react.iter_mut().zip(&other.react) {
            a.v = b.v;
            a.i = b.i;
        }
        self.v = other.v;
    }

    /// Port voltages at the last accepted sample.
    pub fn ports(&self) -> &[f64] {
        &self.v[..self.k]
    }

    /// Largest port voltage magnitude at the last sample (runaway check).
    pub fn largest_port(&self) -> f64 {
        self.v[..self.k].iter().fold(0.0f64, |m, x| m.max(x.abs()))
    }

    /// Damped Newton on `v = p + K f(v)`; `f` holds the currents at the
    /// accepted `v`.
    #[inline]
    fn newton<const K: usize, N: Nonlinear>(
        &self,
        p: &[f64; MAXK],
        v: &mut [f64; MAXK],
        f: &mut [f64; MAXK],
        nl: &N,
    ) -> (usize, bool) {
        let km = &self.kmat;
        let mut jf = [[0.0; MAXK]; MAXK];
        for it in 0..self.max_iter {
            for row in jf.iter_mut().take(K) {
                *row = [0.0; MAXK];
            }
            nl.eval(self.ctx, &v[..K], &mut f[..K], &mut jf);
            let mut r = [0.0; K];
            let mut worst = 0.0f64;
            for q in 0..K {
                let mut kf = 0.0;
                for t in 0..K {
                    kf += km[q][t] * f[t];
                }
                r[q] = p[q] + kf - v[q];
                worst = worst.max(r[q].abs() / (1.0 + v[q].abs()));
            }
            if worst < self.tol {
                return (it + 1, true);
            }
            if !worst.is_finite() {
                break;
            }
            // J = K Jf - I; Jf has a few entries per row (a tube's grid
            // and plate, the core), so skip its zeros.
            let mut jac = [[0.0; K]; K];
            for t in 0..K {
                for c in 0..K {
                    let x = jf[t][c];
                    if x != 0.0 {
                        for q in 0..K {
                            jac[q][c] += km[q][t] * x;
                        }
                    }
                }
            }
            for q in 0..K {
                jac[q][q] -= 1.0;
                r[q] = -r[q];
            }
            if !solve_k(&mut jac, &mut r) {
                break;
            }
            let mut scale = 1.0f64;
            let mut step = 0.0f64;
            for q in 0..K {
                if r[q].abs() * scale > self.max_dv {
                    scale = self.max_dv / r[q].abs();
                }
                step = step.max(r[q].abs() / (1.0 + v[q].abs()));
            }
            for q in 0..K {
                v[q] += scale * r[q];
            }
            if scale == 1.0 && step < self.step_tol {
                // Converged on the step: carry the currents to the new
                // point to first order instead of evaluating again.
                for t in 0..K {
                    let mut d = 0.0;
                    for c in 0..K {
                        d += jf[t][c] * r[c];
                    }
                    f[t] += d;
                }
                return (it + 1, true);
            }
        }
        (self.max_iter, false)
    }

    /// One sample: sources `u`, outputs into `out`. Returns whether Newton
    /// converged. Unconverged, the last finite iterate is accepted (the
    /// caller decides whether to retry with substeps).
    pub fn step<N: Nonlinear>(&mut self, u: &[f64], nl: &mut N, out: &mut [f64]) -> bool {
        let (k, ns, nu, cols) = (self.k, self.ns, self.nu, self.cols);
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
        let mut sane = true;
        for (s, &x) in u.iter().enumerate().take(nu) {
            let x = if x.is_finite() {
                x
            } else {
                sane = false;
                0.0
            };
            self.z[ns + s] = x;
        }
        if !sane {
            self.stats.sanitized += 1;
        }
        let lin = ns + nu;
        let mut p = [0.0; MAXK];
        for (r, pr) in p.iter_mut().enumerate().take(k) {
            let row = &self.d[r * cols..r * cols + lin];
            *pr = row.iter().zip(&self.z[..lin]).map(|(a, b)| a * b).sum();
        }
        let mut v = self.v;
        let mut f = [0.0; MAXK];
        let (iters, converged) = newton_by_size!(
            self, k, &p, &mut v, &mut f, nl;
            1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16
        );
        self.stats.samples += 1;
        self.stats.iterations += iters as u64;
        self.stats.max_iterations = self.stats.max_iterations.max(iters);
        if !converged {
            self.stats.failures += 1;
            if !v[..k].iter().all(|x| x.is_finite()) {
                // Hold the last good point.
                v = self.v;
            }
            let mut jf = [[0.0; MAXK]; MAXK];
            nl.eval(self.ctx, &v[..k], &mut f[..k], &mut jf);
        }
        self.z[lin..lin + k].copy_from_slice(&f[..k]);
        // Reactive voltages, then currents.
        for j in 0..ns {
            let row = &self.d[(k + j) * cols..(k + j + 1) * cols];
            let vj: f64 = row.iter().zip(&self.z).map(|(a, b)| a * b).sum();
            let r = &mut self.react[j];
            let hist = self.z[j];
            r.i = if r.capacitor {
                r.g * vj - hist
            } else {
                r.g * vj + hist
            };
            r.v = vj;
        }
        for (o, y) in out.iter_mut().enumerate().take(self.no) {
            let row = &self.d[(k + ns + o) * cols..(k + ns + o + 1) * cols];
            *y = row.iter().zip(&self.z).map(|(a, b)| a * b).sum();
        }
        nl.commit(self.ctx, &v[..k]);
        self.v = v;
        converged
    }
}
