//! Sparse nodal solver for Expert playback.
//!
//! Eliminate ideal voltage sources by forming supernodes. Condense passive
//! degree-two nodes, pin the output and all nonlinear contacts, then compile
//! the sparse LU tape before playback. Each Newton iteration uses junction
//! limiting and verifies the physical KCL residual at unlimited voltages.
//! A bad pivot rejects the trial instead of starting a dense solve in RT.

use super::compile::{AMP_BOUND, Deadline, Plan, Slot, TerminalLoad};
use super::deck::Deck;
use super::gate::Reject;
use super::lane::{
    AVERAGE_EVALS, Invalid, LaneStats, PAIR_EVALS, TICK_EVALS, Tick, TickKind, WINDOW_TICKS,
};
use crate::harmonics::circuit::load::{LoadFit, LoadState};
use crate::harmonics::circuit::solver::dk::{Elem, Integrator, StepCtx};
use std::collections::VecDeque;
use std::sync::Arc;

const FIXED: usize = usize::MAX;
const NO_ACT: u16 = u16::MAX;
const PREDICT_MAX: usize = 2;
const STEP_TOL: f64 = 1e-5;
const MAX_DV: f64 = 160.0;
const PIVOT_FLOOR: f64 = 1e-18;
const DC_EVALS: usize = 60;
const DC_STEPS: usize = 4000;
const DC_RAMP_STEP: f64 = 1e-3;
const DC_LONGEST: f64 = 1e4;
const DC_MAX_INDUCTOR_G: f64 = 1e6;
const SETTLE_S: f64 = 0.02;

/// Supernode mapping from raw deck nodes `0..=plan.nodes` to free supernodes.
#[derive(Clone, Debug)]
struct SuperGraph {
    /// Raw node -> free supernode index (`FIXED` if tied to ground via V-sources).
    super_of: Vec<usize>,
    /// Unscaled DC voltage offset relative to the supernode root (or ground if `FIXED`).
    dc_off: Vec<f64>,
    /// Input voltage coefficient (`+1`, `-1`, or `0`) for nodes in ground's V-tree.
    in_coeff: Vec<f64>,
    n_free: usize,
}

impl SuperGraph {
    fn build(plan: &Plan) -> Result<Self, String> {
        let n_raw = plan.nodes + 1;
        let mut adj: Vec<Vec<(usize, f64, f64)>> = vec![Vec::new(); n_raw];
        for (k, &(plus, minus)) in plan.vsrc.iter().enumerate() {
            let (dc, inc) = if k == 0 {
                (0.0, 1.0)
            } else {
                (plan.volts[k], 0.0)
            };
            // V[plus] - V[minus] = dc + inc * u_in
            adj[minus].push((plus, dc, inc));
            adj[plus].push((minus, -dc, -inc));
        }

        let mut visited = vec![false; n_raw];
        let mut super_of = vec![FIXED; n_raw];
        let mut dc_off = vec![0.0; n_raw];
        let mut in_coeff = vec![0.0; n_raw];
        let mut q = VecDeque::new();

        // Check for voltage source loops by counting tree edges vs total vsrc edges.
        let mut tree_edges = 0usize;

        // Ground component -> FIXED.
        visited[0] = true;
        q.push_back(0);
        while let Some(u) = q.pop_front() {
            for &(v, d, ic) in &adj[u] {
                if !visited[v] {
                    visited[v] = true;
                    tree_edges += 1;
                    super_of[v] = FIXED;
                    dc_off[v] = dc_off[u] + d;
                    in_coeff[v] = in_coeff[u] + ic;
                    q.push_back(v);
                }
            }
        }

        // Free components -> supernode 0..n_free.
        let mut n_free = 0usize;
        for root in 1..n_raw {
            if visited[root] {
                continue;
            }
            let sid = n_free;
            n_free += 1;
            visited[root] = true;
            super_of[root] = sid;
            dc_off[root] = 0.0;
            in_coeff[root] = 0.0;
            q.push_back(root);
            while let Some(u) = q.pop_front() {
                for &(v, d, ic) in &adj[u] {
                    if !visited[v] {
                        visited[v] = true;
                        tree_edges += 1;
                        super_of[v] = sid;
                        dc_off[v] = dc_off[u] + d;
                        in_coeff[v] = in_coeff[u] + ic;
                        q.push_back(v);
                    }
                }
            }
        }

        if tree_edges != plan.vsrc.len() {
            return Err("voltage source loop in supernode graph".into());
        }

        Ok(Self {
            super_of,
            dc_off,
            in_coeff,
            n_free,
        })
    }
}

#[derive(Clone, Debug)]
struct CondenseOp {
    node: usize,
    inv_diag: f64,
    /// `(neighbor_free_idx, G[node, neighbor])`
    nbrs: Vec<(usize, f64)>,
}

#[derive(Clone, Copy, Debug)]
struct ReactiveRec {
    capacitor: bool,
    a: usize,
    b: usize,
    sa: usize,
    sb: usize,
    g: f64,
    v: f64,
    i: f64,
}

#[derive(Clone, Copy, Debug)]
struct PortMap {
    /// Active permuted indices (`NO_ACT` if fixed).
    sa: u16,
    sb: u16,
    dc_off: f64,
    in_coeff: f64,
}

#[derive(Clone, Copy, Debug)]
struct StampTarget {
    len: u8,
    slots: [u16; 4],
    signs: [f64; 4],
}

impl StampTarget {
    fn empty() -> Self {
        Self {
            len: 0,
            slots: [0; 4],
            signs: [0.0; 4],
        }
    }
    fn push(&mut self, slot: u16, sign: f64) {
        // Combine duplicate slots if any.
        for i in 0..self.len as usize {
            if self.slots[i] == slot {
                self.signs[i] += sign;
                return;
            }
        }
        let idx = self.len as usize;
        debug_assert!(idx < 4);
        self.slots[idx] = slot;
        self.signs[idx] = sign;
        self.len += 1;
    }
}

#[derive(Clone, Copy, Debug)]
struct PivotRowOp {
    rp_slot: u16,
    row: u16,
    ops_start: u32,
    ops_end: u32,
}

#[derive(Clone, Copy, Debug)]
struct PivotStep {
    diag_slot: u16,
    rows_start: u32,
    rows_end: u32,
}

#[derive(Clone, Copy, Debug)]
struct BackStep {
    diag_slot: u16,
    row: u16,
    ops_start: u32,
    ops_end: u32,
}

#[derive(Clone, Debug)]
struct SparsePlan {
    ctx: StepCtx,
    sg: SuperGraph,
    n_act: usize,
    /// `perm_to_free[perm_idx] = free_supernode_idx`
    perm_to_free: Vec<usize>,
    /// Static condensation operations in forward elimination order.
    condense_ops: Vec<CondenseOp>,
    /// Base linear residual vectors on `0..n_free` (before condensation).
    r_dc_free: Vec<f64>,
    r_in_free: Vec<f64>,
    /// Output node info.
    out_raw: usize,
    out_free: usize,
    out_perm: u16,
    /// Condensed linear conductance matrix in CSR on active permuted indices `0..n_act`.
    g_lin_row_ptr: Vec<u32>,
    g_shunt: Vec<f64>,
    g_lin_col: Vec<u16>,
    g_lin_val: Vec<f64>,
    /// Sparse LU structure on `0..n_act`.
    nnz: usize,
    /// Initial linear values copied into `mat` before stamping nonlinear slopes.
    g_base: Vec<f64>,
    /// Coordinates `(row, col)` of each slot `0..nnz` (for conditioning).
    slot_rc: Vec<(u16, u16)>,
    /// Flat LU elimination tape.
    pivots: Vec<PivotStep>,
    pivot_rows: Vec<PivotRowOp>,
    elim_ops: Vec<(u16, u16)>, // (dst_slot, src_slot)
    /// Flat back-substitution tape.
    back_steps: Vec<BackStep>,
    back_ops: Vec<(u16, u16)>, // (col, slot)
    /// Port mappings and precomputed Jacobian stamp targets.
    ports: Vec<PortMap>,
    diag_stamps: Vec<StampTarget>,
    offdiag_stamps: Vec<StampTarget>,
    offdiag_pairs: Vec<(usize, usize)>,
    slots: Arc<[Slot]>,
    has_limits: bool,
    /// Reactive elements template.
    react_template: Vec<ReactiveRec>,
}

