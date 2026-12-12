use super::projection::dct;

// --------------------------------------------------------------- device models

/// Koren triode parameters for a tube archetype.
#[derive(Clone, Copy)]
pub(super) struct Triode {
    kind: &'static str,
    mu: f64,
    ex: f64,
    kg1: f64,
    kp: f64,
    kvb: f64,
}

/// Koren pentode parameters for a power pentode archetype. `kg2` only affects
/// screen current, which the plate-current equation does not use; it is kept
/// so the source line names the full parameter set.
#[derive(Clone, Copy)]
pub(super) struct Pentode {
    kind: &'static str,
    mu: f64,
    ex: f64,
    kg1: f64,
    kg2: f64,
    kp: f64,
    kvb: f64,
}

pub(super) const HIGH_MU_TRIODE: Triode = Triode {
    kind: "high-mu small-signal triode",
    mu: 100.0,
    ex: 1.4,
    kg1: 1060.0,
    kp: 600.0,
    kvb: 300.0,
};

pub(super) const LINE_TRIODE: Triode = Triode {
    kind: "medium-mu line-stage triode",
    mu: 21.5,
    ex: 1.3,
    kg1: 1180.0,
    kp: 84.0,
    kvb: 300.0,
};

pub(super) const POWER_TRIODE: Triode = Triode {
    kind: "directly heated low-mu power triode",
    mu: 3.92,
    ex: 1.5,
    kg1: 2140.3,
    kp: 64.0,
    kvb: 300.0,
};

pub(super) const OTL_TRIODE: Triode = Triode {
    kind: "low-mu OTL output triode",
    mu: 2.0,
    ex: 1.4,
    kg1: 1400.0,
    kp: 14.0,
    kvb: 300.0,
};

pub(super) const POWER_PENTODE: Pentode = Pentode {
    kind: "power pentode",
    mu: 7.9,
    ex: 1.35,
    kg1: 890.0,
    kg2: 4800.0,
    kp: 60.0,
    kvb: 24.0,
};

/// `log(1 + exp(x))` without overflow on either side.
fn softplus(x: f64) -> f64 {
    if x > 0.0 {
        x + (-x).exp().ln_1p()
    } else {
        x.exp().ln_1p()
    }
}

impl Triode {
    /// Koren triode plate current, equation (4) of the article. The published
    /// `(1 + sgn(E1))` factor is kept as written; some SPICE libraries halve it,
    /// which scales current and moves the load-line operating point.
    pub(super) fn plate_current(&self, vp: f64, vg: f64) -> f64 {
        let e1 =
            (vp / self.kp) * softplus(self.kp * (1.0 / self.mu + vg / (self.kvb + vp * vp).sqrt()));
        if e1 <= 0.0 {
            0.0
        } else {
            2.0 * e1.powf(self.ex) / self.kg1
        }
    }

    /// Plate voltage on a resistive load line: solve `vp + ip(vp, vg) R = V+`.
    pub(super) fn plate_voltage(&self, supply: f64, load: f64, vg: f64) -> f64 {
        solve_plate(supply, load, |vp| self.plate_current(vp, vg))
    }

    /// Plate voltage on a transformer-coupled AC load line through `(vp_q, ip_q)`:
    /// solve `vp + (ip(vp, vg) - ip_q) * load_ac = vp_q`.
    pub(super) fn ac_plate_voltage(&self, vp_q: f64, ip_q: f64, load_ac: f64, vg: f64) -> f64 {
        solve_plate(vp_q + ip_q * load_ac, load_ac, |vp| {
            self.plate_current(vp, vg)
        })
    }

    /// AC cathode voltage of a cathode follower biased at `(vak_q, ip_q)`
    /// driving an AC-coupled load `load_ac` for AC grid voltage `vg_ac`:
    /// solve `ip(vak_q - vk, bias + vg_ac - vk) = ip_q + vk / load_ac`.
    pub(super) fn cf_cathode_voltage(
        &self,
        vak_q: f64,
        ip_q: f64,
        bias: f64,
        load_ac: f64,
        vg_ac: f64,
    ) -> f64 {
        let (mut lo, mut hi) = (-ip_q * load_ac * 2.0 - 50.0, vak_q - 0.1);
        for _ in 0..100 {
            let vk = 0.5 * (lo + hi);
            let lhs = self.plate_current(vak_q - vk, bias + vg_ac - vk);
            let rhs = ip_q + vk / load_ac;
            if lhs > rhs {
                lo = vk;
            } else {
                hi = vk;
            }
        }
        0.5 * (lo + hi)
    }

    pub(super) fn source(&self) -> String {
        format!(
            "Koren triode model ({}, mu={}, ex={}, kg1={}, kp={}, kvb={})",
            self.kind, self.mu, self.ex, self.kg1, self.kp, self.kvb
        )
    }
}

