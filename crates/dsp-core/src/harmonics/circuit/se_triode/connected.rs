//! Regulated SET parts with a physical jack ahead of the driver grid.

use super::{Devices, O_LOAD, P_GD, P_GP, Values, netlist};
use crate::harmonics::circuit::devices::{Core, Flux};
use crate::harmonics::circuit::solver::dk::{Elem, Netlist};
use audivane_protocol::circuit::{CircuitBias, SeInputNetwork, SeTriodeCircuit, TriodeCapacitance};

pub(in crate::harmonics::circuit) struct Parts {
    pub net: Netlist,
    pub dev: Devices,
    pub u: Vec<f64>,
    pub input: usize,
    pub load: usize,
    pub n2: f64,
}

/// Use the same driver, bias, coupling, power tube and transformer as the
/// standalone circuit. Replace the ideal drive at the grid stopper with
/// the amp's jack coupling cap and grid leak to its DC bias reference.
pub(in crate::harmonics::circuit) fn parts(
    c: &SeTriodeCircuit,
    input: SeInputNetwork,
) -> Result<Parts, String> {
    let (v, driver, power) = Values::new(c)?;
    let (mut net, src, _) = netlist(c, &v, 1.0 / (v.n2 * c.transformer.nominal_ohm), false);
    let fixed = c.bias == CircuitBias::Fixed;
    let core = Core::gapped(
        c.transformer.primary_h,
        c.transformer.gap_share,
        c.transformer.dc_flux,
        v.iq_power,
    );
    let dev = Devices {
        driver,
        power,
        core,
        flux: Flux {
            lam: core.flux_for(v.iq_power),
            v: 0.0,
        },
        rectifier: None,
        rect_port: 0,
        ccs: v.driver_source(c),
        grid_current: c.grid.grid_current,
        split_fixed: false,
        split_cathode: false,
    };
    let (jack, _) = net.vsrc[src.input];
    let after_cap = net.node();
    let (grid, _) = net.ports[P_GD];
    let stopper = net
        .elems
        .iter_mut()
        .find(|elem| matches!(elem, Elem::R(a, b, _) if (*a, *b) == (jack, grid)));
    let Some(Elem::R(a, _, _)) = stopper else {
        return Err("missing SET driver grid stopper".into());
    };
    *a = after_cap;
    net.c(jack, after_cap, input.cap_uf * 1e-6);
    let mut bias_node = 0;
    let mut bias_source = None;
    if fixed {
        bias_node = net.node();
        bias_source = Some(net.vsrc(bias_node, 0));
    }
    net.r(after_cap, bias_node, input.leak_kohm * 1e3);
    stamp_caps(
        &mut net,
        P_GD,
        input
            .driver_caps
            .unwrap_or(TriodeCapacitance::for_tube(c.driver.tube)),
    );
    stamp_caps(
        &mut net,
        P_GP,
        input
            .power_caps
            .unwrap_or(TriodeCapacitance::for_tube(c.power.tube)),
    );
    net.outputs.truncate(O_LOAD + 1);
    let mut u = vec![0.0; net.sources()];
    u[src.supply] = v.bplus;
    if let Some(b) = bias_source {
        u[b] = c.driver.bias_v;
    }
    if let Some(b) = src.bias {
        u[b] = c.power.bias_v;
    }
    if let Some(k) = src.cathode_ref {
        u[k] = v.power_cathode_ref_v;
    }
    Ok(Parts {
        net,
        dev,
        u,
        input: src.input,
        load: src.load + usize::from(fixed),
        n2: v.n2,
    })
}

/// Each grid/plate port pair uses a common physical cathode.
pub(in crate::harmonics::circuit) fn stamp_caps(
    net: &mut Netlist,
    grid_port: usize,
    caps: TriodeCapacitance,
) {
    let (g, k) = net.ports[grid_port];
    let (p, plate_cathode) = net.ports[grid_port + 1];
    debug_assert_eq!(k, plate_cathode);
    for (a, b, pf) in [
        (g, p, caps.grid_plate_pf),
        (g, k, caps.grid_cathode_pf),
        (p, k, caps.plate_cathode_pf),
    ] {
        if pf > 0.0 {
            net.c(a, b, pf * 1e-12);
        }
    }
}
