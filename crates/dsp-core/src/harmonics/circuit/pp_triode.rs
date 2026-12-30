//! Class-A push-pull triode amp with the reference circuit's fixed bias,
//! rectified CLC supply, selectable phase splitter and RC-coupled power grids.
//! All tubes and the ungapped transformer core share one DK solve.

use super::devices::{Flux, HIGH_MU, Koren, LOW_MU_POWER, MAXOFF, MEDIUM_MU, Nonlinear};
use super::load::{LoadFit, LoadState};
use super::pp_pentode::supply::Supply;
use super::se_triode::{MAX_LAG, MIN_SUB_ITER, Stats};
use super::solver::dk::{Dk, DkState, Integrator, MAXK, Netlist, StepCtx, dense_step, solve_k};
use super::solver::newton;
use crate::harmonics::output_stage::Load;
use audivane_protocol::PpTriodeCircuit;
use audivane_protocol::circuit::{PP_TRIODE_REFERENCE, PpPhaseSplitter};
use std::f64::consts::TAU;

/// Newton iterations per attempt, with the total limit supplied by the channel.
pub const ITER: usize = 24;

const CORE_LOSS_OHM: f64 = 150e3;
const AIR_SLOPE: f64 = 1000.0;
const INPUT_IDLE_CURRENT: f64 = 1e-3;
const SPLITTER_OHM: [f64; 2] = [22e3, 24e3];

const INPUT_PLATE_OHM: f64 = 150e3;
const CATHODYNE_OHM: f64 = 22e3;
const CATHODYNE_FRONT: usize = 6;
const CATHODYNE_COUNT: usize = CATHODYNE_FRONT + 3;
const CATHODYNE_PORTS: [(usize, usize); 4] = [(1, 0), (3, 2), (6, 4), (7, 5)];

const INPUT: usize = 0;
const DRIVER_RAIL: usize = 2;
const CENTRE_TAP: usize = 4;
const DOUBLE_CENTRE_TAP: usize = 5;
const O_GRID: usize = 0;
const O_SPLITTER_LEFT: usize = 1;
const O_SECOND_FEED: usize = 2;
const O_TAP: usize = 3;
const O_WINDING_LEFT: usize = 4;
const O_WINDING_RIGHT: usize = 5;
const O_COUNT: usize = 6;

const CORE: usize = 10;
const PORT_COUNT: usize = CORE + 1;
const DRIVER_PORTS: usize = 6;
const FRONT: usize = 8;
const PLATE_TO_GRID: [(usize, usize); 5] = [(1, 0), (3, 2), (5, 4), (8, 6), (9, 7)];

fn right_power(c: &PpTriodeCircuit) -> Koren {
    Koren {
        kg1: LOW_MU_POWER.kg1 / 10.0f64.powf(c.mismatch_db / 20.0),
        ..LOW_MU_POWER
    }
}

// The atanh series through u^17 is accurate to roundoff on |u| <= 1/8.
#[inline]
fn core_atanh(u: f64) -> f64 {
    if u.abs() > 0.125 {
        return u.atanh();
    }
    let z = u * u;
    let tail = 1.0 / 13.0 + z * (1.0 / 15.0 + z / 17.0);
    let mid = 1.0 / 7.0 + z * (1.0 / 9.0 + z * (1.0 / 11.0 + z * tail));
    u + (u * z) * (1.0 / 3.0 + z * (1.0 / 5.0 + z * mid))
}

#[derive(Clone, Copy, Debug)]
struct Devices {
    splitter: PpPhaseSplitter,
    right: Koren,
    flux: Flux,
    /// Flux at which the anhysteretic curve reaches the air-core slope.
    core_edge: f64,
    core_half_h: f64,
    core_half_sat: f64,
    core_edge_current: f64,
}

impl Nonlinear for Devices {
    fn offdiag(&self) -> &[(usize, usize)] {
        match self.splitter {
            PpPhaseSplitter::LongTail => &PLATE_TO_GRID,
            PpPhaseSplitter::Cathodyne => &CATHODYNE_PORTS,
        }
    }

    #[inline]
    fn eval(
        &self,
        ctx: StepCtx,
        v: &[f64],
        i: &mut [f64],
        jd: &mut [f64; MAXK],
        jo: &mut [f64; MAXOFF],
    ) {
        let jd = &mut jd[..v.len()];
        let input = Koren {
            gg: MEDIUM_MU.gg,
            ..HIGH_MU
        };
        let mut tube = |j: usize, (p, g): (usize, usize), tube: Koren| {
            (i[g], jd[g]) = tube.ig(v[g]);
            (i[p], jo[j], jd[p]) = tube.ip(v[g], v[p]);
        };
        let core = match self.splitter {
            PpPhaseSplitter::LongTail => {
                for (j, (ports, t)) in PLATE_TO_GRID
                    .into_iter()
                    .zip([input, MEDIUM_MU, MEDIUM_MU, LOW_MU_POWER, self.right])
                    .enumerate()
                {
                    tube(j, ports, t);
                }
                CORE
            }
            PpPhaseSplitter::Cathodyne => {
                for (j, (ports, t)) in CATHODYNE_PORTS
                    .into_iter()
                    .zip([input, MEDIUM_MU, LOW_MU_POWER, self.right])
                    .enumerate()
                {
                    tube(j, ports, t);
                }
                CATHODYNE_COUNT - 1
            }
        };
        let (lam, dlam) = self.flux.at(ctx, v[core]);
        let u = lam / self.core_half_sat;
        // I = (lambda_sat / L) atanh(lambda / lambda_sat), continued at
        // the air-core slope so the curve stays passive past saturation.
        if u.abs() <= self.core_edge {
            i[core] = self.core_half_sat / self.core_half_h * core_atanh(u);
            jd[core] = dlam / (self.core_half_h * (1.0 - u * u));
        } else {
            i[core] = self.core_edge_current.copysign(u)
                + (lam - (self.core_half_sat * self.core_edge).copysign(u)) * AIR_SLOPE
                    / self.core_half_h;
            jd[core] = dlam * AIR_SLOPE / self.core_half_h;
        }
    }

