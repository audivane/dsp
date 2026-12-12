use super::ORDERS;
use super::clip_fit::{ClipFit, GridDrive, ShiftedCurves, fit_clip, shifted_curves};
use super::devices::{
    EkvFet, HIGH_MU_TRIODE, LINE_TRIODE, OTL_TRIODE, POWER_PENTODE, POWER_TRIODE, Pentode,
    SharedPpMosfet, Triode,
};
use super::projection::{dct, model_harmonics, normalized_orders};
use std::f64::consts::PI;

const KOREN_URL: &str = "https://www.normankoren.com/Audio/Tubemodspice_article.html";

// ------------------------------------------------------------------- presets

pub(super) struct LevelCheck {
    pub(super) input_dbfs: f64,
    pub(super) fundamental_db: f64,
    pub(super) h: [f64; ORDERS + 1],
}

pub(super) struct Preset {
    pub(super) name: &'static str,
    pub(super) device: &'static str,
    pub(super) operating_point: Vec<(&'static str, f64)>,
    pub(super) h: [f64; ORDERS + 1],
    pub(super) checks: Vec<LevelCheck>,
    pub(super) source: String,
    /// The curve past the edge, fitted to the same device ([`fit_clip`]).
    pub(super) clip: Option<ClipFit>,
}

impl Preset {
    /// With the clip curve fitted to `curve` (the same device, any input).
    fn with_curves(mut self, curves: Option<ShiftedCurves>) -> Self {
        if let Some(c) = &mut self.clip {
            c.curves = curves;
        }
        self
    }