impl SparsePlan {
    fn build(plan: &Plan, load_g: f64, ctx: StepCtx) -> Result<Self, String> {
        let sg = SuperGraph::build(plan)?;
        let n_free = sg.n_free;
        // The setup matrix has at most 64² entries. Each slot index fits
        // below NO_ACT and even a fully dense LU tape fits u32 offsets.
        if n_free > super::Size::EXPERT.nodes
            || n_free
                .checked_mul(n_free)
                .is_none_or(|n| n >= NO_ACT as usize)
        {
            return Err("sparse supernode budget exceeded".into());
        }
        let trap = matches!(ctx.integ, Integrator::Trapezoidal);
        let f = if trap { 2.0 / ctx.h } else { 1.0 / ctx.h };

        // Dense G_full on 0..n_free for setup & static condensation.
        // Track row sums independently. Adding a tiny shunt to the diagonal
        // and subtracting two large capacitor currents can lose the entire
        // common-mode signal. Evaluate branches by voltage differences.
        let mut shunt = vec![0.0; n_free];
        let mut g_full = vec![0.0f64; n_free * n_free];
        let mut r_dc_free = vec![0.0f64; n_free];
        let mut r_in_free = vec![0.0f64; n_free];

        let mut stamp_lin = |a: usize, b: usize, g: f64| {
            let sa = sg.super_of[a];
            let sb = sg.super_of[b];
            // Branches internal to an ideal voltage-source supernode carry
            // physical current but contribute exactly zero net KCL. Stamping
            // both sides can round away unrelated, much smaller currents.
            if sa == sb {
                return;
            }
            if sa != FIXED {
                g_full[sa * n_free + sa] += g;
            }
            if sb != FIXED {
                g_full[sb * n_free + sb] += g;
            }
            if sa != FIXED && sb != FIXED {
                g_full[sa * n_free + sb] -= g;
                g_full[sb * n_free + sa] -= g;
            } else if sa != FIXED {
                shunt[sa] += g;
            } else if sb != FIXED {
                shunt[sb] += g;
            }
            let d_dc = sg.dc_off[a] - sg.dc_off[b];
            let d_in = sg.in_coeff[a] - sg.in_coeff[b];
            if sa != FIXED {
                r_dc_free[sa] += g * d_dc;
                r_in_free[sa] += g * d_in;
            }
            if sb != FIXED {
                r_dc_free[sb] -= g * d_dc;
                r_in_free[sb] -= g * d_in;
            }
        };

        let mut react_template = Vec::new();
        for &elem in &plan.elems {
            match elem {
                Elem::R(a, b, r) => stamp_lin(a, b, 1.0 / r),
                Elem::C(a, b, c) => {
                    let g = c * f;
                    stamp_lin(a, b, g);
                    react_template.push(ReactiveRec {
                        capacitor: true,
                        a,
                        b,
                        sa: sg.super_of[a],
                        sb: sg.super_of[b],
                        g,
                        v: 0.0,
                        i: 0.0,
                    });
                }
                Elem::L(a, b, l) => {
                    let g = 1.0 / (l * f);
                    stamp_lin(a, b, g);
                    react_template.push(ReactiveRec {
                        capacitor: false,
                        a,
                        b,
                        sa: sg.super_of[a],
                        sb: sg.super_of[b],
                        g,
                        v: 0.0,
                        i: 0.0,
                    });
                }
            }
        }
        // External load conductance at output node to ground.
        stamp_lin(plan.out, 0, load_g);

        // Ideal DC current sources: from -> to.
        for (&(from, to), &amps) in plan.isrc.iter().zip(&plan.amps) {
            let sf = sg.super_of[from];
            let st = sg.super_of[to];
            if sf == st {
                continue;
            }
            if sf != FIXED {
                r_dc_free[sf] += amps;
            }
            if st != FIXED {
                r_dc_free[st] -= amps;
            }
        }

        // Partition free supernodes into active (touched by nonlinear ports or output)
        // vs purely linear.
        let mut is_active = vec![false; n_free];
        let out_free = sg.super_of[plan.out];
        if out_free != FIXED {
            is_active[out_free] = true;
        }
        for &(a, b) in &plan.ports {
            let sa = sg.super_of[a];
            let sb = sg.super_of[b];
            if sa != FIXED {
                is_active[sa] = true;
            }
            if sb != FIXED {
                is_active[sb] = true;
            }
        }

        // Static condensation of purely linear supernodes with degree <= 2.
        let mut eliminated = vec![false; n_free];
        let mut condense_ops = Vec::new();
        {
            loop {
                let mut picked = None;
                for l in 0..n_free {
                    if is_active[l] || eliminated[l] {
                        continue;
                    }
                    let diag = g_full[l * n_free + l];
                    if diag.abs() <= 1e-18 || !diag.is_finite() {
                        continue;
                    }
                    let mut deg = 0usize;
                    for j in 0..n_free {
                        if j != l && !eliminated[j] && g_full[l * n_free + j].abs() > 1e-30 {
                            deg += 1;
                        }
                    }
                    if deg <= 2 {
                        picked = Some(l);
                        break;
                    }
                }
                let Some(l) = picked else { break };
                let inv_diag = 1.0 / g_full[l * n_free + l];
                let mut nbrs = Vec::with_capacity(2);
                for j in 0..n_free {
                    if j != l && !eliminated[j] {
                        let glj = g_full[l * n_free + j];
                        if glj.abs() > 1e-30 {
                            nbrs.push((j, glj));
                        }
                    }
                }
                for &(i, gli) in &nbrs {
                    let factor = gli * inv_diag;
                    let eliminated_shunt = shunt[l];
                    shunt[i] -= factor * eliminated_shunt;
                    for &(j, glj) in &nbrs {
                        g_full[i * n_free + j] -= factor * glj;
                    }
                }
                eliminated[l] = true;
                condense_ops.push(CondenseOp {
                    node: l,
                    inv_diag,
                    nbrs,
                });
            }
        }

        let remaining: Vec<usize> = (0..n_free).filter(|&i| !eliminated[i]).collect();
        let n_act = remaining.len();
        if n_act == 0 {
            return Err("no active supernodes".into());
        }
        let mut free_to_rem = vec![usize::MAX; n_free];
        for (idx, &f_idx) in remaining.iter().enumerate() {
            free_to_rem[f_idx] = idx;
        }

        // Build structural sparsity pattern on `0..n_act` (in `remaining` numbering).
        let mut adj_dir = vec![vec![false; n_act]; n_act];
        for i in 0..n_act {
            adj_dir[i][i] = true;
            let fi = remaining[i];
            for j in 0..n_act {
                let fj = remaining[j];
                if g_full[fi * n_free + fj].abs() > 1e-30 {
                    adj_dir[i][j] = true;
                }
            }
        }
        let mut mark_pair = |a: usize, b: usize, c: usize, d: usize| {
            let rows = [sg.super_of[a], sg.super_of[b]];
            let cols = [sg.super_of[c], sg.super_of[d]];
            if rows[0] == rows[1] || cols[0] == cols[1] {
                return;
            }
            for &r in &rows {
                if r == FIXED {
                    continue;
                }
                let ri = free_to_rem[r];
                for &col in &cols {
                    if col == FIXED {
                        continue;
                    }
                    let ci = free_to_rem[col];
                    adj_dir[ri][ci] = true;
                }
            }
        };
        for &(a, b) in &plan.ports {
            mark_pair(a, b, a, b);
        }
        for &(p1, p2) in &plan.offdiag {
            let (a, b) = plan.ports[p1];
            let (c, d) = plan.ports[p2];
            mark_pair(a, b, c, d);
        }

        // Markowitz minimum-degree ordering on directed graph `adj_dir`.
        let mut sim = adj_dir.clone();
        let mut used = vec![false; n_act];
        let mut order = Vec::with_capacity(n_act);
        for _ in 0..n_act {
            let mut best = 0usize;
            let mut best_score = (usize::MAX, usize::MAX);
            for k in 0..n_act {
                if used[k] {
                    continue;
                }
                let r_deg = (0..n_act)
                    .filter(|&j| !used[j] && j != k && sim[k][j])
                    .count();
                let c_deg = (0..n_act)
                    .filter(|&i| !used[i] && i != k && sim[i][k])
                    .count();
                let score = (r_deg * c_deg, r_deg + c_deg);
                if score < best_score {
                    best_score = score;
                    best = k;
                }
            }
            order.push(best);
            used[best] = true;
            // Symbolic fill-in.
            let mut rows = Vec::new();
            let mut cols = Vec::new();
            for i in 0..n_act {
                if !used[i] && sim[i][best] {
                    rows.push(i);
                }
            }
            for j in 0..n_act {
                if !used[j] && sim[best][j] {
                    cols.push(j);
                }
            }
            for &r in &rows {
                for &c in &cols {
                    sim[r][c] = true;
                }
            }
        }

        let mut perm_to_free = vec![0usize; n_act];
        let mut free_to_perm = vec![NO_ACT; n_free];
        let mut rem_to_perm = vec![0usize; n_act];
        for (p_idx, &rem_idx) in order.iter().enumerate() {
            let f_idx = remaining[rem_idx];
            perm_to_free[p_idx] = f_idx;
            free_to_perm[f_idx] = p_idx as u16;
            rem_to_perm[rem_idx] = p_idx;
        }

        // Symbolic Gaussian elimination in permuted order to get exact fill-in pattern.
        let mut filled = vec![vec![false; n_act]; n_act];
        for i in 0..n_act {
            for j in 0..n_act {
                if adj_dir[i][j] {
                    filled[rem_to_perm[i]][rem_to_perm[j]] = true;
                }
            }
        }
        for p in 0..n_act {
            filled[p][p] = true;
            for r in (p + 1)..n_act {
                if filled[r][p] {
                    for c in (p + 1)..n_act {
                        if filled[p][c] {
                            filled[r][c] = true;
                        }
                    }
                }
            }
        }

        // Assign compact slot IDs in row-major order.
        let mut slot_of = vec![vec![NO_ACT; n_act]; n_act];
        let mut slot_rc = Vec::new();
        for r in 0..n_act {
            for c in 0..n_act {
                if filled[r][c] {
                    let s = slot_rc.len() as u16;
                    slot_of[r][c] = s;
                    slot_rc.push((r as u16, c as u16));
                }
            }
        }
        let nnz = slot_rc.len();

        // Fill constant linear conductance base `g_base` and CSR `g_lin`.
        let mut g_base = vec![0.0f64; nnz];
        let mut g_lin_row_ptr = Vec::with_capacity(n_act + 1);
        let mut g_lin_col = Vec::new();
        let mut g_lin_val = Vec::new();
        g_lin_row_ptr.push(0);
        for r in 0..n_act {
            let fr = perm_to_free[r];
            for c in 0..n_act {
                let fc = perm_to_free[c];
                let val = g_full[fr * n_free + fc];
                if val.abs() > 1e-30 {
                    let s = slot_of[r][c];
                    debug_assert_ne!(s, NO_ACT);
                    g_base[s as usize] = val;
                    if r != c {
                        g_lin_col.push(c as u16);
                        g_lin_val.push(val);
                    }
                }
            }
            g_lin_row_ptr.push(g_lin_col.len() as u32);
        }

        // Compile flat LU elimination tape.
        let mut pivots = Vec::with_capacity(n_act);
        let mut pivot_rows = Vec::new();
        let mut elim_ops = Vec::new();
        for p in 0..n_act {
            let rows_start = pivot_rows.len() as u32;
            let mut right_cols = Vec::new();
            for c in (p + 1)..n_act {
                if filled[p][c] {
                    right_cols.push((c, slot_of[p][c]));
                }
            }
            for r in (p + 1)..n_act {
                if !filled[r][p] {
                    continue;
                }
                let ops_start = elim_ops.len() as u32;
                for &(c, pc_slot) in &right_cols {
                    elim_ops.push((slot_of[r][c], pc_slot));
                }
                let ops_end = elim_ops.len() as u32;
                pivot_rows.push(PivotRowOp {
                    rp_slot: slot_of[r][p],
                    row: r as u16,
                    ops_start,
                    ops_end,
                });
            }
            let rows_end = pivot_rows.len() as u32;
            pivots.push(PivotStep {
                diag_slot: slot_of[p][p],
                rows_start,
                rows_end,
            });
        }

        // Compile flat back-substitution tape.
        let mut back_steps = Vec::with_capacity(n_act);
        let mut back_ops = Vec::new();
        for p in (0..n_act).rev() {
            let ops_start = back_ops.len() as u32;
            for c in (p + 1)..n_act {
                if filled[p][c] {
                    back_ops.push((c as u16, slot_of[p][c]));
                }
            }
            let ops_end = back_ops.len() as u32;
            back_steps.push(BackStep {
                diag_slot: slot_of[p][p],
                row: p as u16,
                ops_start,
                ops_end,
            });
        }

        // Build port mappings and precomputed Jacobian stamp targets.
        let to_perm = |raw: usize| -> u16 {
            let f_idx = sg.super_of[raw];
            if f_idx == FIXED {
                NO_ACT
            } else {
                free_to_perm[f_idx]
            }
        };
        let ports: Vec<PortMap> = plan
            .ports
            .iter()
            .map(|&(a, b)| PortMap {
                sa: to_perm(a),
                sb: to_perm(b),
                dc_off: sg.dc_off[a] - sg.dc_off[b],
                in_coeff: sg.in_coeff[a] - sg.in_coeff[b],
            })
            .collect();

        let make_stamp = |p_row: PortMap, p_col: PortMap| -> StampTarget {
            let mut t = StampTarget::empty();
            if p_row.sa == p_row.sb || p_col.sa == p_col.sb {
                return t;
            }
            let rows = [(p_row.sa, 1.0), (p_row.sb, -1.0)];
            let cols = [(p_col.sa, 1.0), (p_col.sb, -1.0)];
            for &(r, sr) in &rows {
                if r == NO_ACT {
                    continue;
                }
                for &(c, sc) in &cols {
                    if c == NO_ACT {
                        continue;
                    }
                    let slot = slot_of[r as usize][c as usize];
                    debug_assert_ne!(slot, NO_ACT);
                    t.push(slot, sr * sc);
                }
            }
            t
        };

        let diag_stamps: Vec<StampTarget> = ports.iter().map(|&p| make_stamp(p, p)).collect();
        let offdiag_stamps: Vec<StampTarget> = plan
            .offdiag
            .iter()
            .map(|&(r, c)| make_stamp(ports[r], ports[c]))
            .collect();

        let out_perm = if out_free == FIXED {
            NO_ACT
        } else {
            free_to_perm[out_free]
        };

        let has_limits = plan.slots.iter().any(|s| s.model.limits());

        Ok(Self {
            ctx,
            sg,
            n_act,
            g_shunt: perm_to_free.iter().map(|&i| shunt[i]).collect(),
            perm_to_free,
            condense_ops,
            r_dc_free,
            r_in_free,
            out_raw: plan.out,
            out_free,
            out_perm,
            g_lin_row_ptr,
            g_lin_col,
            g_lin_val,
            nnz,
            g_base,
            slot_rc,
            pivots,
            pivot_rows,
            elim_ops,
            back_steps,
            back_ops,
            ports,
            diag_stamps,
            offdiag_stamps,
            offdiag_pairs: plan.offdiag.clone(),
            slots: plan.slots.clone(),
            has_limits,
            react_template,
        })
    }
}