    #[inline]
    fn commit(&mut self, ctx: StepCtx, v: &[f64], _: &[f64]) {
        self.flux.commit(ctx, v[v.len() - 1]);
    }
}

fn netlist(c: &PpTriodeCircuit, bplus: f64, load_g0: f64) -> (Netlist, Vec<f64>) {
    let t = c.transformer;
    let turns_squared = 0.25 * t.primary_ohm / t.nominal_ohm;
    let mut n = Netlist::default();
    let mut u = Vec::new();
    let rail = |n: &mut Netlist, u: &mut Vec<f64>, reference, value| {
        let node = n.node();
        n.vsrc(node, reference);
        u.push(value);
        node
    };
    let source = rail(&mut n, &mut u, 0, 0.0);
    let input_rail = rail(&mut n, &mut u, 0, 200.0);
    let driver_rail = rail(&mut n, &mut u, 0, bplus);
    let bias = rail(&mut n, &mut u, 0, c.bias_v);
    let ct = rail(&mut n, &mut u, 0, bplus);
    let twice_ct = rail(&mut n, &mut u, ct, bplus);

    let input = n.node();
    let g = n.node();
    let p = n.node();
    let k = n.node();
    n.c(source, input, 1e-6);
    n.r(input, 0, 470e3);
    n.r(input, g, 1e3);
    n.r(input_rail, p, INPUT_PLATE_OHM);
    n.r(k, 0, 1.2e3);
    n.c(p, 0, 30e-12);
    n.port(g, k);
    n.port(p, k);

    let driver_outputs = match c.phase_splitter {
        PpPhaseSplitter::LongTail => {
            // Input plate sets both grid DC levels. The right grid is AC grounded.
            let tail = n.node();
            n.r(tail, 0, 10e3);
            [false, true].map(|right| {
                let grid = n.node();
                let plate = n.node();
                n.r(p, grid, if right { 1e6 } else { 1e3 });
                if right {
                    n.c(grid, 0, 4.7e-6);
                }
                n.r(driver_rail, plate, SPLITTER_OHM[usize::from(right)]);
                n.c(plate, 0, 10e-12);
                n.port(grid, tail);
                n.port(plate, tail);
                plate
            })
        }
        PpPhaseSplitter::Cathodyne => {
            // The grid follows the input plate at DC. Matched loads take
            // opposite swings from the same tube, including grid loading.
            let grid = n.node();
            let plate = n.node();
            let cathode = n.node();
            n.r(p, grid, 1e3);
            n.r(driver_rail, plate, CATHODYNE_OHM);
            n.r(cathode, 0, CATHODYNE_OHM);
            n.c(plate, 0, 10e-12);
            n.c(cathode, 0, 10e-12);
            n.port(grid, cathode);
            n.port(plate, cathode);
            [plate, cathode]
        }
    };

    // Refer the secondary to half the primary. The ideal windings are
    // V_left = V_ct - V_core and V_right = V_ct + V_core before copper.
    // Reflect the left plate node about the fixed centre tap: both copper
    // resistors can connect to one node and the left plate port remains
    // oriented for its physical voltage and current. Core current is then
    // the difference of plate currents, including DC imbalance.
    let m = n.node();
    let winding_dcr = [t.left_winding_ohm, t.right_winding_ohm];
    let mut plates = [0; 2];
    for (side, driver) in driver_outputs.into_iter().enumerate() {
        let coupled = n.node();
        let grid = n.node();
        let plate = n.node();
        n.c(driver, coupled, 0.33e-6);
        n.r(coupled, bias, 100e3);
        n.r(coupled, grid, 1e3);
        n.c(grid, 0, 70e-12);
        n.r(m, plate, winding_dcr[side]);
        n.port(grid, 0);
        if side == 0 {
            n.output(grid, 0);
        }
        plates[side] = plate;
    }
    n.output(driver_rail, driver_outputs[0]);
    match c.phase_splitter {
        PpPhaseSplitter::LongTail => n.output(driver_rail, driver_outputs[1]),
        PpPhaseSplitter::Cathodyne => n.output(input_rail, p),
    };
    n.port(twice_ct, plates[0]);
    n.port(plates[1], 0);
    n.port(m, ct);
    n.r(m, ct, CORE_LOSS_OHM / 4.0);
    let leakage = n.node();
    let tap = n.node();
    n.r(m, leakage, t.secondary_ohm * turns_squared);
    n.l(leakage, tap, 0.25 * t.leakage_mh * 1e-3);
    n.c(tap, ct, 4.0 * t.winding_nf * 1e-9);
    n.r(tap, ct, load_g0.recip());
    n.isrc(tap, ct);
    u.push(0.0);
    n.output(tap, ct);
    n.output(plates[0], m);
    n.output(m, plates[1]);
    (n, u)
}

