//! A small nodal DK-method solver (reference model, not engine code).
//!
//! Copied from the study's `harm_circuit_study/dk.rs` with one change: a
//! step commits nothing unless its solve is finite and passes a residual
//! check (`step` returns false and leaves every state as it was), so the
//! caller can retry with substeps or hold the last valid state.
//!
//! The circuit is a netlist of linear resistors, capacitors and inductors,
//! voltage and current sources, and nonlinear ports. Each reactive element
//! is discretised by its companion model (trapezoidal at the audio rate,
//! backward Euler for the DC settle, where its damping kills every mode);
//! the linear system is then constant, so its inverse is folded once into
//! the maps from (element histories, sources, port currents) to (port
//! voltages, element voltages, outputs). Per sample only the nonlinear
//! ports are solved: `v = p + K f(v)` by damped Newton (`K` ports, here up
//! to 6), the rest is matrix-vector products. This is the K-method of
//! Borin, De Poli and Rocchesso and the nodal DK method of Holters and
//! Zoelzer ("Physical modelling of a wah-wah effect pedal as a case study
//! for application of the nodal DK method to circuits with variable
//! parts", DAFx 2011), without the variable-part update.

fn env_f64(name: &str, default: f64) -> f64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// Most nonlinear ports a circuit may have.
pub const MAXK: usize = 8;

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
    /// Port voltages of the last two samples (the Newton guess).
    v: [f64; MAXK],
    v1: [f64; MAXK],
    /// Scratch: the column vector [J; u; f].
    z: Vec<f64>,
    pub tol: f64,
    /// Relative Newton step under which the point is accepted.
    pub step_tol: f64,
    pub max_iter: usize,
    /// Largest Newton step per port and iteration, volts.
    pub max_dv: f64,
    /// Largest relative residual a committed point may have.
    pub accept_tol: f64,
    /// Guess weight on the last step (1: linear extrapolation, 0: hold).
    pub extrapolate: f64,
    pub stats: Stats,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
    pub samples: u64,
    pub iterations: u64,
    pub max_iterations: usize,
    pub failures: u64,
    pub sanitized: u64,
    /// Cycles: before Newton, Newton, after (profiling).
    pub cyc: [u64; 3],
}

#[inline]
fn cycles() -> u64 {
    #[cfg(target_arch = "x86_64")]
    unsafe {
        core::arch::x86_64::_rdtsc()
    }
    #[cfg(not(target_arch = "x86_64"))]
    0
}