/// Physical state of a sparse nodal solver (rate-independent).
#[derive(Clone, Debug)]
pub struct SparsePhysicalState {
    /// Active permuted node voltages (at current rate's permutation, or full free).
    x_free: Vec<f64>,
    react: Vec<(f64, f64)>,
    devices: Vec<f64>,
    port_v: Vec<f64>,
    port_i: Vec<f64>,
}

/// One compiled step solver (either full step `h` or half step `h/2` or DC BE step).
#[derive(Clone, Debug)]
struct SparseStep {
    sp: Arc<SparsePlan>,
    /// Committed active node voltages (in `sp` permuted order).
    x: Vec<f64>,
    x_last: Vec<f64>,
    /// Full free supernode voltages (for reactive updates).
    x_free: Vec<f64>,
    /// Committed port voltages & currents.
    port_v: Vec<f64>,
    port_i: Vec<f64>,
    /// Committed reactive states.
    react: Vec<ReactiveRec>,
    last_iters: usize,
    tol: f64,
    max_iter: usize,
    max_dv: f64,
    predict: bool,

    // Preallocated scratch (zero allocation in `solve`).
    r_free: Vec<f64>,
    r_eff: Vec<f64>,
    x_trial: Vec<f64>,
    dx_last: Vec<f64>,
    rhs: Vec<f64>,
    mat: Vec<f64>,
    v_raw: Vec<f64>,
    v_lim: Vec<f64>,
    v_next: Vec<f64>,
    v_dv: Vec<f64>,
    amps: Vec<f64>,
    amps_stamp: Vec<f64>,
    jd: Vec<f64>,
    jo: Vec<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SolveError {
    /// A finite sequence of valid Newton steps used its evaluation budget.
    Unsolved,
    /// A bad pivot, nonfinite trial or invalid algebra cannot qualify for
    /// bounded-drive admission, even if it occurs above the drive ceiling.
    Numerical,
}

impl SparseStep {
    fn new(sp: Arc<SparsePlan>) -> Self {
        let n_act = sp.n_act;
        let n_free = sp.sg.n_free;
        let k = sp.ports.len();
        let noff = sp.offdiag_pairs.len();
        let react = sp.react_template.clone();
        Self {
            x: vec![0.0; n_act],
            x_last: vec![0.0; n_act],
            x_free: vec![0.0; n_free],
            port_v: vec![0.0; k],
            port_i: vec![0.0; k],
            react,
            last_iters: usize::MAX,
            tol: 1e-9,
            max_iter: 60,
            max_dv: MAX_DV,
            predict: true,
            r_free: vec![0.0; n_free],
            r_eff: vec![0.0; n_act],
            x_trial: vec![0.0; n_act],
            dx_last: vec![0.0; n_act],
            rhs: vec![0.0; n_act],
            mat: vec![0.0; sp.nnz],
            v_raw: vec![0.0; k],
            v_lim: vec![0.0; k],
            v_next: vec![0.0; k],
            v_dv: vec![0.0; k],
            amps: vec![0.0; k],
            amps_stamp: vec![0.0; k],
            jd: vec![0.0; k],
            jo: vec![0.0; noff],
            sp,
        }
    }