// The fixed rails isolate the power plates and core from the other ports
// in K. Both topologies can solve that three-port block last.
fn isolated_power(km: &[[f64; MAXK]; MAXK], front: usize) -> bool {
    (0..front).all(|q| (front..front + 3).all(|p| km[q][p] == 0.0 && km[p][q] == 0.0))
}

// Only the long-tail pair has each power grid coupled to a separate
// driver plate. Check that structure before eliminating those grids.
fn has_triangular_jacobian(km: &[[f64; MAXK]; MAXK]) -> bool {
    let split = isolated_power(km, FRONT);
    let input = km[0][0] <= 0.0
        && km[0][1] <= 0.0
        && km[0][2..FRONT].iter().all(|&x| x == 0.0)
        && [3, 5, 6, 7].iter().all(|&p| km[1][p] == 0.0);
    split
        && input
        && (0..2).all(|side| {
            let grid = DRIVER_PORTS + side;
            let (driver_plate, _) = PLATE_TO_GRID[1 + side];
            (0..FRONT).all(|p| {
                p == grid || p == driver_plate || (km[grid][p] == 0.0 && km[p][grid] == 0.0)
            })
        })
}

// The common-cathode input grid only sees its plate. Its plate also
// sees the two splitter grid currents. Eliminate the input stage before
// pivoting the four remaining voltage equations.
fn solve_front(a: &[[f64; DRIVER_PORTS]; DRIVER_PORTS], rhs: &mut [f64; DRIVER_PORTS]) -> bool {
    let pivot_grid = a[0][0];
    let inv_grid = pivot_grid.recip();
    let grid_from_plate = a[0][1] * inv_grid;
    let pivot_plate = a[1][1] - a[1][0] * grid_from_plate;
    // This stage is passive in the grid and plate slopes, with its
    // transconductance feeding the common cathode. Keep pivoted
    // elimination as a safety net if either local pivot is unsuitable.
    if !pivot_grid.is_finite()
        || pivot_grid >= -1e-8
        || !pivot_plate.is_finite()
        || pivot_plate >= -1e-8
    {
        return solve_k(&mut { *a }, rhs);
    }
    let inv_plate = pivot_plate.recip();
    let plate_rhs = (rhs[1] - a[1][0] * (rhs[0] * inv_grid)) * inv_plate;
    let plate_from_left = a[1][2] * inv_plate;
    let plate_from_right = a[1][4] * inv_plate;
    let mut tail = [[0.0; 4]; 4];
    let mut back = [0.0; 4];
    for (i, row) in tail.iter_mut().enumerate() {
        let q = i + 2;
        let plate = a[q][1] - a[q][0] * grid_from_plate;
        row.copy_from_slice(&a[q][2..]);
        row[0] -= plate * plate_from_left;
        row[2] -= plate * plate_from_right;
        back[i] = rhs[q] - a[q][0] * (rhs[0] * inv_grid) - plate * plate_rhs;
    }
    if !solve_k(&mut tail, &mut back) {
        return false;
    }
    rhs[1] = plate_rhs - plate_from_left * back[0] - plate_from_right * back[2];
    rhs[0] = rhs[0] * inv_grid - grid_from_plate * rhs[1];
    rhs[2..].copy_from_slice(&back);
    true
}

#[inline]
fn solve_power(a: &mut [[f64; 3]; 3], b: &mut [f64; 3]) -> bool {
    let [x, y, z] = *a;
    let cross = |u: [f64; 3], v: [f64; 3]| {
        [
            u[1] * v[2] - u[2] * v[1],
            u[2] * v[0] - u[0] * v[2],
            u[0] * v[1] - u[1] * v[0],
        ]
    };
    let c0 = cross(y, z);
    let terms = [x[0] * c0[0], x[1] * c0[1], x[2] * c0[2]];
    let det = terms[0] + terms[1] + terms[2];
    // Use the adjugate for the passive plate/core block. Pivot if the
    // determinant is too small relative to its expansion terms.
    let bound = terms[0].abs() + terms[1].abs() + terms[2].abs();
    if !det.is_finite() || det.abs() <= 1e-12 * bound {
        return solve_k(a, b);
    }
    let inv = det.recip();
    let c1 = cross(z, x);
    let c2 = cross(x, y);
    let [b0, b1, b2] = *b;
    for i in 0..3 {
        b[i] = (c0[i] * b0 + c1[i] * b1 + c2[i] * b2) * inv;
    }
    true
}