    fn clipped(
        mut self,
        curve: &dyn Fn(f64) -> f64,
        grid: (Option<f64>, Option<f64>),
        device: &'static str,
        blocking: Option<(f64, f64)>,
        recovery_ms: Option<f64>,
    ) -> Self {
        self.clip = Some(fit_clip(
            curve,
            &self.h,
            grid,
            device,
            blocking,
            recovery_ms,
        ));
        self
    }
}

/// Project `curve(x)` (x = -1..1 is the stated grid swing) and build a preset.
fn preset_from_curve<F>(
    name: &'static str,
    device: &'static str,
    operating_point: Vec<(&'static str, f64)>,
    source: String,
    curve: F,
) -> Preset
where
    F: Fn(f64) -> f64,
{
    let h = normalized_orders(dct(curve));
    let checks = [-6.0, -12.0, -20.0]
        .into_iter()
        .map(|input_dbfs| {
            let a = model_harmonics(&h, 10f64.powf(input_dbfs / 20.0));
            LevelCheck {
                input_dbfs,
                fundamental_db: 20.0 * a[1].abs().log10(),
                h: std::array::from_fn(|k| if k < 2 { 0.0 } else { a[k] / a[1] }),
            }
        })
        .collect();
    Preset {
        name,
        device,
        operating_point,
        h,
        checks,
        source,
        clip: None,
    }
}

/// Single-ended triode common-cathode stage with a resistive plate load.
#[allow(clippy::too_many_arguments)]
fn triode_stage(
    name: &'static str,
    tube: Triode,
    supply_v: f64,
    load_ohm: f64,
    bias_v: f64,
    swing_v: f64,
    grid: GridDrive,
    blocking: Option<(f64, f64)>,
) -> Preset {
    let plate = |x: f64| tube.plate_voltage(supply_v, load_ohm, grid.vg(bias_v + swing_v * x));
    let vp_q = plate(0.0);
    let ip_q_ma = (supply_v - vp_q) / load_ohm * 1000.0;
    let v_out_pk = dct(plate)[1].abs();
    let source = format!(
        "{}; common cathode with resistive load, supply {} V, plate load {} kohm, \
         fixed bias {} V, grid swing +/-{} V peak ({:.1} V peak output) = 0 dBFS \
         (grid current ignored); quiescent plate {:.1} V at {:.2} mA; {}",
        tube.source(),
        supply_v,
        load_ohm / 1000.0,
        bias_v,
        swing_v,
        v_out_pk,
        vp_q,
        ip_q_ma,
        KOREN_URL
    );
    preset_from_curve(
        name,
        "triode common cathode",
        vec![
            ("supply_v", supply_v),
            ("load_ohm", load_ohm),
            ("bias_v", bias_v),
            ("grid_swing_v_peak", swing_v),
            ("output_v_peak", v_out_pk),
            ("quiescent_plate_v", vp_q),
            ("quiescent_current_ma", ip_q_ma),
        ],
        source,
        plate,
    )
    .clipped(
        &plate,
        (Some(grid.reserve(bias_v, swing_v)), None),
        "triode",
        blocking,
        None,
    )
}

/// Single-ended triode driver with a constant-current plate load: the plate
/// current source holds the DC point, and the AC load is the next stage's
/// grid resistor (an AC load line through the quiescent point).
#[allow(clippy::too_many_arguments)]
fn triode_ccs_stage(
    name: &'static str,
    tube: Triode,
    plate_v: f64,
    load_ac_ohm: f64,
    bias_v: f64,
    swing_v: f64,
    grid: GridDrive,
    blocking: Option<(f64, f64)>,
) -> Preset {
    let ip_q = tube.plate_current(plate_v, bias_v);
    let ip_q_ma = ip_q * 1000.0;
    let plate =
        |x: f64| tube.ac_plate_voltage(plate_v, ip_q, load_ac_ohm, grid.vg(bias_v + swing_v * x));
    let v_out_pk = dct(plate)[1].abs();
    let source = format!(
        "{}; common cathode with a constant-current plate load, quiescent plate {} V, \
         AC load {} kohm (the next grid's resistor), fixed bias {} V, grid swing +/-{} V \
         peak ({:.1} V peak output) = 0 dBFS (grid current ignored); quiescent current \
         {:.2} mA; {}",
        tube.source(),
        plate_v,
        load_ac_ohm / 1000.0,
        bias_v,
        swing_v,
        v_out_pk,
        ip_q_ma,
        KOREN_URL
    );
    preset_from_curve(
        name,
        "triode driver, constant-current load",
        vec![
            ("plate_v", plate_v),
            ("load_ac_ohm", load_ac_ohm),
            ("bias_v", bias_v),
            ("grid_swing_v_peak", swing_v),
            ("output_v_peak", v_out_pk),
            ("quiescent_current_ma", ip_q_ma),
        ],
        source,
        plate,
    )
    .clipped(
        &plate,
        (Some(grid.reserve(bias_v, swing_v)), None),
        "triode",
        blocking,
        None,
    )
}

/// Transformer-coupled single-ended class-A power triode stage on its AC load line.
#[allow(clippy::too_many_arguments)]
fn triode_ac_stage(
    name: &'static str,
    tube: Triode,
    plate_v: f64,
    load_ac_ohm: f64,
    bias_v: f64,
    swing_v: f64,
    grid: GridDrive,
    blocking: Option<(f64, f64)>,
) -> Preset {
    let ip_q = tube.plate_current(plate_v, bias_v);
    let ip_q_ma = ip_q * 1000.0;
    let plate =
        |x: f64| tube.ac_plate_voltage(plate_v, ip_q, load_ac_ohm, grid.vg(bias_v + swing_v * x));
    let v_out_pk = dct(plate)[1].abs();
    let power_w = v_out_pk * v_out_pk / (2.0 * load_ac_ohm);
    let source = format!(
        "{}; transformer-coupled class-A common cathode, plate supply {} V, AC load \
         {} kohm, fixed bias {} V, grid swing +/-{} V peak ({:.1} W into load) = 0 dBFS \
         (grid current ignored); quiescent {:.1} V at {:.1} mA; {}",
        tube.source(),
        plate_v,
        load_ac_ohm / 1000.0,
        bias_v,
        swing_v,
        power_w,
        plate_v,
        ip_q_ma,
        KOREN_URL
    );
    preset_from_curve(
        name,
        "single-ended power triode",
        vec![
            ("plate_v", plate_v),
            ("load_ac_ohm", load_ac_ohm),
            ("bias_v", bias_v),
            ("grid_swing_v_peak", swing_v),
            ("rated_power_w", power_w),
            ("quiescent_current_ma", ip_q_ma),
        ],
        source,
        plate,
    )
    .clipped(
        &plate,
        (Some(grid.reserve(bias_v, swing_v)), None),
        "triode",
        blocking,
        None,
    )
    .with_curves(blocking.map(|_| {
        // The coupling capacitor's charge moves the bias `c` swings toward
        // cutoff; the rest point moves along the DC load line (the
        // transformer primary's resistance: nearly vertical), and the stage
        // plays on its AC load line through that point.
        // r_p at the rest point, from the plate's slope.
        let h = 0.01;
        let rp = 2.0 * h
            / (tube.plate_current(plate_v + h, bias_v) - tube.plate_current(plate_v - h, bias_v));
        // The primary's time constant: its inductance over the plate's
        // resistance and the load in parallel, from its low corner.
        // The output mean follows over `L / R_L`; with the plate's own
        // response the loop settles over `L / (r_p ∥ R_L)`, the corner's.
        let follow = load_ac_ohm / (load_ac_ohm + rp);
        let load_ms = 1e3 / (2.0 * PI * PRIMARY_LOW_HZ) * (1.0 - follow);
        shifted_curves(
            &|c: f64, x: f64| {
                let vb = bias_v - c * swing_v;
                let mut ip = tube.plate_current(plate_v, vb);
                for _ in 0..60 {
                    ip = tube.plate_current(plate_v + (ip_q - ip) * PRIMARY_DC_OHM, vb);
                }
                let vp = plate_v + (ip_q - ip) * PRIMARY_DC_OHM;
                tube.ac_plate_voltage(vp, ip, load_ac_ohm, grid.vg(vb + swing_v * x))
            },
            follow,
            load_ms,
        )
    }))
}

/// The single-ended output transformer's primary resistance, ohm (the
/// circuit study's: its DC load line), and the low corner its inductance
/// makes with the plate and the load (the system's output stage).
const PRIMARY_DC_OHM: f64 = 466.0;
const PRIMARY_LOW_HZ: f64 = 15.0;

/// Transformer-coupled single-ended class-A power pentode stage on its AC load line.
#[allow(clippy::too_many_arguments)]
fn pentode_ac_stage(
    name: &'static str,
    tube: Pentode,
    plate_v: f64,
    screen_v: f64,
    load_ac_ohm: f64,
    bias_v: f64,
    swing_v: f64,
    grid: GridDrive,
    blocking: Option<(f64, f64)>,
) -> Preset {
    let ip_q = tube.plate_current(plate_v, bias_v, screen_v);
    let ip_q_ma = ip_q * 1000.0;
    let plate = |x: f64| {
        tube.ac_plate_voltage(
            plate_v,
            ip_q,
            load_ac_ohm,
            grid.vg(bias_v + swing_v * x),
            screen_v,
        )
    };
    let v_out_pk = dct(plate)[1].abs();
    let power_w = v_out_pk * v_out_pk / (2.0 * load_ac_ohm);
    let source = format!(
        "{}; transformer-coupled class-A common cathode, plate supply {} V, screen {} V, \
         AC load {} kohm, fixed bias {} V, grid swing +/-{} V peak ({:.1} W into load) = 0 dBFS \
         (grid current ignored); quiescent {:.1} V at {:.1} mA; {}",
        tube.source(),
        plate_v,
        screen_v,
        load_ac_ohm / 1000.0,
        bias_v,
        swing_v,
        power_w,
        plate_v,
        ip_q_ma,
        KOREN_URL
    );
    preset_from_curve(
        name,
        "single-ended power pentode",
        vec![
            ("plate_v", plate_v),
            ("screen_v", screen_v),
            ("load_ac_ohm", load_ac_ohm),
            ("bias_v", bias_v),
            ("grid_swing_v_peak", swing_v),
            ("rated_power_w", power_w),
            ("quiescent_current_ma", ip_q_ma),
        ],
        source,
        plate,
    )
    .clipped(
        &plate,
        (Some(grid.reserve(bias_v, swing_v)), None),
        "pentode",
        blocking,
        None,
    )
}

/// Two transformer-coupled class-A power triode halves in push-pull difference.
/// `second_half_gain_db` is the gain error of the inverting half: 0 dB is
/// perfectly balanced, even orders cancel.
#[allow(clippy::too_many_arguments)]
fn push_pull_ac_stage(
    name: &'static str,
    tube: Triode,
    plate_v: f64,
    load_ac_ohm_per_half: f64,
    bias_v: f64,
    swing_v: f64,
    second_half_gain_db: f64,
    grid: GridDrive,
    blocking: Option<(f64, f64)>,
) -> Preset {
    let ip_q = tube.plate_current(plate_v, bias_v);
    let ip_q_ma = ip_q * 1000.0;
    let half = |x: f64| {
        tube.ac_plate_voltage(
            plate_v,
            ip_q,
            load_ac_ohm_per_half,
            grid.vg(bias_v + swing_v * x),
        )
    };
    let gain = 10f64.powf(second_half_gain_db / 20.0);
    let diff = move |x: f64| half(x) - gain * half(-x);
    let v_pp_pk = dct(diff)[1].abs();
    let load_pp_ohm = 2.0 * load_ac_ohm_per_half;
    let power_w = v_pp_pk * v_pp_pk / (2.0 * load_pp_ohm);
    let source = format!(
        "{}; transformer-coupled class-A push-pull pair, plate supply {} V, \
         {} kohm plate-to-plate ({} kohm per half), fixed bias {} V, grid swing +/-{} V \
         peak per half ({:.1} W into load) = 0 dBFS (grid current ignored); \
         second-half gain {:+.1} dB; quiescent {:.1} V at {:.1} mA per tube; {}",
        tube.source(),
        plate_v,
        load_pp_ohm / 1000.0,
        load_ac_ohm_per_half / 1000.0,
        bias_v,
        swing_v,
        power_w,
        second_half_gain_db,
        plate_v,
        ip_q_ma,
        KOREN_URL
    );
    preset_from_curve(
        name,
        "push-pull power triode pair",
        vec![
            ("halves", 2.0),
            ("plate_v", plate_v),
            ("load_pp_ohm", load_pp_ohm),
            ("bias_v", bias_v),
            ("grid_swing_v_peak", swing_v),
            ("second_half_gain_db", second_half_gain_db),
            ("rated_power_w", power_w),
            ("quiescent_current_ma", ip_q_ma),
        ],
        source,
        diff,
    )
    .clipped(
        &diff,
        (
            Some(grid.reserve(bias_v, swing_v)),
            Some(grid.reserve(bias_v, swing_v)),
        ),
        "triode",
        blocking,
        None,
    )
}

/// Single-ended class-A MOSFET power stage with local degeneration and no
/// global feedback: square-law drain current `i = K (v_gs - V_t)^2` above
/// threshold, the resistance in the source `R_s` giving local feedback,
/// `v_in = v_gs + R_s i` (a source follower's `R_s` is its load).
/// `degeneration` is `g_m R_s` at the quiescent point
/// (`g_m = 2 sqrt(K I_q)`), `swing` the peak drain-current excursion over
/// `I_q` at full scale (below 1: class A, never cut off).
/// Normalised (K = 1, I_q = 1): the levels depend only on the two ratios.
fn mosfet_class_a_stage(name: &'static str, degeneration: f64, swing: f64) -> Preset {
    let (k, iq) = (1.0f64, 1.0f64);
    let v_ov = (iq / k).sqrt();
    let rs = degeneration / (2.0 * (k * iq).sqrt());
    // The input at the quiescent point, and the drain current for an input.
    let v_in_q = v_ov + rs * iq;
    let current = |v_in: f64| {
        // v_in = u + R_s K u^2, u = v_gs - V_t >= 0.
        if v_in <= 0.0 {
            return 0.0;
        }
        let u = if rs > 0.0 {
            (-1.0 + (1.0 + 4.0 * rs * k * v_in).sqrt()) / (2.0 * rs * k)
        } else {
            v_in
        };
        k * u * u
    };
    // The input amplitude whose positive peak lifts the current by `swing`.
    let target = iq * (1.0 + swing);
    let (mut lo, mut hi) = (0.0, 10.0 * v_in_q);
    for _ in 0..100 {
        let a = 0.5 * (lo + hi);
        if current(v_in_q + a) < target {
            lo = a;
        } else {
            hi = a;
        }
    }
    let amp = 0.5 * (lo + hi);
    let i_min = current(v_in_q - amp) / iq;
    let source = format!(
        "Square-law MOSFET (i = K (v_gs - V_t)^2); single-ended class-A stage with local \
         degeneration g_m R_s = {degeneration} (a source follower into its load) and no \
         global feedback; drain \
         current swings +{:.0} % / -{:.0} % of the quiescent current at 0 dBFS (rated \
         output, never cut off)",
        100.0 * swing,
        100.0 * (1.0 - i_min)
    );
    preset_from_curve(
        name,
        "single-ended class-A MOSFET",
        vec![
            ("degeneration_gm_rs", degeneration),
            ("current_swing_up", swing),
            ("current_swing_down", 1.0 - i_min),
        ],
        source,
        move |x: f64| current(v_in_q + amp * x) - iq,
    )
    .clipped(
        // Past the edge: the drain current runs to zero (cutoff) on one
        // half, and the output reaches its rail on the other, the supply
        // MOSFET_RAIL times the rated swing (the follower's drop at full
        // current included).
        &move |x: f64| (current(v_in_q + amp * x) - iq).min(MOSFET_RAIL * swing * iq),
        (None, None),
        "solid_state",
        None,
        None,
    )
}

/// A class-A follower's rail over its rated output swing: the class A
/// MOSFET reference circuit reaches +19.9 V from a 20 V rail at a 12.8 V
/// rated peak; its other half stops where the drain current runs out
/// (-I_q R, -15.9 V on 8 ohm).
const MOSFET_RAIL: f64 = 19.9 / 12.8;

/// Complementary push-pull class-A MOSFET source-follower pair on a shared
/// output node with explicit source resistors `rs`, `±rail` supplies,
/// channel-length modulation `lambda`, and `mismatch_db` P-over-N `g_m`
/// mismatch (matching the circuit reference `harm_circuit_mosfet`).
fn mosfet_pp_class_a_stage(name: &'static str) -> Preset {
    let (iq, rs, rail, source_ohm, lambda, mismatch_db, load_ohm, v_out_pk) =
        (1.0, 0.1, 20.0, 0.27, 0.002, 0.5, 8.0, 12.8);
    let pair = SharedPpMosfet::new(
        iq,
        rs,
        rail,
        source_ohm,
        lambda,
        mismatch_db,
        load_ohm,
        v_out_pk,
    );
    let source = format!(
        "EKV complementary class-A MOSFET source-follower pair on a shared output node \
         (V_t = 4 V, K_n = {:.3} / K_p = {:.3} A/V^2, g_m mismatch {:+.1} dB, lambda = {}/V, \
         I_q = {} A each, R_s = {} ohm per source, z_out = {} ohm, +/-{} V rails); \
         {:.1} V peak ({:.2} W) into {} ohm at 0 dBFS, no global feedback",
        pair.n.k,
        pair.p.k,
        mismatch_db,
        lambda,
        iq,
        rs,
        source_ohm,
        rail,
        v_out_pk,
        v_out_pk * v_out_pk / (2.0 * load_ohm),
        load_ohm
    );
    preset_from_curve(
        name,
        "push-pull class-A MOSFET",
        vec![
            ("halves", 2.0),
            ("quiescent_current_a", iq),
            ("source_resistor_ohm", rs),
            ("output_impedance_ohm", source_ohm),
            ("k_n", pair.n.k),
            ("k_p", pair.p.k),
            ("gm_mismatch_db", mismatch_db),
            ("lambda_per_v", lambda),
            ("rail_v", rail),
            ("load_ohm", load_ohm),
            ("output_v_peak", v_out_pk),
        ],
        source,
        move |x: f64| pair.vout_norm(x, load_ohm),
    )
    // Past the edge the pair's own solve: one device cuts off at `4 I_q`
    // of load current (the other carries it all) and the output then
    // rises at one device's slope until the follower reaches its rail.
    .clipped(
        &move |x: f64| pair.vout_norm(x, load_ohm),
        (None, None),
        "solid_state",
        None,
        None,
    )
}

/// Degenerated N-JFET common-source front-end stage driving a class-A MOSFET
/// follower gate (matching `harm_circuit_mosfet`: `I_DSS = 24 mA`,
/// `V_p = -1.2 V`, `12 mA` standing, `g_m R_s = 15`, `+36 / -20 V` rails,
/// `13.23 V` peak drain swing = 0 dBFS rated output into 8 ohm).
fn jfet_driver_stage(name: &'static str) -> Preset {
    let (idss, vp, iq, degen, lambda, v_pos, v_neg) =
        (0.024, -1.2, 0.012, 15.0, 0.005, 36.0, -20.0);
    let jfet = EkvFet {
        k: idss / (vp * vp),
        vt: vp,
        s: 2.0 * 1.3 * 0.02585,
        lambda,
    };
    let gm_j = jfet.gm_at(iq, 15.0);
    let r_sj = degen / gm_j;
    let v_s0 = v_neg + iq * r_sj;
    // Idle drain sits at the single-ended follower's gate voltage (~5.08 V).
    let g_se = 1.0 / 0.27 - (0.002 * 2.0 / (1.0 + 0.002 * 20.0)) - 1.0 / 2000.0;
    let se_fet = EkvFet {
        k: EkvFet::k_for_gm(g_se, 2.0, 20.0, 4.0, 2.0 * 1.6 * 0.02585, 0.002),
        vt: 4.0,
        s: 2.0 * 1.6 * 0.02585,
        lambda: 0.002,
    };
    let v_gate0 = se_fet.vgs_for(2.0, 20.0);
    let vds_j0 = v_gate0 - v_s0;
    let vgs_j0 = jfet.vgs_for(iq, vds_j0);
    let v_gb = v_s0 + vgs_j0;
    let r_d = (v_pos - v_gate0) / iq;
    let drain_ac = move |v_in_ac: f64| {
        let vg = v_gb + v_in_ac;
        let mut i = iq;
        for _ in 0..30 {
            let vs = v_neg + i * r_sj;
            let vd = v_pos - i * r_d;
            let (val, dg, dd) = jfet.id(vg - vs, vd - vs);
            let res = val - i;
            if res.abs() < 1e-14 {
                break;
            }
            let df = -dg * r_sj - dd * (r_d + r_sj) - 1.0;
            i = (i - res / df).max(0.0);
        }
        v_gate0 - (v_pos - i * r_d)
    };
    // Gate swing needed to drive the follower to 12.8 V peak into 8 ohm.
    let target_gate = 12.8 * (1.0 + 0.27 / 8.0);
    let mut vin_pk = target_gate * (r_sj / r_d);
    for _ in 0..8 {
        let a1 = dct(|x| drain_ac(vin_pk * x))[1].abs();
        vin_pk *= target_gate / a1;
    }
    let source = format!(
        "EKV N-JFET common-source front end (I_DSS = {:.0} mA, V_p = {} V, I_q = {:.0} mA, \
         g_m R_s = {degen}, lambda = {lambda}/V, R_s = {:.0} ohm to {v_neg} V, R_d = {:.0} ohm \
         to +{v_pos} V); {:.1} V peak drain swing ({:.2} V peak input) = 0 dBFS, no global feedback",
        idss * 1e3,
        vp,
        iq * 1e3,
        r_sj,
        r_d,
        target_gate,
        vin_pk
    );
    preset_from_curve(
        name,
        "single-ended class-A JFET driver",
        vec![
            ("idss_ma", idss * 1e3),
            ("pinch_off_v", vp),
            ("quiescent_current_ma", iq * 1e3),
            ("degeneration_gm_rs", degen),
            ("source_resistor_ohm", r_sj),
            ("drain_resistor_ohm", r_d),
            ("drain_swing_v_peak", target_gate),
        ],
        source,
        move |x: f64| drain_ac(vin_pk * x),
    )
    // Past the edge the drain's own limits, asymmetric: on one half the
    // JFET cuts off and the drain rises toward its supply through `R_d`;
    // on the other the drain falls until the JFET leaves saturation
    // (`v_ds` collapses), about 1.5 dB past the rated swing.
    .clipped(
        &move |x: f64| drain_ac(vin_pk * x),
        (None, None),
        "solid_state",
        None,
        None,
    )
}

/// Output-transformerless (OTL) triode cathode follower AC-coupled to a
/// headphone load through its quiescent operating point.
fn triode_cf_stage(
    name: &'static str,
    tube: Triode,
    plate_to_cathode_v: f64,
    load_ac_ohm: f64,
    bias_v: f64,
    swing_v: f64,
) -> Preset {
    let ip_q = tube.plate_current(plate_to_cathode_v, bias_v);
    let ip_q_ma = ip_q * 1000.0;
    let h = 1e-3;
    let di_dvp = (tube.plate_current(plate_to_cathode_v + h, bias_v)
        - tube.plate_current(plate_to_cathode_v - h, bias_v))
        / (2.0 * h);
    let di_dvg = (tube.plate_current(plate_to_cathode_v, bias_v + h)
        - tube.plate_current(plate_to_cathode_v, bias_v - h))
        / (2.0 * h);
    let rout_ohm = 1.0 / (di_dvg + di_dvp);
    let cathode = |x: f64| {
        tube.cf_cathode_voltage(plate_to_cathode_v, ip_q, bias_v, load_ac_ohm, swing_v * x)
    };
    let v_out_pk = dct(cathode)[1].abs();
    let power_mw = v_out_pk * v_out_pk / (2.0 * load_ac_ohm) * 1000.0;
    let source = format!(
        "{}; OTL cathode follower AC-coupled to {} ohm load, quiescent plate-to-cathode {} V, \
         bias {} V ({:.1} mA, output impedance {:.0} ohm), grid swing +/-{} V peak ({:.1} V peak / \
         {:.0} mW into load) = 0 dBFS; {}",
        tube.source(),
        load_ac_ohm,
        plate_to_cathode_v,
        bias_v,
        ip_q_ma,
        rout_ohm,
        swing_v,
        v_out_pk,
        power_mw,
        KOREN_URL
    );
    preset_from_curve(
        name,
        "OTL triode cathode follower",
        vec![
            ("plate_to_cathode_v", plate_to_cathode_v),
            ("load_ac_ohm", load_ac_ohm),
            ("bias_v", bias_v),
            ("grid_swing_v_peak", swing_v),
            ("output_v_peak", v_out_pk),
            ("output_impedance_ohm", rout_ohm),
            ("quiescent_current_ma", ip_q_ma),
        ],
        source,
        cathode,
    )
    // Past the edge the follower's own solve: the tube cuts off on one
    // half (the AC-coupled load then sinks at most `I_q R_L`); on the other
    // the grid rises above the cathode and draws current through the
    // driver's source impedance, which holds the grid near the cathode, so
    // the swing stops rising.
    .clipped(
        &otl_driven(tube, plate_to_cathode_v, ip_q, bias_v, load_ac_ohm, swing_v),
        (Some(otl_grid_onset(&cathode, bias_v, swing_v)), None),
        "triode",
        None,
        None,
    )
}

/// The OTL follower's driver: a high-mu plate's source impedance, ohm.
const OTL_DRIVER_OHM: f64 = 40_000.0;

/// The cathode follower's output for input `x` with grid current: the grid
/// (AC volts `vg`) sits where the source `swing x` minus its drop across
/// [`OTL_DRIVER_OHM`] meets the grid current the grid-to-cathode voltage
/// draws (Child law, `GridDrive`).
fn otl_driven(
    tube: Triode,
    vak_q: f64,
    ip_q: f64,
    bias_v: f64,
    load_ac_ohm: f64,
    swing_v: f64,
) -> impl Fn(f64) -> f64 {
    let grid = GridDrive {
        rs: OTL_DRIVER_OHM,
        k: 800.0,
        vg0: 0.0,
    };
    move |x: f64| {
        let vs = swing_v * x;
        let vk = |vg: f64| tube.cf_cathode_voltage(vak_q, ip_q, bias_v, load_ac_ohm, vg);
        let drop = |vg: f64| {
            let vgk = bias_v + vg - vk(vg) - grid.vg0;
            if vgk > 0.0 {
                vgk.powf(1.5) / grid.k * grid.rs
            } else {
                0.0
            }
        };
        if drop(vs) <= 0.0 {
            return vk(vs);
        }
        let (mut lo, mut hi) = (vs.min(0.0), vs);
        for _ in 0..80 {
            let vg = 0.5 * (lo + hi);
            if vg + drop(vg) < vs {
                lo = vg;
            } else {
                hi = vg;
            }
        }
        vk(0.5 * (lo + hi))
    }
}

/// Where the follower's grid rises above its cathode, in swings past the
/// edge (0 if it already does at the edge).
fn otl_grid_onset(cathode: &dyn Fn(f64) -> f64, bias_v: f64, swing_v: f64) -> f64 {
    let vgk = |x: f64| bias_v + swing_v * x - cathode(x);
    if vgk(1.0) >= 0.0 {
        return 0.0;
    }
    let (mut lo, mut hi) = (1.0, 16.0);
    for _ in 0..80 {
        let m = 0.5 * (lo + hi);
        if vgk(m) < 0.0 {
            lo = m;
        } else {
            hi = m;
        }
    }
    0.5 * (lo + hi) - 1.0
}

/// Ideal differential pair: `y = tanh(g x)`, odd orders only.
fn differential_pair(name: &'static str, gain: f64) -> Preset {
    let thermal_mv = 25.85;
    let full_scale_mv = 2.0 * thermal_mv * gain;
    let source = format!(
        "Ideal differential pair (exponential BJT pair), y = tanh(g x), g = {}, \
         x = v_id / (2 V_T), 2 V_T = {:.2} mV at 300 K; full-scale input {:.1} mV peak \
         = 0 dBFS; odd orders only, no DC",
        gain,
        2.0 * thermal_mv,
        full_scale_mv
    );
    preset_from_curve(
        name,
        "differential pair",
        vec![
            ("tanh_gain", gain),
            ("thermal_voltage_mv", thermal_mv),
            ("input_full_scale_mv_peak", full_scale_mv),
        ],
        source,
        move |x| (gain * x).tanh(),
    )
    // The tail current bounds the pair: `tanh` past the edge too.
    .clipped(
        &move |x: f64| (gain * x).tanh(),
        (None, None),
        "solid_state",
        None,
        None,
    )
}

/// Coupling capacitors, in ms per ohm (`R C` in ms).
const COUPLING_100N: f64 = 0.1e-6 * 1e3;
const COUPLING_220N: f64 = 0.22e-6 * 1e3;
const COUPLING_470N: f64 = 0.47e-6 * 1e3;

/// Operating points: each stage is anchored near its clean full rated output
/// (just below grid current for triodes, above the screen knee for the power
/// pentode), so system presets back off `drive_db` to realistic listening or
/// line-level peaks.
pub(super) fn presets() -> Vec<Preset> {
    vec![
        triode_stage(
            "single-ended triode, high-mu",
            HIGH_MU_TRIODE,
            300.0,
            100_000.0,
            -1.5,
            1.0,
            // Fed from a line source (about 1 kohm), no coupling capacitor.
            GridDrive {
                rs: 1_000.0,
                k: 8_000.0,
                vg0: 0.0,
            },
            None,
        ),
        triode_ac_stage(
            "single-ended triode, low-mu",
            POWER_TRIODE,
            350.0,
            4_000.0,
            -73.0,
            71.0,
            // Driven by a medium-mu driver (about 7.7 kohm) through a 1 kohm
            // stopper, 0.47 uF into a 150 kohm grid leak; its grid conducts
            // from about -0.5 V at 6e-4 A/V^1.5 (the circuit study's values:
            // grid current from +5.2 dBFS in `set_amp`).
            GridDrive {
                rs: 8_700.0,
                k: 1.0 / 6e-4,
                vg0: -0.5,
            },
            Some((COUPLING_470N * (7_700.0 + 1_000.0), COUPLING_470N * 150e3)),
        ),
        triode_ccs_stage(
            "single-ended triode, driver",
            LINE_TRIODE,
            200.0,
            150_000.0,
            -6.0,
            5.5,
            // Driven by an input triode (about 38 kohm), 0.1 uF into 470
            // kohm.
            GridDrive {
                rs: 38_000.0,
                k: 3_000.0,
                vg0: 0.0,
            },
            Some((COUPLING_100N * (38_000.0 + 2_000.0), COUPLING_100N * 470e3)),
        ),
        triode_stage(
            "single-ended triode, line stage",
            LINE_TRIODE,
            250.0,
            22_000.0,
            -6.0,
            2.0,
            GridDrive {
                rs: 38_000.0,
                k: 3_000.0,
                vg0: 0.0,
            },
            Some((COUPLING_100N * (38_000.0 + 2_000.0), COUPLING_100N * 470e3)),
        ),
        pentode_ac_stage(
            "single-ended pentode",
            POWER_PENTODE,
            350.0,
            250.0,
            3_000.0,
            -22.0,
            10.0,
            // Driven by a pentode or high-mu driver (about 20 kohm), 0.1 uF
            // into 220 kohm.
            GridDrive {
                rs: 20_000.0,
                k: 800.0,
                vg0: 0.0,
            },
            Some((COUPLING_100N * (20_000.0 + 1_000.0), COUPLING_100N * 220e3)),
        ),
        push_pull_ac_stage(
            "push-pull triode, balanced",
            POWER_TRIODE,
            350.0,
            2_500.0,
            -70.0,
            68.0,
            0.0,
            // Driven by a phase splitter and driver (about 5 kohm), 0.22 uF
            // into 100 kohm.
            GridDrive {
                rs: 5_000.0,
                k: 800.0,
                vg0: 0.0,
            },
            Some((COUPLING_220N * (5_000.0 + 1_000.0), COUPLING_220N * 100e3)),
        ),
        push_pull_ac_stage(
            "push-pull triode, 1 dB imbalance",
            POWER_TRIODE,
            350.0,
            2_500.0,
            -70.0,
            68.0,
            1.0,
            GridDrive {
                rs: 5_000.0,
                k: 800.0,
                vg0: 0.0,
            },
            Some((COUPLING_220N * (5_000.0 + 1_000.0), COUPLING_220N * 100e3)),
        ),
        differential_pair("differential pair, odd-order", 1.0),
        mosfet_class_a_stage("single-ended MOSFET, class A", 30.0, 0.8),
        mosfet_pp_class_a_stage("push-pull MOSFET, class A"),
        jfet_driver_stage("single-ended JFET, driver"),
        triode_cf_stage(
            "OTL triode cathode follower",
            OTL_TRIODE,
            135.0,
            300.0,
            -45.0,
            30.0,
        ),
    ]
}