    fn copy_state_from(&mut self, other: &Self) {
        self.x_free.copy_from_slice(&other.x_free);
        for (i, &f_idx) in self.sp.perm_to_free.iter().enumerate() {
            self.x[i] = self.x_free[f_idx];
        }
        self.x_last.copy_from_slice(&self.x);
        self.port_v.copy_from_slice(&other.port_v);
        self.port_i.copy_from_slice(&other.port_i);
        for (r, o) in self.react.iter_mut().zip(&other.react) {
            r.v = o.v;
            r.i = o.i;
        }
        self.last_iters = usize::MAX;
    }

    fn inherit_state(&mut self, other: &Self) {
        self.x.copy_from_slice(&other.x);
        self.x_last.copy_from_slice(&other.x_last);
        self.x_free.copy_from_slice(&other.x_free);
        self.port_v.copy_from_slice(&other.port_v);
        self.port_i.copy_from_slice(&other.port_i);
        for (r, o) in self.react.iter_mut().zip(&other.react) {
            r.v = o.v;
            r.i = o.i;
        }
        self.last_iters = other.last_iters;
    }

    fn set_physical(&mut self, s: &SparsePhysicalState) {
        self.x_free.copy_from_slice(&s.x_free);
        for (i, &f_idx) in self.sp.perm_to_free.iter().enumerate() {
            self.x[i] = self.x_free[f_idx];
        }
        self.x_last.copy_from_slice(&self.x);
        self.port_v.copy_from_slice(&s.port_v);
        self.port_i.copy_from_slice(&s.port_i);
        for (r, &(v, i)) in self.react.iter_mut().zip(&s.react) {
            r.v = v;
            r.i = i;
        }
        self.last_iters = usize::MAX;
    }

    fn snapshot_physical(&self, devices: &[f64]) -> SparsePhysicalState {
        SparsePhysicalState {
            x_free: self.x_free.clone(),
            react: self.react.iter().map(|r| (r.v, r.i)).collect(),
            devices: devices.to_vec(),
            port_v: self.port_v.clone(),
            port_i: self.port_i.clone(),
        }
    }

    #[inline]
    fn solve_linear(sp: &SparsePlan, mat: &mut [f64], rhs: &mut [f64]) -> bool {
        // Fast path: flat precompiled sparse LU tape.
        let mut ok = true;
        for (p_idx, p) in sp.pivots.iter().enumerate() {
            let diag = mat[p.diag_slot as usize];
            if !(diag.is_finite() && diag.abs() > PIVOT_FLOOR) {
                ok = false;
                break;
            }
            let inv = diag.recip();
            mat[p.diag_slot as usize] = inv;
            let rhs_p = rhs[p_idx];
            let rows = &sp.pivot_rows[p.rows_start as usize..p.rows_end as usize];
            for pr in rows {
                let factor = mat[pr.rp_slot as usize] * inv;
                mat[pr.rp_slot as usize] = factor;
                let ops = &sp.elim_ops[pr.ops_start as usize..pr.ops_end as usize];
                for &(dst, src) in ops {
                    mat[dst as usize] -= factor * mat[src as usize];
                }
                rhs[pr.row as usize] -= factor * rhs_p;
            }
        }
        if ok {
            for bs in &sp.back_steps {
                let mut s = rhs[bs.row as usize];
                let ops = &sp.back_ops[bs.ops_start as usize..bs.ops_end as usize];
                for &(col, slot) in ops {
                    s -= mat[slot as usize] * rhs[col as usize];
                }
                let val = s * mat[bs.diag_slot as usize];
                if !val.is_finite() {
                    ok = false;
                    break;
                }
                rhs[bs.row as usize] = val;
            }
        }
        ok
    }