// Solve J dv = -r for J = K Jf - I. Eliminate the two power grids
// first, pivot the six driver ports, recover the grid steps, then pivot
// the power plates and core. All ports still take one damped Newton step.
fn newton_step(
    km: &[[f64; MAXK]; MAXK],
    jd: &[f64; MAXK],
    jo: &[f64; MAXOFF],
    rhs: &mut [f64; PORT_COUNT],
) -> bool {
    let (front, power) = rhs.split_at_mut(FRONT);
    let (driver, grids) = front.split_at_mut(DRIVER_PORTS);
    let driver = driver.first_chunk_mut::<DRIVER_PORTS>().unwrap();
    let power = power.first_chunk_mut::<3>().unwrap();

    let mut a = [[0.0; DRIVER_PORTS]; DRIVER_PORTS];
    for (q, row) in a.iter_mut().enumerate() {
        for (c, x) in row.iter_mut().enumerate() {
            *x = km[q][c] * jd[c];
        }
        row[q] -= 1.0;
        for (&(p, g), &x) in PLATE_TO_GRID[..3].iter().zip(jo) {
            row[g] += km[q][p] * x;
        }
    }

    let mut grid_rows = [[0.0; 2]; 2];
    for (side, grid_rhs) in grids.iter_mut().enumerate() {
        let g = DRIVER_PORTS + side;
        let (p, gp) = PLATE_TO_GRID[1 + side];
        let diagonal = km[g][g] * jd[g] - 1.0;
        // The passive grid conductance and the negative K diagonal make
        // this pivot at most -1, including when the grid is cut off.
        if !diagonal.is_finite() || diagonal > -1.0 {
            return false;
        }
        let g_to_gp = km[g][p] * jo[1 + side] / diagonal;
        let g_to_p = km[g][p] * jd[p] / diagonal;
        *grid_rhs /= diagonal;
        let p_to_g = km[p][g] * jd[g];
        a[p][gp] -= p_to_g * g_to_gp;
        a[p][p] -= p_to_g * g_to_p;
        driver[p] -= p_to_g * *grid_rhs;
        grid_rows[side] = [g_to_gp, g_to_p];
    }
    if !solve_front(&a, driver) {
        return false;
    }
    for (side, (grid_rhs, [g_to_gp, g_to_p])) in grids.iter_mut().zip(grid_rows).enumerate() {
        let (p, gp) = PLATE_TO_GRID[1 + side];
        *grid_rhs -= g_to_gp * driver[gp] + g_to_p * driver[p];
    }

    power_step::<FRONT>(km, jd, [jo[3], jo[4]], grids, power)
}

// The cathode drives the second grid, so its current also changes both
// splitter port voltages. Keep the whole six-port front block pivoted.
fn cathodyne_step(
    km: &[[f64; MAXK]; MAXK],
    jd: &[f64; MAXK],
    jo: &[f64; MAXOFF],
    rhs: &mut [f64; CATHODYNE_COUNT],
) -> bool {
    let (front, power) = rhs.split_first_chunk_mut::<CATHODYNE_FRONT>().unwrap();
    dense_step(km, jd, jo, front, &CATHODYNE_PORTS[..2])
        && power_step::<CATHODYNE_FRONT>(
            km,
            jd,
            [jo[2], jo[3]],
            &front[4..],
            power.first_chunk_mut().unwrap(),
        )
}

fn power_step<const FRONT: usize>(
    km: &[[f64; MAXK]; MAXK],
    jd: &[f64; MAXK],
    gm: [f64; 2],
    grids: &[f64],
    power: &mut [f64; 3],
) -> bool {
    let mut b = [[0.0; 3]; 3];
    for (q, (row, power_rhs)) in b.iter_mut().zip(power.iter_mut()).enumerate() {
        let k = &km[FRONT + q];
        for (p, x) in row.iter_mut().enumerate() {
            *x = k[FRONT + p] * jd[FRONT + p];
        }
        row[q] -= 1.0;
        // The only lower-left coefficients, K[:, plate] * dIp/dVg.
        *power_rhs -= k[FRONT] * gm[0] * grids[0] + k[FRONT + 1] * gm[1] * grids[1];
    }
    solve_power(&mut b, power)
}

#[derive(Clone, Debug)]
struct Solver {
    dk: Dk,
    load: LoadFit,
    triangular: bool,
}

impl Solver {
    fn new(c: &PpTriodeCircuit, load: LoadFit, h: f64) -> Result<Self, String> {
        let (net, _) = netlist(c, 0.0, load.g0);
        let dk = Dk::new(&net, h, Integrator::Trapezoidal)?;
        let triangular = match c.phase_splitter {
            PpPhaseSplitter::LongTail => has_triangular_jacobian(dk.port_map()),
            PpPhaseSplitter::Cathodyne => isolated_power(dk.port_map(), CATHODYNE_FRONT),
        };
        Ok(Self {
            dk,
            load,
            triangular,
        })
    }