impl Pentode {
    /// Koren pentode plate current, equation (5) of the article.
    pub(super) fn plate_current(&self, vp: f64, vg: f64, screen: f64) -> f64 {
        let e1 = (screen / self.kp) * softplus(self.kp * (1.0 / self.mu + vg / screen));
        if e1 <= 0.0 {
            0.0
        } else {
            2.0 * e1.powf(self.ex) / self.kg1 * (vp / self.kvb).atan()
        }
    }

    /// Plate voltage on a transformer-coupled AC load line through `(vp_q, ip_q)`.
    pub(super) fn ac_plate_voltage(
        &self,
        vp_q: f64,
        ip_q: f64,
        load_ac: f64,
        vg: f64,
        screen: f64,
    ) -> f64 {
        solve_plate(vp_q + ip_q * load_ac, load_ac, |vp| {
            self.plate_current(vp, vg, screen)
        })
    }

    pub(super) fn source(&self) -> String {
        format!(
            "Koren pentode model ({}, mu={}, ex={}, kg1={}, kg2={} [screen current, \
             not used], kp={}, kvb={})",
            self.kind, self.mu, self.ex, self.kg1, self.kg2, self.kp, self.kvb
        )
    }
}

/// Solve `vp + current(vp) * load = v_eff` by bisection. The plate current is
/// monotonic in `vp` for both models, and grid current is ignored (the stated
/// swings stay below 0 V).
pub(super) fn solve_plate<F>(v_eff: f64, load: f64, current: F) -> f64
where
    F: Fn(f64) -> f64,
{
    let (mut lo, mut hi) = (0.0, v_eff);
    for _ in 0..100 {
        let vp = 0.5 * (lo + hi);
        if vp + current(vp) * load < v_eff {
            lo = vp;
        } else {
            hi = vp;
        }
    }
    0.5 * (lo + hi)
}

/// EKV FET model (`i = K [F(v_gs - V_t) - F(v_gd - V_t)] (1 + lambda |v_ds|)`),
/// smooth across square-law saturation, triode and subthreshold (Enz,
/// Krummenacher and Vittoz, 1995), matching `examples/harm_circuit_mosfet`.
#[derive(Clone, Copy)]
pub(super) struct EkvFet {
    pub(super) k: f64,
    pub(super) vt: f64,
    pub(super) s: f64,
    pub(super) lambda: f64,
}

impl EkvFet {
    fn f(&self, x: f64) -> (f64, f64) {
        let z = x / self.s;
        let l = softplus(z);
        let sig = if z >= 0.0 {
            1.0 / (1.0 + (-z).exp())
        } else {
            let e = z.exp();
            e / (1.0 + e)
        };
        (self.s * self.s * l * l, 2.0 * self.s * l * sig)
    }

    /// `(i_d, di/dv_gs, di/dv_ds)`.
    pub(super) fn id(&self, vgs: f64, vds: f64) -> (f64, f64, f64) {
        let (ff, dff) = self.f(vgs - self.vt);
        let (fr, dfr) = self.f(vgs - vds - self.vt);
        let base = self.k * (ff - fr);
        let m = 1.0 + self.lambda * vds.abs();
        let dm = self.lambda * vds.signum();
        (
            base * m,
            self.k * (dff - dfr) * m,
            self.k * dfr * m + base * dm,
        )
    }

    pub(super) fn vgs_for(&self, i: f64, vds: f64) -> f64 {
        let (mut lo, mut hi) = (self.vt - 3.0, self.vt + 40.0);
        for _ in 0..120 {
            let m = 0.5 * (lo + hi);
            if self.id(m, vds).0 < i {
                lo = m;
            } else {
                hi = m;
            }
        }
        0.5 * (lo + hi)
    }

    pub(super) fn gm_at(&self, i: f64, vds: f64) -> f64 {
        let v = self.vgs_for(i, vds);
        self.id(v, vds).1
    }

    pub(super) fn k_for_gm(gm: f64, i: f64, vds: f64, vt: f64, s: f64, lambda: f64) -> f64 {
        let (mut lo, mut hi) = (1e-3f64.ln(), 1e3f64.ln());
        for _ in 0..100 {
            let m = 0.5 * (lo + hi);
            let f = Self {
                k: m.exp(),
                vt,
                s,
                lambda,
            };
            if f.gm_at(i, vds) < gm {
                lo = m;
            } else {
                hi = m;
            }
        }
        (0.5 * (lo + hi)).exp()
    }
}