    /// Solve one tick at input `input_v`, load history `load_hist`, DC scale `dc_scale`.
    #[inline]
    fn solve(
        &mut self,
        input_v: f64,
        load_hist: f64,
        dc_scale: f64,
        devices: &mut [f64],
        max_evals: usize,
    ) -> (usize, Result<f64, SolveError>) {
        let sp = &self.sp;
        let n_free = sp.sg.n_free;
        let n_act = sp.n_act;
        let k_ports = sp.ports.len();
        let cap = max_evals.min(self.max_iter);
        if cap == 0 {
            return (0, Err(SolveError::Unsolved));
        }

        let trap = matches!(sp.ctx.integ, Integrator::Trapezoidal);

        // 1. Build linear RHS on free supernodes (`G_full * x + r_free = 0`).
        for i in 0..n_free {
            self.r_free[i] = dc_scale * sp.r_dc_free[i] + input_v * sp.r_in_free[i];
        }
        if sp.out_free != FIXED {
            self.r_free[sp.out_free] += load_hist;
        }
        for r in &self.react {
            if r.sa == r.sb {
                continue;
            }
            let h_term = if r.capacitor {
                -(r.g * r.v + if trap { r.i } else { 0.0 })
            } else {
                r.i + if trap { r.g * r.v } else { 0.0 }
            };
            if r.sa != FIXED {
                self.r_free[r.sa] += h_term;
            }
            if r.sb != FIXED {
                self.r_free[r.sb] -= h_term;
            }
        }

        // 2. Forward-eliminate statically condensed linear nodes.
        for op in &sp.condense_ops {
            let rl = self.r_free[op.node] * op.inv_diag;
            for &(nbr, g_ln) in &op.nbrs {
                self.r_free[nbr] -= g_ln * rl;
            }
        }
        for i in 0..n_act {
            self.r_eff[i] = self.r_free[sp.perm_to_free[i]];
        }

        // 3. Initial guess (2-point extrapolation on smooth steps).
        if self.predict && self.last_iters <= PREDICT_MAX {
            for i in 0..n_act {
                self.x_trial[i] = 2.0 * self.x[i] - self.x_last[i];
            }
        } else {
            self.x_trial.copy_from_slice(&self.x);
        }

        // Initialize per-junction limiting anchor from committed port voltages.
        if sp.has_limits {
            self.v_lim.copy_from_slice(&self.port_v);
        }

        let mut radius = self.max_dv;
        let mut clipped = false;
        let mut dx_last_valid = false;
        let mut predictor_iters = 0usize;
        let mut used = 0usize;
        let mut converged = false;
        let use_per_junction = sp.has_limits;

        while used < cap {
            used += 1;

            // Compute raw port voltages from `x_trial`.
            for (p, pm) in sp.ports.iter().enumerate() {
                let va = if pm.sa == NO_ACT {
                    0.0
                } else {
                    self.x_trial[pm.sa as usize]
                };
                let vb = if pm.sb == NO_ACT {
                    0.0
                } else {
                    self.x_trial[pm.sb as usize]
                };
                self.v_raw[p] = (va - vb) + dc_scale * pm.dc_off + input_v * pm.in_coeff;
            }

            // Apply per-junction limiting if enabled.
            let mut limits_changed = false;
            if use_per_junction {
                self.v_next.copy_from_slice(&self.v_raw);
                for s in sp.slots.iter() {
                    if s.model.limits() {
                        let q = s.port..s.port + s.ports;
                        s.model.limit(&self.v_lim[q.clone()], &mut self.v_next[q]);
                    }
                }
                for p in 0..k_ports {
                    let dv = self.v_raw[p] - self.v_next[p];
                    self.v_dv[p] = dv;
                    if dv != 0.0 {
                        limits_changed = true;
                    }
                }
                if !self.v_next.iter().all(|v| v.is_finite()) {
                    return (used, Err(SolveError::Numerical));
                }
            }

            let eval_v = if use_per_junction {
                &self.v_next[..]
            } else {
                &self.v_raw[..]
            };

            for s in sp.slots.iter() {
                let q = s.port..s.port + s.ports;
                let c = s.coupling..s.coupling + s.couplings;
                s.model.eval(
                    sp.ctx,
                    &eval_v[q.clone()],
                    &devices[s.state..s.state + s.states],
                    &mut self.amps[q.clone()],
                    &mut self.jd[q],
                    &mut self.jo[c],
                );
            }
            if !self
                .amps
                .iter()
                .chain(&self.jd)
                .chain(&self.jo)
                .all(|v| v.is_finite())
            {
                return (used, Err(SolveError::Numerical));
            }

            // Compute stamped currents: exact `amps` if `!limits_changed`, else linearized companion.
            if limits_changed {
                self.amps_stamp.copy_from_slice(&self.amps);
                for p in 0..k_ports {
                    if self.v_dv[p] != 0.0 {
                        self.amps_stamp[p] += self.jd[p] * self.v_dv[p];
                    }
                }
                for (&(row_p, col_p), &g) in sp.offdiag_pairs.iter().zip(&self.jo) {
                    if self.v_dv[col_p] != 0.0 {
                        self.amps_stamp[row_p] += g * self.v_dv[col_p];
                    }
                }
            }
            let stamp_i = if limits_changed {
                &self.amps_stamp[..]
            } else {
                &self.amps[..]
            };

            // Assemble KCL residual `rhs = G_lin * x_trial + r_eff + A^T * stamp_i`.
            for r in 0..n_act {
                let start = sp.g_lin_row_ptr[r] as usize;
                let end = sp.g_lin_row_ptr[r + 1] as usize;
                let mut sum = self.r_eff[r] + sp.g_shunt[r] * self.x_trial[r];
                for idx in start..end {
                    sum += sp.g_lin_val[idx]
                        * (self.x_trial[sp.g_lin_col[idx] as usize] - self.x_trial[r]);
                }
                self.rhs[r] = sum;
            }
            for (p, pm) in sp.ports.iter().enumerate() {
                if pm.sa == pm.sb {
                    continue;
                }
                let cur = stamp_i[p];
                if pm.sa != NO_ACT {
                    self.rhs[pm.sa as usize] += cur;
                }
                if pm.sb != NO_ACT {
                    self.rhs[pm.sb as usize] -= cur;
                }
            }

            if !self.rhs.iter().all(|v| v.is_finite()) {
                return (used, Err(SolveError::Numerical));
            }

            // Assemble sparse Jacobian `mat = g_base + stamps(jd, jo)`.
            self.mat.copy_from_slice(&sp.g_base);
            for (p, st) in sp.diag_stamps.iter().enumerate() {
                let g = self.jd[p];
                for i in 0..st.len as usize {
                    self.mat[st.slots[i] as usize] += st.signs[i] * g;
                }
            }
            for (c_idx, st) in sp.offdiag_stamps.iter().enumerate() {
                let g = self.jo[c_idx];
                for i in 0..st.len as usize {
                    self.mat[st.slots[i] as usize] += st.signs[i] * g;
                }
            }

            // KCL alone can give a false positive on a stiff floating branch:
            // small current through a shunt can hide a large common-mode error.
            // Require both the unlimited residual and its freshly solved Newton
            // correction to be small, even on the first predictor evaluation.
            let residual_ok = !limits_changed && self.rhs.iter().all(|r| r.abs() < 1e-10);
            // Negate RHS for J * dx = -r.
            for r in &mut self.rhs {
                *r = -*r;
            }
            // Solve linear system `J * dx = -r` (result in `self.rhs`).
            if !Self::solve_linear(sp, &mut self.mat, &mut self.rhs) {
                return (used, Err(SolveError::Numerical));
            }

            if residual_ok
                && self
                    .rhs
                    .iter()
                    .zip(&self.x_trial)
                    .all(|(d, x)| d.abs() < self.tol * (1.0 + 0.1 * x.abs()))
            {
                if predictor_iters == 0 {
                    predictor_iters = used;
                }
                converged = true;
                break;
            }
            if used >= cap {
                break;
            }
            predictor_iters = 0;
            // Advance `v_lim` to the limited voltage used this iteration.
            if use_per_junction {
                self.v_lim.copy_from_slice(&self.v_next);
            }

            if clipped && dx_last_valid {
                let dot: f64 = self.rhs.iter().zip(&self.dx_last).map(|(a, b)| a * b).sum();
                if dot < 0.0 {
                    radius *= 0.5;
                }
            }
            let largest = self.rhs.iter().fold(0.0f64, |m, &x| m.max(x.abs()));
            clipped = largest > radius;
            if clipped {
                let scale = radius / largest;
                for i in 0..n_act {
                    let step = scale * self.rhs[i];
                    self.dx_last[i] = step;
                    self.x_trial[i] += step;
                }
                dx_last_valid = true;
            } else {
                if !limits_changed
                    && self
                        .rhs
                        .iter()
                        .zip(&self.x_trial)
                        .all(|(d, x)| d.abs() < STEP_TOL * (1.0 + x.abs()))
                {
                    predictor_iters = used;
                }
                for i in 0..n_act {
                    self.x_trial[i] += self.rhs[i];
                }
            }

            if !self.x_trial.iter().all(|v| v.is_finite()) {
                return (used, Err(SolveError::Numerical));
            }
        }

        if !converged {
            return (used, Err(SolveError::Unsolved));
        }

        // 4. Reconstruct full free supernode voltages (back-substitute condensed linear nodes).
        for i in 0..n_act {
            self.x_free[sp.perm_to_free[i]] = self.x_trial[i];
        }
        for op in sp.condense_ops.iter().rev() {
            let mut sum = self.r_free[op.node];
            for &(nbr, g_ln) in &op.nbrs {
                sum += g_ln * self.x_free[nbr];
            }
            let val = -sum * op.inv_diag;
            if !val.is_finite() {
                return (used, Err(SolveError::Numerical));
            }
            self.x_free[op.node] = val;
        }

        // 5. Commit reactive elements, device states, and output voltage.
        let sg = &sp.sg;
        for r in &mut self.react {
            let va = if r.sa == FIXED {
                0.0
            } else {
                self.x_free[r.sa]
            } + dc_scale * sg.dc_off[r.a]
                + input_v * sg.in_coeff[r.a];
            let vb = if r.sb == FIXED {
                0.0
            } else {
                self.x_free[r.sb]
            } + dc_scale * sg.dc_off[r.b]
                + input_v * sg.in_coeff[r.b];
            // Internal branch voltages are prescribed. Subtract the
            // offsets directly to avoid introducing common-mode noise.
            let v_new = if r.sa == r.sb {
                dc_scale * (sg.dc_off[r.a] - sg.dc_off[r.b])
                    + input_v * (sg.in_coeff[r.a] - sg.in_coeff[r.b])
            } else {
                va - vb
            };
            let i_new = if r.capacitor {
                r.g * (v_new - r.v) - if trap { r.i } else { 0.0 }
            } else {
                r.i + r.g * (v_new + if trap { r.v } else { 0.0 })
            };
            r.v = v_new;
            r.i = i_new;
        }

        for s in sp.slots.iter() {
            let q = s.port..s.port + s.ports;
            s.model.commit(
                sp.ctx,
                &self.v_raw[q.clone()],
                &self.amps[q],
                &mut devices[s.state..s.state + s.states],
            );
        }

        self.x_last.copy_from_slice(&self.x);
        self.x.copy_from_slice(&self.x_trial);
        self.port_v.copy_from_slice(&self.v_raw);
        self.port_i.copy_from_slice(&self.amps);
        self.last_iters = predictor_iters;

        let out_v = if sp.out_perm == NO_ACT {
            0.0
        } else {
            self.x[sp.out_perm as usize]
        } + dc_scale * sg.dc_off[sp.out_raw]
            + input_v * sg.in_coeff[sp.out_raw];

        (used, Ok(out_v))
    }
}

/// A deck compiled onto the Supernode Sparse Nodal LU backend at one rate.
#[derive(Clone, Debug)]
pub struct SparseCompiled {
    pub(super) plan: Arc<Plan>,
    pub(super) rate: f64,
    full: SparseStep,
    half: SparseStep,
    fit: LoadFit,
    fit_half: LoadFit,
    devices: Vec<f64>,
    load: LoadState,
    pub rest_out: f64,
}

impl SparseCompiled {
    pub fn compile(
        deck: &Deck,
        load: &TerminalLoad,
        rate: f64,
        deadline: Deadline<'_>,
    ) -> Result<Self, Reject> {
        let plan = Arc::new(Plan::new(deck));
        let h = 1.0 / rate;
        let fit = load.fit(h).map_err(Reject::Load)?;
        let fit_half = fit.at_step(h / 2.0).map_err(Reject::Load)?;
        let g_dc = fit.dc_conductance();
        super::gate::check_structure(deck, g_dc > 1e-12, true)?;
        let (rest_phys, rest_out) = operating_point_sparse(deck, &plan, g_dc, deadline)?;
        let mut compiled = Self::from_rest(plan, &rest_phys, rest_out, fit, fit_half, rate)?;
        compiled.settle(deadline)?;
        Ok(compiled)
    }