    #[inline]
    fn step(
        &mut self,
        u: &mut [f64],
        dev: &mut Devices,
        load: &mut LoadState,
        out: &mut [f64; O_COUNT],
        cap: usize,
    ) -> (usize, bool) {
        // The load history is the sole current source, after the voltage rails.
        *u.last_mut().expect("load source") = self.load.history(load);
        let (used, ok) = if !self.triangular {
            self.dk.solve(u, dev, out, cap)
        } else if dev.splitter == PpPhaseSplitter::Cathodyne {
            self.dk
                .solve_with_linear_step::<_, CATHODYNE_COUNT, CATHODYNE_FRONT>(
                    u,
                    dev,
                    out,
                    cap,
                    cathodyne_step,
                )
        } else {
            self.dk
                .solve_with_linear_step::<_, PORT_COUNT, FRONT>(u, dev, out, cap, newton_step)
        };
        if ok {
            self.load.commit(load, out[O_TAP]);
        }
        (used, ok)
    }
}

#[derive(Clone, Debug)]
pub struct Snapshot {
    splitter: PpPhaseSplitter,
    dk: DkState,
    supply: Supply,
    last_supply_draw: f64,
    flux: Flux,
    load: LoadState,
    v_prev: f64,
    y: f64,
}

#[derive(Clone, Debug)]
pub struct Amp {
    full: Solver,
    subs: [Solver; 2],
    supers: [Solver; MAX_LAG - 1],
    dev: Devices,
    supply: Supply,
    idle_supply_draw: f64,
    silent_supply_draw: f64,
    last_supply_draw: f64,
    winding_dcr: [f64; 2],
    u: Vec<f64>,
    load: LoadState,
    work_load: LoadState,
    v_prev: f64,
    in_scale: f64,
    out_scale: f64,
    turns_ratio: f64,
    idle_tap: f64,
    pub y: f64,
    pub stats: Stats,
    /// Probe to the reference swing when the drive is set lower.
    pub(super) probe_top: f64,
}

impl Amp {
    pub(in crate::harmonics::circuit) fn require_full_residual(&mut self, required: bool) {
        self.full.dk.require_full_residual(required);
    }

    /// Native full-scale input and terminal voltage references.
    pub(super) fn jack_calibration(&self) -> (f64, f64) {
        (self.in_scale, self.out_scale.recip() / self.turns_ratio)
    }

    /// Build and calibrate off the audio thread. The load is the selected
    /// secondary load, and 1 kHz small-signal gain is normalized to unity.
    pub fn new(c: &PpTriodeCircuit, load: &Load, rate: f64) -> Result<Self, String> {
        Self::new_for_chassis(c, load, rate, 1)
    }