fn lu_solve(a: &mut [f64], n: usize, b: &mut [f64], nrhs: usize) {
    // Gaussian elimination with partial pivoting; b is n x nrhs row major.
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
        assert!(best > 1e-300, "singular circuit matrix (column {col})");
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

impl Dk {
    pub fn new(net: &Netlist, h: f64, integ: Integrator) -> Self {
        let n = net.nodes;
        let nv = net.vsrc.len();
        let m = n + nv;
        let k = net.ports.len();
        assert!(k <= MAXK);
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
        lu_solve(&mut a, m, &mut b, cols);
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
        let mut flushed = 0usize;
        for row in d.chunks_mut(cols) {
            let big = row.iter().fold(0.0f64, |a, &b| a.max(b.abs()));
            for x in row.iter_mut() {
                if x.abs() < big * 1e-15 && *x != 0.0 {
                    *x = 0.0;
                    flushed += 1;
                }
            }
        }
        if std::env::var("DK_VERBOSE").is_ok() {
            let sub = d.iter().filter(|x| x.is_subnormal()).count();
            eprintln!(
                "dk: {} x {cols} map, {flushed} remnants flushed, {sub} subnormal left",
                d.len() / cols
            );
        }
        let mut kmat = [[0.0; MAXK]; MAXK];
        for (q, row) in kmat.iter_mut().enumerate().take(k) {
            for (t, x) in row.iter_mut().enumerate().take(k) {
                *x = d[q * cols + ns + nu + t];
            }
        }
        Dk {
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
            v1: [0.0; MAXK],
            z: vec![0.0; cols],
            tol: env_f64("DK_TOL", 1e-9),
            step_tol: env_f64("DK_STEP_TOL", 1e-7),
            max_iter: env_f64("DK_MAX_ITER", 60.0) as usize,
            max_dv: env_f64("DK_MAX_DV", 40.0),
            accept_tol: 1e-6,
            extrapolate: env_f64("DK_EXTRAPOLATE", 0.0),
            stats: Stats::default(),
        }
    }

    /// Carry the physical state (element voltages and currents, port
    /// voltages) into a solver for the same netlist at another step.
    pub fn take_state(&mut self, other: &Dk) {
        for (a, b) in self.react.iter_mut().zip(&other.react) {
            a.v = b.v;
            a.i = b.i;
        }
        self.v = other.v;
        self.v1 = other.v;
    }

    /// Damped Newton on `v = p + K f(v)` with the sizes known at compile
    /// time (the loops unroll); `f` holds the currents at the accepted `v`.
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
        // The iterate with the smallest residual, as the fallback.
        let mut best = (f64::INFINITY, [0.0; MAXK]);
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
            if worst < best.0 {
                best = (worst, *f);
            }
            // J = K Jf - I; solve J dv = -r.
            let mut jac = [[0.0; K]; K];
            for q in 0..K {
                for c in 0..K {
                    let mut x = 0.0;
                    for t in 0..K {
                        x += km[q][t] * jf[t][c];
                    }
                    jac[q][c] = x;
                }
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
                // point to first order (the error is second order in a
                // step this small) instead of evaluating again.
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
        // Not converged: the caller evaluates the currents at the last
        // iterate. (Tried: the lowest-residual iterate's currents with the
        // port voltages the network gives for them. It diverges: the
        // magnetising flux follows those voltages far off.)
        let _ = best;
        (self.max_iter, false)
    }

    /// One sample: sources `u`, outputs into `out`. Returns the Newton
    /// iterations.
    pub fn step<N: Nonlinear>(&mut self, u: &[f64], nl: &mut N, out: &mut [f64]) -> bool {
        let c0 = cycles();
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
        // Guess: linear extrapolation of the last two samples (or the last
        // sample's point).
        let mut v = [0.0; MAXK];
        for q in 0..k {
            v[q] = self.v[q] + self.extrapolate * (self.v[q] - self.v1[q]);
        }
        let mut f = [0.0; MAXK];
        let c1 = cycles();
        let (iters, converged) = match k {
            5 => self.newton::<5, N>(&p, &mut v, &mut f, nl),
            6 => self.newton::<6, N>(&p, &mut v, &mut f, nl),
            _ => self.newton::<MAXK, N>(&p, &mut v, &mut f, nl),
        };
        self.stats.samples += 1;
        self.stats.iterations += iters as u64;
        self.stats.max_iterations = self.stats.max_iterations.max(iters);
        // Accept only a finite point whose residual (at the currents the
        // network will be updated with) is small; otherwise commit nothing.
        let mut ok = converged;
        if ok {
            let mut worst = 0.0f64;
            for q in 0..k {
                let mut kf = 0.0;
                for t in 0..k {
                    kf += self.kmat[q][t] * f[t];
                }
                let r = (p[q] + kf - v[q]).abs() / (1.0 + v[q].abs());
                // NaN fails the comparison below.
                worst = if r.is_finite() {
                    worst.max(r)
                } else {
                    f64::INFINITY
                };
            }
            ok = worst < self.accept_tol;
        }
        if !ok {
            self.stats.failures += 1;
            self.stats.cyc[1] += cycles() - c1;
            return false;
        }
        let c2 = cycles();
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
        self.v1 = self.v;
        self.v = v;
        let c3 = cycles();
        self.stats.cyc[0] += c1 - c0;
        self.stats.cyc[1] += c2 - c1;
        self.stats.cyc[2] += c3 - c2;
        let _ = iters;
        true
    }
}