    pub(super) fn from_rest(
        plan: Arc<Plan>,
        rest: &SparsePhysicalState,
        rest_out: f64,
        fit: LoadFit,
        fit_half: LoadFit,
        rate: f64,
    ) -> Result<Self, Reject> {
        let h = 1.0 / rate;
        let sp_full = Arc::new(
            SparsePlan::build(
                &plan,
                fit.g0,
                StepCtx {
                    h,
                    integ: Integrator::Trapezoidal,
                },
            )
            .map_err(|_| Reject::Singular)?,
        );
        let sp_half = Arc::new(
            SparsePlan::build(
                &plan,
                fit_half.g0,
                StepCtx {
                    h: h * 0.5,
                    integ: Integrator::Trapezoidal,
                },
            )
            .map_err(|_| Reject::Singular)?,
        );
        let mut full = SparseStep::new(sp_full);
        let mut half = SparseStep::new(sp_half);
        full.set_physical(rest);
        half.set_physical(rest);
        let load = fit.dc_state(rest_out);
        Ok(Self {
            plan,
            rate,
            full,
            half,
            fit,
            fit_half,
            devices: rest.devices.clone(),
            load,
            rest_out,
        })
    }

    pub(super) fn settle(&mut self, deadline: Deadline<'_>) -> Result<(), Reject> {
        let mut out = self.rest_out;
        let ticks = (SETTLE_S * self.rate) as usize;
        for t in 0..ticks {
            if t % 4096 == 0 && deadline.passed() {
                return Err(Reject::Timeout);
            }
            let hist = self.fit.history(&self.load);
            let (_, result) = self.full.solve(0.0, hist, 1.0, &mut self.devices, DC_EVALS);
            let y = result.map_err(|_| Reject::NotSettled)?;
            self.fit.commit(&mut self.load, y);
            out = y;
        }
        self.rest_out = out;
        Ok(())
    }

    pub fn operating_point(&self) -> (&[f64], &[f64]) {
        (&self.full.port_v, &self.full.port_i)
    }