    pub(crate) fn new_for_chassis(
        c: &PpTriodeCircuit,
        load: &Load,
        rate: f64,
        chassis_channels: usize,
    ) -> Result<Self, String> {
        c.validate()?;
        if !rate.is_finite() || rate <= 2000.0 {
            return Err("PP triode needs a finite circuit rate above 2 kHz".into());
        }
        if MAXK < PORT_COUNT {
            return Err(format!(
                "PP triode needs {PORT_COUNT} DK ports (solver supports {MAXK})"
            ));
        }
        let h = 1.0 / rate;
        let t = c.transformer;
        let turns_squared = 0.25 * t.primary_ohm / t.nominal_ohm;
        let fit = LoadFit::new(load, turns_squared, h)?;
        let winding_dcr = [t.left_winding_ohm, t.right_winding_ohm];
        let mut draw = 0.12;
        let right = right_power(c);
        let channels = chassis_channels.max(1) as f64;
        let mut physical = Supply::new(c.supply, channels * draw);
        for _ in 0..8 {
            let rail = physical.1;
            let power_draw = [LOW_MU_POWER, right]
                .iter()
                .zip(winding_dcr)
                .map(|(tube, dcr)| {
                    let mut i = tube.ip(c.bias_v, rail).0;
                    for _ in 0..4 {
                        i = tube.ip(c.bias_v, rail - i * dcr).0;
                    }
                    i
                })
                .sum::<f64>();
            // Seed the supply with nominal idle loads. The cathodyne's
            // 200 V input feed draws about 0.59 mA and its plate 5.24 mA.
            let updated = match c.phase_splitter {
                PpPhaseSplitter::LongTail => power_draw + 0.012 + INPUT_IDLE_CURRENT,
                PpPhaseSplitter::Cathodyne => power_draw + 0.00583,
            };
            let error = (updated - draw).abs();
            draw = 0.5 * (draw + updated);
            physical = Supply::new(c.supply, channels * draw);
            if error < 0.0001 {
                break;
            }
        }
        let (supply, rail) = physical;
        let (net, u) = netlist(c, rail, fit.g0);
        let core_edge = (1.0 - AIR_SLOPE.recip()).sqrt();
        let core_half_h = 0.25 * t.primary_h;
        let core_half_sat = 0.5 * t.saturation_vs;
        let mut dev = Devices {
            splitter: c.phase_splitter,
            right,
            flux: Flux::default(),
            core_edge,
            core_half_h,
            core_half_sat,
            core_edge_current: core_half_sat / core_half_h * core_edge.atanh(),
        };
        // The long-tail pair's second grid has a 4.7 s RC. Use a coarse backward
        // Euler step to let it settle fully. At DC the tap voltage is zero.
        let mut dc = Dk::new(&net, 0.1, Integrator::BackwardEuler)?;
        dc.predict = false;
        dc.max_dv = 20.0;
        let mut dc_u = u.clone();
        let mut out = [0.0; O_COUNT];
        for s in 1..=2000 {
            let ramp = (s as f64 / 100.0).min(1.0);
            for (v, dc) in dc_u.iter_mut().zip(&u) {
                *v = ramp * dc;
            }
            if !dc.solve(&dc_u, &mut dev, &mut out, 60).1 {
                return Err("PP triode failed to find its DC operating point".into());
            }
        }
        let solver = |step| Solver::new(c, fit.at_step(step)?, step);
        let mut full = solver(h)?;
        full.dk.copy_state_from(&dc);
        let mut amp = Self {
            full,
            subs: [solver(h / 2.0)?, solver(h / 4.0)?],
            supers: [solver(2.0 * h)?, solver(3.0 * h)?, solver(4.0 * h)?],
            dev,
            supply,
            idle_supply_draw: draw,
            silent_supply_draw: draw * (channels - 1.0),
            last_supply_draw: draw,
            winding_dcr,
            u,
            load: fit.state(),
            work_load: fit.state(),
            v_prev: 0.0,
            in_scale: 1.0,
            out_scale: 1.0,
            turns_ratio: turns_squared.sqrt(),
            idle_tap: 0.0,
            y: 0.0,
            stats: Stats::default(),
            probe_top: (PP_TRIODE_REFERENCE.drive_v / c.drive_v)
                .clamp(1.0, super::line_stage::PROBE_TOP),
        };
        // Finish settling at the actual step with the fitted load in circuit.
        for _ in 0..(rate * 0.1) as usize {
            if !amp
                .full
                .step(&mut amp.u, &mut amp.dev, &mut amp.load, &mut out, ITER)
                .1
            {
                return Err("PP triode failed to settle at the circuit rate".into());
            }
        }
        if c.phase_splitter == PpPhaseSplitter::Cathodyne {
            let idle = amp.supply_draw(&out);
            amp.idle_supply_draw = idle;
            amp.last_supply_draw = idle;
            amp.silent_supply_draw = idle * (channels - 1.0);
        }
        amp.idle_tap = out[O_TAP];
        let rest = amp.snapshot();
        let (grid, tap) = amp.small_signal_gain(rate, out[O_GRID])?;
        amp.restore(&rest);
        amp.in_scale = c.drive_v / grid;
        amp.out_scale = (tap * amp.in_scale).recip();
        if !(amp.in_scale.is_finite()
            && amp.in_scale > 0.0
            && amp.out_scale.is_finite()
            && amp.out_scale != 0.0)
        {
            return Err("PP triode passes no signal at its calibration level".into());
        }
        if amp.mains_hz().is_some() {
            for _ in 0..(0.4 * rate) as usize {
                if amp.tick(0.0, 1, ITER, 3 * ITER).0.is_none() {
                    return Err("PP triode failed to settle with mains power".into());
                }
            }
            amp.stats = Stats::default();
        }
        Ok(amp)
    }

    pub(super) fn mains_hz(&self) -> Option<f64> {
        self.supply.mains_hz()
    }