/// Shared-node complementary class-A MOSFET source-follower pair: N and P
/// devices biased at `iq` each through explicit source resistors `rs` into a
/// shared output node, with `±rail` supplies, channel-length modulation
/// `lambda`, `z_out` small-signal output impedance, and `mismatch_db` P-over-N
/// `g_m` mismatch. In a matched square-law pair one device cuts off at `4 I_q`.
#[derive(Clone, Copy)]
pub(super) struct SharedPpMosfet {
    pub(super) n: EkvFet,
    pub(super) p: EkvFet,
    iq: f64,
    rs: f64,
    rail: f64,
    source_ohm: f64,
    vgs_n0: f64,
    vsg_p0: f64,
    /// Input peak amplitude producing `v_out_pk` fundamental into `load_ohm`.
    vin_pk: f64,
}

impl SharedPpMosfet {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        iq: f64,
        rs: f64,
        rail: f64,
        source_ohm: f64,
        lambda: f64,
        mismatch_db: f64,
        load_ohm: f64,
        v_out_pk: f64,
    ) -> Self {
        let vt = 4.0;
        let s = 2.0 * 1.6 * 0.02585;
        let ratio = 10f64.powf(mismatch_db / 20.0);
        let gds = lambda * iq / (1.0 + lambda * rail);
        let z_of = |gm_n: f64| {
            let branch = |gm: f64| 1.0 / (1.0 / (gm + gds) + rs);
            1.0 / (branch(gm_n) + branch(gm_n * ratio))
        };
        let (mut lo, mut hi) = (1e-3f64, 1e3f64);
        for _ in 0..160 {
            let m = (lo * hi).sqrt();
            if z_of(m) > source_ohm {
                lo = m;
            } else {
                hi = m;
            }
        }
        let gm_n = (lo * hi).sqrt();
        let gm_p = gm_n * ratio;
        let n = EkvFet {
            k: EkvFet::k_for_gm(gm_n, iq, rail, vt, s, lambda),
            vt,
            s,
            lambda,
        };
        let p = EkvFet {
            k: EkvFet::k_for_gm(gm_p, iq, rail, vt, s, lambda),
            vt,
            s,
            lambda,
        };
        let vgs_n0 = n.vgs_for(iq, rail - iq * rs);
        let vsg_p0 = p.vgs_for(iq, rail - iq * rs);
        let mut stage = Self {
            n,
            p,
            iq,
            rs,
            rail,
            source_ohm,
            vgs_n0,
            vsg_p0,
            vin_pk: v_out_pk * (1.0 + source_ohm / load_ohm),
        };
        for _ in 0..8 {
            let a1 = dct(|x| stage.vout(stage.vin_pk * x, load_ohm))[1];
            stage.vin_pk *= v_out_pk / a1;
        }
        stage
    }

    fn branch_current(&self, fet: &EkvFet, v_g_rel: f64, v_d_rel: f64) -> (f64, f64) {
        let mut i = self.iq;
        for _ in 0..30 {
            let (val, dg, dd) = fet.id(v_g_rel - i * self.rs, v_d_rel - i * self.rs);
            let res = val - i;
            let df = -(dg + dd) * self.rs - 1.0;
            if res.abs() < 1e-13 {
                // di/dv_out = -(dg + dd) / (1 + (dg + dd) rs) for N (sign handled by caller).
                let g_eff = (dg + dd) / (1.0 + (dg + dd) * self.rs);
                return (i, g_eff);
            }
            i = (i - res / df).max(0.0);
        }
        let (_, dg, dd) = fet.id(v_g_rel - i * self.rs, v_d_rel - i * self.rs);
        (i, (dg + dd) / (1.0 + (dg + dd) * self.rs))
    }

    /// Output voltage into `load_ohm` for input `v_in` (V).
    fn vout(&self, v_in: f64, load_ohm: f64) -> f64 {
        let vgn = v_in + self.vgs_n0 + self.iq * self.rs;
        let vgp = v_in - (self.vsg_p0 + self.iq * self.rs);
        let mut vo = v_in * load_ohm / (load_ohm + self.source_ohm);
        for _ in 0..30 {
            let (i_n, g_n) = self.branch_current(&self.n, vgn - vo, self.rail - vo);
            let (i_p, g_p) = self.branch_current(&self.p, vo - vgp, vo + self.rail);
            let res = i_n - i_p - vo / load_ohm;
            if res.abs() < 1e-12 {
                return vo;
            }
            let df = -(g_n + g_p + 1.0 / load_ohm);
            vo = (vo - res / df).clamp(-self.rail + 0.01, self.rail - 0.01);
        }
        vo
    }

    /// Output voltage at normalised input `x` (`|x| <= 1`) into `load_ohm`.
    pub(super) fn vout_norm(&self, x: f64, load_ohm: f64) -> f64 {
        self.vout(self.vin_pk * x, load_ohm)
    }
}