    /// Equilibrated 1-norm condition number of the active nodal Jacobian at
    /// the current operating point (replaces open-circuit linear MNA
    /// conditioning when ideal current-source tails or cascodes are present).
    pub fn jacobian_condition(&self) -> Option<f64> {
        let sp = &self.full.sp;
        let n = sp.n_act;
        let k = sp.ports.len();
        let noff = sp.offdiag_pairs.len();
        let mut amps = vec![0.0; k];
        let mut jd = vec![0.0; k];
        let mut jo = vec![0.0; noff];
        for s in sp.slots.iter() {
            let q = s.port..s.port + s.ports;
            let c = s.coupling..s.coupling + s.couplings;
            s.model.eval(
                sp.ctx,
                &self.full.port_v[q.clone()],
                &self.devices[s.state..s.state + s.states],
                &mut amps[q.clone()],
                &mut jd[q],
                &mut jo[c],
            );
        }
        let mut dense = vec![0.0; n * n];
        for (slot, &(r, c)) in sp.slot_rc.iter().enumerate() {
            let v = sp.g_base[slot];
            if v != 0.0 {
                dense[r as usize * n + c as usize] = v;
            }
        }
        for (p, st) in sp.diag_stamps.iter().enumerate() {
            let g = jd[p];
            for i in 0..st.len as usize {
                let (r, c) = sp.slot_rc[st.slots[i] as usize];
                dense[r as usize * n + c as usize] += st.signs[i] * g;
            }
        }
        for (c_idx, st) in sp.offdiag_stamps.iter().enumerate() {
            let g = jo[c_idx];
            for i in 0..st.len as usize {
                let (r, c) = sp.slot_rc[st.slots[i] as usize];
                dense[r as usize * n + c as usize] += st.signs[i] * g;
            }
        }
        let reduced = super::linalg::equilibrated_condition(&dense, n)?;
        // Verify the original system too: eliminating a poorly conditioned
        // passive branch must not hide it from admission.
        let mut full = super::gate::linear_matrix(&self.plan, self.fit.g0, self.rate);
        let m = self.plan.nodes + self.plan.vsrc.len();
        let mut stamp = |row: usize, col: usize, g: f64| {
            let (a, b) = self.plan.ports[row];
            let (c, d) = self.plan.ports[col];
            for (r, sr) in [(a, 1.), (b, -1.)] {
                for (k, sk) in [(c, 1.), (d, -1.)] {
                    if r != 0 && k != 0 {
                        full[(r - 1) * m + k - 1] += sr * sk * g;
                    }
                }
            }
        };
        for (idx, &g) in jd.iter().enumerate() {
            stamp(idx, idx, g);
        }
        for (&(row, col), &g) in self.plan.offdiag.iter().zip(&jo) {
            stamp(row, col, g);
        }
        Some(reduced.max(super::linalg::equilibrated_condition(&full, m)?))
    }
}

pub(super) fn operating_point_sparse(
    deck: &Deck,
    plan: &Plan,
    load_g_dc: f64,
    deadline: Deadline<'_>,
) -> Result<(SparsePhysicalState, f64), Reject> {
    let mut devices = vec![0.0; plan.states];
    for s in plan.slots.iter() {
        s.model
            .initial_state(&mut devices[s.state..s.state + s.states]);
    }
    let make_dc = |h: f64| -> Result<SparseStep, Reject> {
        let sp = Arc::new(
            SparsePlan::build(
                plan,
                load_g_dc,
                StepCtx {
                    h,
                    integ: Integrator::BackwardEuler,
                },
            )
            .map_err(|_| Reject::Singular)?,
        );
        let mut step = SparseStep::new(sp);
        step.max_dv = 20.0;
        step.predict = false;
        Ok(step)
    };
    let mut step = make_dc(DC_RAMP_STEP)?;
    let mut steps = 0usize;
    let (mut lambda, mut dl) = (0.0f64, 1.0 / 64.0);
    let mut out = 0.0f64;
    while lambda < 1.0 {
        steps += 1;
        if steps > DC_STEPS || deadline.passed() {
            return Err(Reject::NoOperatingPoint);
        }
        let next = (lambda + dl).min(1.0);
        let saved_dev = devices.clone();
        let saved_phys = step.snapshot_physical(&saved_dev);
        let (_, result) = step.solve(0.0, 0.0, next, &mut devices, DC_EVALS);
        if let Ok(y) = result {
            lambda = next;
            dl = (dl * 1.5).min(1.0 / 16.0);
            out = y;
        } else {
            devices = saved_dev;
            step.set_physical(&saved_phys);
            dl *= 0.25;
            if dl < 1e-6 {
                return Err(Reject::NoOperatingPoint);
            }
        }
    }

    let longest = DC_LONGEST.min(DC_MAX_INDUCTOR_G * plan.min_henry);
    let mut h = DC_RAMP_STEP;
    let mut still = 0usize;
    let mut before = step.snapshot_physical(&devices);
    while still < 3 {
        steps += 1;
        if steps > DC_STEPS || deadline.passed() {
            return Err(Reject::NotSettled);
        }
        let saved_dev = devices.clone();
        let saved_phys = step.snapshot_physical(&saved_dev);
        let (_, result) = step.solve(0.0, 0.0, 1.0, &mut devices, DC_EVALS);
        let Ok(y) = result else {
            devices = saved_dev;
            if h <= DC_RAMP_STEP * 1e-3 {
                return Err(Reject::NotSettled);
            }
            h *= 0.25;
            step = make_dc(h)?;
            step.set_physical(&saved_phys);
            still = 0;
            continue;
        };
        out = y;
        let now = step.snapshot_physical(&devices);
        let stable = |a: &[f64], b: &[f64]| {
            a.iter()
                .zip(b)
                .all(|(a, b)| (a - b).abs() <= 1e-9 + 1e-7 * a.abs().max(b.abs()))
        };
        let react_ok = before
            .react
            .iter()
            .zip(&now.react)
            .all(|((v0, i0), (v1, i1))| {
                (v0 - v1).abs() <= 1e-9 + 1e-7 * v0.abs().max(v1.abs())
                    && (i0 - i1).abs() <= 1e-9 + 1e-7 * i0.abs().max(i1.abs())
            });
        if h >= longest
            && stable(&before.x_free, &now.x_free)
            && stable(&before.devices, &now.devices)
            && react_ok
        {
            still += 1;
        } else {
            still = 0;
        }
        before = now;
        if h < longest {
            h = (h * 2.0).min(longest);
            step = make_dc(h)?;
            step.set_physical(&before);
        }
    }

    // Ratings check at settled DC point.
    for s in plan.slots.iter() {
        let p = s.port..s.port + s.ports;
        s.model
            .rating(
                &before.port_v[p.clone()],
                &before.port_i[p],
                &before.devices[s.state..s.state + s.states],
            )
            .map_err(|reason| Reject::Rating {
                part: deck.parts[s.part].id.clone(),
                reason,
            })?;
    }

    Ok((before, out))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Attempt {
    Accepted,
    Unsolved,
    Refused(Invalid),
}

#[derive(Clone, Debug)]
struct Committed {
    step: SparseStep,
    devices: Vec<f64>,
    load: LoadState,
    prev_in: f64,
    y: f64,
}

/// One real-time channel of a compiled sparse nodal deck.
#[derive(Clone, Debug)]
pub struct SparseLane {
    full: SparseStep,
    half: SparseStep,
    devices: Vec<f64>,
    fit: LoadFit,
    fit_half: LoadFit,
    load: LoadState,
    work_load: LoadState,
    out: f64,
    committed: Committed,
    rest: Committed,
    volt_bound: f64,
    refused: (u8, Option<Invalid>),
    out_of_bounds: usize,
    tick_evals: usize,
    pair_evals: usize,
    window_evals: usize,
    ring: [u8; WINDOW_TICKS],
    pos: usize,
    window: usize,
    pub stats: LaneStats,
}

impl SparseLane {
    pub fn new(c: &SparseCompiled) -> Self {
        let rest = Committed {
            step: c.full.clone(),
            devices: c.devices.clone(),
            load: c.load.clone(),
            prev_in: 0.0,
            y: c.rest_out,
        };

        let volt_bound = c.plan.volt_bound();
        Self {
            full: c.full.clone(),
            half: c.half.clone(),
            devices: c.devices.clone(),
            fit: c.fit.clone(),
            fit_half: c.fit_half.clone(),
            load: c.load.clone(),
            work_load: c.load.clone(),
            out: c.rest_out,
            committed: rest.clone(),
            rest,
            volt_bound,
            refused: (0, None),
            out_of_bounds: 0,
            tick_evals: TICK_EVALS,
            pair_evals: PAIR_EVALS,
            window_evals: AVERAGE_EVALS * WINDOW_TICKS,
            ring: [0; WINDOW_TICKS],
            pos: 0,
            window: 0,
            stats: LaneStats::default(),
        }
    }

    pub(super) fn set_caps(&mut self, tick: usize, pair: usize) {
        self.tick_evals = tick;
        self.pair_evals = pair;
    }

    pub fn clear_stats(&mut self) {
        self.stats = LaneStats::default();
    }

    pub fn output(&self) -> f64 {
        self.committed.y
    }

    pub fn rest_output(&self) -> f64 {
        self.rest.y
    }

    pub(super) fn offline(&mut self, evals: usize, tol: f64) {
        self.tick_evals = evals;
        self.pair_evals = evals;
        self.window_evals = usize::MAX / 2;
        self.full.tol = tol;
        self.half.tol = tol;
        self.full.max_iter = self.full.max_iter.max(evals);
        self.half.max_iter = self.half.max_iter.max(evals);
    }

    pub fn restore(&mut self) {
        Self::copy_committed(&mut self.committed, &self.rest);
        self.restore_committed();
        self.out_of_bounds = 0;
    }

    pub fn reset(&mut self) {
        self.restore();
        self.ring = [0; WINDOW_TICKS];
        self.window = 0;
        self.pos = 0;
    }

    pub fn copy_state_from(&mut self, other: &Self) {
        self.full.inherit_state(&other.full);
        self.half.inherit_state(&other.half);
        self.devices.copy_from_slice(&other.devices);
        self.load.clone_from(&other.load);
        self.work_load.clone_from(&other.work_load);
        self.out = other.out;
        Self::copy_committed(&mut self.committed, &other.committed);
        self.refused = other.refused;
        self.out_of_bounds = other.out_of_bounds;
        self.tick_evals = other.tick_evals;
        self.pair_evals = other.pair_evals;
        self.window_evals = other.window_evals;
        self.ring = other.ring;
        self.pos = other.pos;
        self.window = other.window;
        self.stats = other.stats;
    }

    fn copy_committed(to: &mut Committed, from: &Committed) {
        to.step.inherit_state(&from.step);
        to.devices.copy_from_slice(&from.devices);
        to.load.clone_from(&from.load);
        to.prev_in = from.prev_in;
        to.y = from.y;
    }

    fn restore_committed(&mut self) {
        self.full.inherit_state(&self.committed.step);
        self.devices.copy_from_slice(&self.committed.devices);
        self.load.clone_from(&self.committed.load);
    }

    #[inline]
    fn check(&self, step: &SparseStep, load: &LoadState) -> Result<(), Invalid> {
        let bound = self.volt_bound;
        if !(self.out.is_finite() && self.out.abs() <= bound) {
            return Err(Invalid::Output);
        }
        for s in step.sp.slots.iter() {
            let p = s.port..s.port + s.ports;
            if !s.model.valid(
                &step.port_v[p.clone()],
                &step.port_i[p],
                &self.devices[s.state..s.state + s.states],
            ) {
                return Err(Invalid::Part);
            }
        }
        if !step
            .port_v
            .iter()
            .chain(&step.x_free)
            .all(|v| v.abs() <= bound)
        {
            return Err(Invalid::Port);
        }
        if !step
            .react
            .iter()
            .all(|r| r.v.abs() <= bound && r.i.abs() <= AMP_BOUND)
        {
            return Err(Invalid::Reactive);
        }
        if !(0..load.flat_len()).all(|j| load.flat(j).is_finite()) {
            return Err(Invalid::Load);
        }
        Ok(())
    }

    #[inline]
    fn refuse(&mut self, why: Invalid) -> Attempt {
        self.stats.invalid += 1;
        self.refused.0 += 1;
        self.refused.1 = Some(why);
        Attempt::Refused(why)
    }

    #[inline]
    pub fn tick(&mut self, x: f64) -> Tick {
        let x = if x.is_finite() { x } else { 0.0 };
        let oldest = usize::from(self.ring[self.pos]);
        let mut credit = self.window_evals.saturating_sub(self.window - oldest);
        let mut used = 0;
        self.refused = (0, None);
        let kind = if credit == 0 {
            TickKind::Skipped
        } else {
            let (n, full) = self.try_full(x, self.tick_evals.min(credit));
            used += n;
            credit -= n;
            match full {
                Attempt::Accepted => TickKind::Full,
                Attempt::Refused(Invalid::History) => TickKind::Runaway,
                _ => {
                    let cap = self.pair_evals.min(credit);
                    let (n, pair) = if cap >= 2 {
                        self.try_pair(x, cap)
                    } else {
                        (0, Attempt::Unsolved)
                    };
                    used += n;
                    match (pair, full) {
                        (Attempt::Accepted, _) => TickKind::Half,
                        (Attempt::Refused(_), _) => TickKind::Runaway,
                        (Attempt::Unsolved, Attempt::Refused(_)) => {
                            self.out_of_bounds += 1;
                            if self.out_of_bounds >= WINDOW_TICKS {
                                TickKind::Runaway
                            } else {
                                TickKind::Failed
                            }
                        }
                        (Attempt::Unsolved, _) => TickKind::Failed,
                    }
                }
            }
        };
        let charged = used.min(usize::from(u8::MAX));
        self.window = self.window - oldest + charged;
        self.ring[self.pos] = charged as u8;
        self.pos = (self.pos + 1) % WINDOW_TICKS;
        let s = &mut self.stats;
        s.ticks += 1;
        s.evals += used as u64;
        s.max_evals = s.max_evals.max(used);
        let out = match kind {
            TickKind::Full | TickKind::Half => {
                self.out_of_bounds = 0;
                if kind == TickKind::Full {
                    s.full += 1;
                } else {
                    s.half += 1;
                }
                self.committed.step.inherit_state(&self.full);
                self.committed.devices.copy_from_slice(&self.devices);
                self.committed.load.clone_from(&self.load);
                self.committed.prev_in = x;
                self.committed.y = self.out;
                Some(self.out)
            }
            TickKind::Failed => {
                s.failed += 1;
                None
            }
            TickKind::Runaway => {
                s.runaway += 1;
                None
            }
            TickKind::Skipped => {
                s.skipped += 1;
                None
            }
        };
        Tick {
            out,
            kind,
            evals: used,
            invalid: self.refused.0,
            reason: self.refused.1.or_else(|| {
                (kind == TickKind::Failed && credit < self.pair_evals).then_some(Invalid::Credit)
            }),
        }
    }

    #[inline]
    fn failed_attempt(&mut self, error: SolveError) -> Attempt {
        match error {
            SolveError::Numerical => self.refuse(Invalid::Numerical),
            SolveError::Unsolved => Attempt::Unsolved,
        }
    }

    fn try_full(&mut self, x: f64, cap: usize) -> (usize, Attempt) {
        let history = self.fit.history(&self.load);
        if !history.is_finite() {
            return (0, self.refuse(Invalid::History));
        }
        let (n, result) = self.full.solve(x, history, 1.0, &mut self.devices, cap);
        let y = match result {
            Ok(y) => y,
            Err(error) => {
                self.restore_committed();
                return (n, self.failed_attempt(error));
            }
        };
        self.out = y;
        self.work_load.clone_from(&self.load);
        self.fit.commit(&mut self.work_load, y);
        if let Err(why) = self.check(&self.full, &self.work_load) {
            self.restore_committed();
            return (n, self.refuse(why));
        }
        std::mem::swap(&mut self.load, &mut self.work_load);
        (n, Attempt::Accepted)
    }

    fn try_pair(&mut self, x: f64, cap: usize) -> (usize, Attempt) {
        self.half.copy_state_from(&self.full);
        self.work_load.clone_from(&self.load);
        let prev = self.committed.prev_in;
        let mut used = 0;
        for step in 1..=2 {
            let history = self.fit_half.history(&self.work_load);
            if !history.is_finite() {
                self.devices.copy_from_slice(&self.committed.devices);
                return (used, self.refuse(Invalid::History));
            }
            // Exact endpoint and a convex midpoint, including bounded-drive playback.
            let u = if step == 1 { 0.5 * prev + 0.5 * x } else { x };
            let left = cap - used;
            let (n, result) = if left == 0 {
                (0, Err(SolveError::Unsolved))
            } else {
                self.half.solve(u, history, 1.0, &mut self.devices, left)
            };
            used += n;
            let y = match result {
                Ok(y) => y,
                Err(error) => {
                    self.devices.copy_from_slice(&self.committed.devices);
                    return (used, self.failed_attempt(error));
                }
            };
            self.out = y;
            self.fit_half.commit(&mut self.work_load, y);
            if let Err(why) = self.check(&self.half, &self.work_load) {
                self.devices.copy_from_slice(&self.committed.devices);
                return (used, self.refuse(why));
            }
        }
        self.full.copy_state_from(&self.half);
        std::mem::swap(&mut self.load, &mut self.work_load);
        (used, Attempt::Accepted)
    }

    pub(super) fn state_len(&self) -> usize {
        self.full.react.len() + self.load.flat_len() + self.devices.len()
    }

    pub(super) fn read_state(&self, x: &mut [f64]) {
        let ns = self.full.react.len();
        for (j, x) in x.iter_mut().enumerate().take(ns) {
            let r = &self.full.react[j];
            *x = r.v + r.i / r.g;
        }
        let nl = self.load.flat_len();
        for j in 0..nl {
            x[ns + j] = self.load.flat(j);
        }
        x[ns + nl..].copy_from_slice(&self.devices);
    }

    pub(super) fn write_state(&mut self, x: &[f64]) {
        let ns = self.full.react.len();
        for (j, &val) in x.iter().enumerate().take(ns) {
            let r = &mut self.full.react[j];
            r.v = val - r.i / r.g;
        }
        let nl = self.load.flat_len();
        for j in 0..nl {
            self.load.set_flat(j, x[ns + j]);
        }
        self.devices.copy_from_slice(&x[ns + nl..]);
        self.committed.step.inherit_state(&self.full);
        self.committed.devices.copy_from_slice(&self.devices);
        self.committed.load.clone_from(&self.load);
    }

    pub(super) fn state_scales(&self, x: &mut [f64]) {
        let ns = self.full.react.len();
        let nl = self.load.flat_len();
        x[..ns].fill(1.0);
        x[ns] = 1.0;
        x[ns + 1..ns + nl].fill(1e-3);
        let mut at = ns + nl;
        for s in self.full.sp.slots.iter() {
            for j in 0..s.states {
                x[at] = s.model.state_scale(j);
                at += 1;
            }
        }
    }
}

#[cfg(test)]
mod tests;