    fn small_signal_gain(&mut self, rate: f64, idle_grid: f64) -> Result<(f64, f64), String> {
        let period = rate / 1000.0;
        let warmup = (0.08 * rate).round() as usize;
        let window = (40.0 * period).round() as usize;
        let mut sum = [[0.0; 2]; 2];
        let mut out = [0.0; O_COUNT];
        for s in 0..warmup + window {
            let (si, co) = (TAU * s as f64 / period).sin_cos();
            self.u[INPUT] = 1e-3 * si;
            if !self
                .full
                .step(&mut self.u, &mut self.dev, &mut self.load, &mut out, ITER)
                .1
            {
                return Err("PP triode failed to converge during calibration".into());
            }
            if s >= warmup {
                for (acc, v) in sum
                    .iter_mut()
                    .zip([out[O_GRID] - idle_grid, out[O_TAP] - self.idle_tap])
                {
                    acc[0] += v * si;
                    acc[1] += v * co;
                }
            }
        }
        let gain = |row| {
            let [si, co]: [f64; 2] = sum[row];
            2e3 * si.hypot(co) / window as f64
        };
        Ok((gain(0), gain(1).copysign(sum[1][0])))
    }

    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            splitter: self.dev.splitter,
            dk: self.full.dk.state(),
            supply: self.supply,
            last_supply_draw: self.last_supply_draw,
            flux: self.dev.flux,
            load: self.load.clone(),
            v_prev: self.v_prev,
            y: self.y,
        }
    }

    /// Restore only snapshots from the same build (netlist, load, and rate).
    /// Ignore a different splitter before touching any signal or supply state.
    pub fn restore(&mut self, s: &Snapshot) {
        self.restore_state(s, false);
    }

    pub(in crate::harmonics::circuit) fn recover_signal(&mut self, s: &Snapshot) {
        self.restore_state(s, true);
    }

    fn restore_state(&mut self, s: &Snapshot, keep_supply: bool) {
        if self.dev.splitter != s.splitter {
            return;
        }
        self.full.dk.set_state(&s.dk);
        if !keep_supply {
            self.supply = s.supply;
        }
        self.last_supply_draw = s.last_supply_draw;
        self.dev.flux = s.flux;
        self.load.clone_from(&s.load);
        self.v_prev = s.v_prev;
        self.y = s.y;
    }

    /// A retry begins at the last accepted state, and commits only after
    /// every substep converges. This includes the core flux and load history.
    fn retry(
        &mut self,
        j: usize,
        m: usize,
        v: f64,
        cap: usize,
        limit: usize,
        out: &mut [f64; O_COUNT],
    ) -> (usize, bool) {
        let sub = &mut self.subs[j];
        sub.dk.copy_state_from(&self.full.dk);
        self.work_load.clone_from(&self.load);
        let mut dev = self.dev;
        let mut used = 0;
        for i in 1..=m {
            let left = limit - used;
            if left == 0 {
                return (used, false);
            }
            let t = i as f64 / m as f64;
            self.u[INPUT] = self.v_prev + t * (v - self.v_prev);
            let (iters, ok) = sub.step(
                &mut self.u,
                &mut dev,
                &mut self.work_load,
                out,
                cap.min(left),
            );
            used += iters;
            if !ok {
                return (used, false);
            }
        }
        self.full.dk.copy_state_from(&sub.dk);
        std::mem::swap(&mut self.load, &mut self.work_load);
        self.dev = dev;
        (used, true)
    }

    #[inline]
    fn step(
        &mut self,
        lag: usize,
        v: f64,
        cap: usize,
        limit: usize,
        out: &mut [f64; O_COUNT],
    ) -> (usize, bool) {
        let full_cap = cap.min(limit);
        if full_cap == 0 {
            return (0, false);
        }
        self.u[INPUT] = v;
        if lag > 1 {
            let sup = &mut self.supers[lag.min(MAX_LAG) - 2];
            sup.dk.copy_state_from(&self.full.dk);
            let (used, ok) = sup.step(&mut self.u, &mut self.dev, &mut self.load, out, full_cap);
            if ok {
                self.full.dk.copy_state_from(&sup.dk);
                self.stats.supers += 1;
            }
            return (used, ok);
        }
        let (used, ok) = self
            .full
            .step(&mut self.u, &mut self.dev, &mut self.load, out, full_cap);
        if ok {
            self.stats.full += 1;
            return (used, true);
        }
        let (used, divisions) =
            newton::retry_dk(limit, used, MIN_SUB_ITER, |level, m, remaining| {
                self.retry(level, m, v, cap, remaining, out)
            });
        if let Some(m) = divisions {
            self.stats.record_substeps(m);
        }
        (used, divisions.is_some())
    }

    #[cfg(test)]
    pub(super) fn recovery_test_state(&self) -> (&LoadState, ([u64; 3], Option<u64>)) {
        (&self.load, self.supply.history_bits())
    }

    #[inline]
    fn supply_draw(&self, out: &[f64; O_COUNT]) -> f64 {
        // Only the plate resistor of the split-load stage draws B+.
        let driver_draw = match self.dev.splitter {
            PpPhaseSplitter::LongTail => {
                INPUT_IDLE_CURRENT
                    + out[O_SPLITTER_LEFT] / SPLITTER_OHM[0]
                    + out[O_SECOND_FEED] / SPLITTER_OHM[1]
            }
            PpPhaseSplitter::Cathodyne => {
                out[O_SECOND_FEED] / INPUT_PLATE_OHM + out[O_SPLITTER_LEFT] / CATHODYNE_OHM
            }
        };
        driver_draw
            + out[O_WINDING_LEFT] / self.winding_dcr[0]
            + out[O_WINDING_RIGHT] / self.winding_dcr[1]
    }

    pub(crate) fn supply_voltage(&self) -> f64 {
        self.supply.rail()
    }

    pub(crate) fn idle_supply_draw(&self) -> f64 {
        self.idle_supply_draw
    }

    pub(crate) fn last_supply_draw(&self) -> f64 {
        self.last_supply_draw
    }

    /// The shared chassis supply this lane owns and its solver step.
    pub(super) fn chassis_supply(&self) -> (Supply, f64) {
        (self.supply, self.full.dk.ctx.h)
    }

    pub(super) fn set_chassis_supply(&mut self, supply: &Supply) {
        self.supply = *supply;
    }

    /// Take the signal state of `other`, an amp of the same build, in the
    /// existing buffers: a stereo chassis lane handed between threads.
    pub(super) fn copy_signal_state(&mut self, other: &Self) {
        if self.dev.splitter != other.dev.splitter {
            return;
        }
        self.full.dk.inherit_lane(&other.full.dk);
        self.dev = other.dev;
        self.supply = other.supply;
        self.last_supply_draw = other.last_supply_draw;
        self.u.copy_from_slice(&other.u);
        self.load.clone_from(&other.load);
        self.v_prev = other.v_prev;
        self.y = other.y;
        self.stats = other.stats;
    }

    /// Advance once after all channels have used the same B+ voltage.
    pub(crate) fn advance_shared_supply(&mut self, total_draw: f64) {
        let h = self.full.dk.ctx.h;
        self.supply.advance(total_draw, h, h);
    }

    /// The channel supplies source limiting, the iteration budget and the
    /// final output clamp. `None` holds the last accepted output.
    #[inline]
    pub(in crate::harmonics::circuit) fn skipped(&mut self) {
        self.advance_shared_supply(self.last_supply_draw + self.silent_supply_draw);
    }

    pub fn tick(&mut self, x: f64, lag: usize, cap: usize, limit: usize) -> (Option<f64>, usize) {
        self.tick_with_rail(x, lag, cap, limit, None)
    }

    #[inline]
    pub(crate) fn tick_with_rail(
        &mut self,
        x: f64,
        lag: usize,
        cap: usize,
        limit: usize,
        external_rail: Option<f64>,
    ) -> (Option<f64>, usize) {
        let v = self.in_scale * x;
        let rail = external_rail.unwrap_or_else(|| self.supply_voltage());
        self.u[DRIVER_RAIL] = rail;
        self.u[CENTRE_TAP] = rail;
        self.u[DOUBLE_CENTRE_TAP] = rail;
        let mut out = [0.0; O_COUNT];
        let (used, ok) = self.step(lag, v, cap, limit, &mut out);
        self.stats.iters += used as u64;
        self.stats.max_iter = self.stats.max_iter.max(used);
        if ok {
            self.v_prev = v;
            self.last_supply_draw = self.supply_draw(&out);
        }
        if external_rail.is_none() {
            let h = self.full.dk.ctx.h;
            self.supply.advance(
                self.last_supply_draw + self.silent_supply_draw,
                h * lag.clamp(1, MAX_LAG) as f64,
                h * lag as f64,
            );
        }
        let y = (out[O_TAP] - self.idle_tap) * self.out_scale;
        if ok && y.is_finite() {
            self.y = y;
            return (Some(y), used);
        }
        self.stats.held += 1;
        (None, used)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_pairs_settle_within_fixed_bias_idle_ratings() {
        for mismatch_db in [0.0, 1.0] {
            let c = PpTriodeCircuit {
                mismatch_db,
                ..PP_TRIODE_REFERENCE
            };
            let mut amp = Amp::new(
                &c,
                &Load::from_ref(&audivane_protocol::LoadRef::Resistor { ohm: 8.0 }).unwrap(),
                48_000.0,
            )
            .unwrap();
            let mut out = [0.0; O_COUNT];
            assert!(amp.step(1, 0.0, ITER, ITER, &mut out).1);
            let rail = amp.supply.rail();
            let currents = [O_WINDING_LEFT, O_WINDING_RIGHT]
                .map(|index| out[index] / amp.winding_dcr[index - O_WINDING_LEFT]);
            eprintln!("{mismatch_db} dB mismatch: rail {rail:.1} V, idle current {currents:?}");
            assert!((280.0..400.0).contains(&rail));
            assert!(
                currents
                    .iter()
                    .all(|&a| (0.02..=0.07).contains(&a) && rail * a < 40.0)
            );
        }
    }

    #[test]
    fn triangular_step_solves_the_full_jacobian_with_conducting_power_grids() {
        let (net, _) = netlist(&PP_TRIODE_REFERENCE, 350.0, 1.0 / (8.0 * 186.0));
        for rate in [192_000.0, 768_000.0] {
            for step in [0.25, 0.5, 1.0, 2.0, 3.0, 4.0] {
                let dk = Dk::new(&net, step / rate, Integrator::Trapezoidal).unwrap();
                let km = dk.port_map();
                assert!(has_triangular_jacobian(km));
                for grid_conductance in [0.0, 0.002] {
                    let mut jd = [0.0001; MAXK];
                    jd[DRIVER_PORTS] = grid_conductance;
                    jd[DRIVER_PORTS + 1] = 0.5 * grid_conductance;
                    let mut jo = [0.0; MAXOFF];
                    jo[..PLATE_TO_GRID.len()]
                        .copy_from_slice(&[0.002, 0.001, 0.0011, 0.004, 0.0044]);
                    let rhs = [
                        0.7, 2.0, 1.0, -10.0, -1.0, 12.0, 8.0, -4.0, -15.0, 20.0, 17.0,
                    ];
                    let mut dv = rhs;
                    assert!(newton_step(km, &jd, &jo, &mut dv));
                    let mut di = std::array::from_fn::<_, PORT_COUNT, _>(|p| jd[p] * dv[p]);
                    for (&(p, g), x) in PLATE_TO_GRID.iter().zip(jo) {
                        di[p] += x * dv[g];
                    }
                    for q in 0..PORT_COUNT {
                        let k_di = km[q].iter().zip(di).map(|(k, i)| k * i).sum::<f64>();
                        assert!((k_di - dv[q] - rhs[q]).abs() < 1e-10, "port {q}");
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod cathodyne_tests;
