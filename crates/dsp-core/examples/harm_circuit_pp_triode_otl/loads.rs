//! Element values from the corresponding protocol load archetypes.

use super::solver::Netlist;
use std::f64::consts::TAU;

pub fn speaker(net: &mut Netlist, tap: usize, k: f64) {
    let w1 = net.node();
    let w2 = net.node();
    let w3 = net.node();
    net.r(tap, w1, 5.8 * k);
    net.l(w1, w2, 0.55e-3 * k);
    net.l(w2, w3, 0.34e-3 * k);
    net.r(w2, w3, 17.0 * k);
    let l = parallel_resonance(net, w3, 39.0 * k, 66.0, 4.8);
    let w4 = net.node();
    let w5 = net.node();
    let box_l = l / 0.89;
    net.r(w3, w4, 1.3 * k);
    net.l(w4, w5, box_l);
    net.c(w5, 0, 1.0 / ((TAU * 47.0).powi(2) * box_l));

    let t1 = net.node();
    let t2 = net.node();
    net.r(tap, t1, 7.4 * k);
    net.c(t1, t2, 4.5e-6 / k);
    net.l(t2, 0, 0.033e-3 * k);
}

pub fn headphone(net: &mut Netlist, tap: usize) {
    let coil = net.node();
    let suspension = net.node();
    net.r(tap, coil, 290.0);
    net.l(coil, suspension, 1.75e-3);
    parallel_resonance(net, suspension, 330.0, 90.0, 2.2);
}

fn parallel_resonance(net: &mut Netlist, node: usize, r: f64, hz: f64, q: f64) -> f64 {
    let w = TAU * hz;
    let l = r / (w * q);
    net.r(node, 0, r);
    net.l(node, 0, l);
    net.c(node, 0, 1.0 / (w * w * l));
    l
}
