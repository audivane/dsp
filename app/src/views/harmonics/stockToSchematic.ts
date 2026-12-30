import type { CustomCircuit, CustomPart, CustomTriodeModel } from "../../api/generated";
import type { CircuitAssembly } from "../../lib/harmonics/harmonicsCircuitAssembly";

type Builder = {
  parts: CustomPart[];
  ownerOf: Map<string, string>;
  nodes: Set<string>;
  add: (owner: string, part: CustomPart) => void;
};

function makeBuilder(): Builder {
  const parts: CustomPart[] = [];
  const ownerOf = new Map<string, string>();
  const nodes = new Set<string>();
  const recordPins = (pins: Record<string, string>) => {
    for (const node of Object.values(pins)) {
      if (node !== "0") nodes.add(node);
    }
  };
  return {
    parts,
    ownerOf,
    nodes,
    add(owner, part) {
      parts.push(part);
      ownerOf.set(part.id, owner);
      recordPins(part.pins as Record<string, string>);
    },
  };
}

const num = (v: unknown, fallback: number): number =>
  typeof v === "number" && Number.isFinite(v) ? v : fallback;

function triodeModel(raw: unknown, fallback: CustomTriodeModel): CustomTriodeModel {
  if (raw === "high_mu" || raw === "medium_mu" || raw === "low_mu_power" || raw === "otl_mu2") return raw;
  return fallback;
}

const res = (id: string, a: string, b: string, ohm: number): CustomPart => ({
  kind: "resistor", id, pins: { a, b }, ohm: Math.max(1e-3, ohm),
});
const cap = (id: string, a: string, b: string, farad: number): CustomPart => ({
  kind: "capacitor", id, pins: { a, b }, farad: Math.max(1e-12, farad),
});
const ind = (id: string, a: string, b: string, henry: number): CustomPart => ({
  kind: "inductor", id, pins: { a, b }, henry: Math.max(1e-9, henry),
});
const vsrc = (id: string, plus: string, minus: string, volts: number): CustomPart => ({
  kind: "voltage_source", id, pins: { plus, minus }, volts,
});
const isrc = (id: string, from: string, to: string, amps: number): CustomPart => ({
  kind: "current_source", id, pins: { from, to }, amps,
});
const diode = (id: string, anode: string, cathode: string, model: "silicon" | "tube"): CustomPart => ({
  kind: "diode", id, pins: { anode, cathode }, model,
});
const tri = (id: string, plate: string, grid: string, cathode: string, model: CustomTriodeModel): CustomPart => ({
  kind: "triode", id, pins: { plate, grid, cathode }, model,
});
const pent = (id: string, plate: string, grid: string, screen: string, cathode: string): CustomPart => ({
  kind: "pentode", id, pins: { plate, grid, screen, cathode }, model: "pp_pentode",
});
const bjt = (
  id: string, collector: string, base: string, emitter: string,
  model: "small_n" | "small_p" | "driver_n" | "driver_p" | "power_n" | "power_p",
): CustomPart => ({
  kind: "bjt", id, pins: { collector, base, emitter }, model,
});
const jfet = (id: string, drain: string, gate: string, source: string, model: "jfet_n" | "jfet_p"): CustomPart => ({
  kind: "jfet", id, pins: { drain, gate, source }, model,
});
const mosfet = (id: string, drain: string, gate: string, source: string, model: "class_a_n" | "class_a_p"): CustomPart => ({
  kind: "mosfet", id, pins: { drain, gate, source }, model,
});
const xfmr = (id: string, plate: string, rail: string, out: string): CustomPart => ({
  kind: "output_transformer", id, pins: { plate, rail, out }, model: "se_4k8",
});

// Stock drawings extend the single-ended transformer symbol with the
// other end of the primary. This pin is local to the schematic renderer.
function pushPullTransformer(): CustomPart {
  const pins = { plate: "pl", rail: "b", plate_right: "pr", out: "out" };
  return { kind: "output_transformer", id: "X1", pins, model: "se_4k8" };
}

/**
 * Expands a stock circuit assembly into an equivalent electrical schematic
 * (`CustomCircuit`) so stock and custom circuits share the exact same
 * component-level IEEE schematic renderer (`CustomSchematic`).
 */
export function stockToSchematic(assembly: CircuitAssembly): {
  circuit: CustomCircuit;
  ownerOf: Map<string, string>;
} {
  const b = makeBuilder();
  const p = assembly.parts;

  switch (assembly.family) {
    case "se_triode": {
      const k1 = p.driver_cathode ? "k1" : "0";
      const k2 = p.power_cathode ? "k2" : "0";
      b.add("driver", res("Rs1", "in", "g1", 1000));
      b.add("driver", tri("T1", "p1", "g1", k1, triodeModel(p.driver?.tube, "medium_mu")));
      if (p.driver_load?.kind === "resistor") {
        b.add("driver_load", res("Rp1", "b", "p1", num(p.driver_load.ohm, 33000)));
      } else {
        b.add("driver_load", isrc("I1", "b", "p1", 0.006));
      }
      if (p.driver_cathode) {
        b.add("driver_cathode", res("Rk1", "k1", "0", num(p.driver_cathode.driver_ohm, 820)));
      }
      if (p.driver_bypass) {
        b.add("driver_bypass", cap("Ck1", "k1", "0", num(p.driver_bypass.driver_bypass_uf, 100) * 1e-6));
      }
      if (p.coupling?.coupling === "direct") {
        b.add("coupling", res("Rs2", "p1", "g2", num(p.coupling.stopper_ohm, 1000)));
      } else {
        b.add("coupling", cap("C1", "p1", "g2a", num(p.coupling?.cap_uf, 0.47) * 1e-6));
        b.add("coupling", res("Rg2", "g2a", "0", num(p.coupling?.leak_kohm, 100) * 1000));
        b.add("coupling", res("Rs2", "g2a", "g2", num(p.coupling?.stopper_ohm, 1000)));
      }
      b.add("power", tri("T2", "p2", "g2", k2, triodeModel(p.power?.tube, "low_mu_power")));
      if (p.power_cathode) {
        b.add("power_cathode", res("Rk2", "k2", "0", num(p.power_cathode.power_ohm, 1000)));
      }
      if (p.power_bypass) {
        b.add("power_bypass", cap("Ck2", "k2", "0", num(p.power_bypass.power_bypass_uf, 100) * 1e-6));
      }
      b.add("transformer", xfmr("X1", "p2", "b", "out"));
      b.add("supply", vsrc("Vb", "b", "0", num(p.driver_load?.rail_v ?? p.power?.plate_v, 350)));
      if (p.supply && !p.supply.regulated) {
        b.add("supply", cap("Cres", "b", "0", num(p.supply.reservoir_uf, 47) * 1e-6));
      }
      break;
    }

    case "line_stage": {
      const outFrom = p.follower ? "k2" : "p1";
      b.add("gain", res("Rs1", "in", "g1", 1000));
      b.add("gain", tri("T1", "p1", "g1", "k1", triodeModel(p.gain?.tube, "high_mu")));
      b.add("plate", res("Rp1", "b", "p1", num(p.plate?.plate_ohm, 100000)));
      b.add("cathode", res("Rk1", "k1", "0", num(p.cathode?.cathode_ohm, 1500)));
      if (p.bypass) {
        b.add("bypass", cap("Ck1", "k1", "0", num(p.bypass.bypass_uf, 22) * 1e-6));
      }
      if (p.follower) {
        b.add("follower", tri("T2", "b", "p1", "k2", "otl_mu2"));
      }
      if (p.follower_cathode) {
        b.add("follower_cathode", res("Rk2", "k2", "0", num(p.follower_cathode.cathode_ohm, 3300)));
      }
      b.add("coupling", cap("C1", outFrom, "out", num(p.coupling?.coupling_uf, 2.2) * 1e-6));
      b.add("supply", vsrc("Vb", "b", "0", num(p.plate?.bplus_v, 250)));
      break;
    }

    case "mosfet_follower": {
      const rail = num(p.supply?.rail, 24);
      const pushPull = p.mosfet?.topology === "push_pull";
      const capOut = p.coupling?.output_coupling === "capacitor";
      b.add("jfet_supply", vsrc("Vj", "vj", "0", 24));
      b.add("jfet", res("Rg1", "in", "g1", 1000));
      b.add("jfet", jfet("J1", "d1", "g1", "s1", "jfet_n"));
      b.add("jfet", res("Rd1", "vj", "d1", 2200));
      b.add("jfet", res("Rs1", "s1", "0", 220));
      b.add("gate_protection", diode("D1", "d1", "s2", "silicon"));
      if (pushPull) {
        b.add("mosfet", mosfet("M1", "vp", "d1", "s2", "class_a_n"));
        b.add("mosfet", mosfet("M2", "vn", "d1", "s2", "class_a_p"));
      } else {
        b.add("mosfet", mosfet("M1", "vp", "d1", "s2", "class_a_n"));
        b.add("mosfet", isrc("Isink", "s2", "vn", num(p.mosfet?.iq, 1.5)));
      }
      if (capOut) {
        b.add("coupling", cap("Cout", "s2", "out", num(p.coupling?.cap_mf, 4.7) * 1e-3));
      } else {
        b.add("coupling", res("Rout", "s2", "out", 0.1));
        b.add("coupling", cap("Cservo", "s2", "d1", 100e-9));
      }
      b.add("supply", vsrc("Vpos", "vp", "0", rail));
      b.add("supply", vsrc("Vneg", "vn", "0", -rail));
      b.add("supply", cap("Cpos", "vp", "0", num(p.supply?.reservoir_uf, 10000) * 1e-6));
      b.add("supply", cap("Cneg", "vn", "0", num(p.supply?.reservoir_uf, 10000) * 1e-6));
      break;
    }

    case "pp_triode": {
      b.add("mains_transformer", vsrc("Vac", "ac", "0", 340));
      b.add("rectifier", diode("D1", "ac", "rect", "tube"));
      b.add("reservoir", cap("Cres", "rect", "0", num(p.reservoir?.reservoir_uf, 47) * 1e-6));
      b.add("choke", ind("L1", "rect", "b", num(p.choke?.choke_h, 10)));
      b.add("filter", cap("Cflt", "b", "0", num(p.filter?.filter_uf, 47) * 1e-6));
      b.add("driver", vsrc("VinRail", "bin", "0", 200));
      b.add("driver", cap("Cin", "in", "input", 1e-6));
      b.add("driver", res("Rin", "input", "0", 470000));
      b.add("driver", res("Rs1", "input", "g1", 1000));
      b.add("driver", tri("T1", "p1", "g1", "k1", "high_mu"));
      b.add("driver", res("Rp1", "bin", "p1", 150000));
      b.add("driver", res("Rk1", "k1", "0", 1200));
      b.add("driver", cap("Cp1", "p1", "0", 30e-12));

      const cathodyne = p.phase_splitter?.phase_splitter === "cathodyne";
      b.add("phase_splitter", res("Rs2", "p1", "ga", 1000));
      b.add("phase_splitter", res("Rpa", "b", "pa", 22000));
      b.add("phase_splitter", cap("Cpa", "pa", "0", 10e-12));
      if (cathodyne) {
        b.add("phase_splitter", tri("T2", "pa", "ga", "ka", "medium_mu"));
        b.add("phase_splitter", res("Rka", "ka", "0", 22000));
        b.add("phase_splitter", cap("Cka", "ka", "0", 10e-12));
      } else {
        b.add("phase_splitter", tri("T2a", "pa", "ga", "kt", "medium_mu"));
        b.add("phase_splitter", tri("T2b", "pb", "gb", "kt", "medium_mu"));
        b.add("phase_splitter", res("Rtail", "kt", "0", 10000));
        b.add("phase_splitter", res("Rgb", "p1", "gb", 1e6));
        b.add("phase_splitter", cap("Cgb", "gb", "0", 4.7e-6));
        b.add("phase_splitter", res("Rpb", "b", "pb", 24000));
        b.add("phase_splitter", cap("Cpb", "pb", "0", 10e-12));
      }
      b.add("power_left", vsrc("Vbias", "bias", "0", num(p.power_left?.bias_v, -73)));
      for (const [owner, side, source, grid] of [
        ["coupling_left", "1", "pa", "gl"],
        ["coupling_right", "2", cathodyne ? "ka" : "pb", "gr"],
      ]) {
        const coupled = "rc" + side;
        b.add(owner, cap("C" + side, source, coupled, 0.33e-6));
        b.add(owner, res("Rg" + side, coupled, "bias", 100000));
        b.add(owner, res("Rstop" + side, coupled, grid, 1000));
        b.add(owner, cap("Cg" + side, grid, "0", 70e-12));
      }
      b.add("power_left", tri("T3", "pl", "gl", "0", "low_mu_power"));
      b.add("power_right", tri("T4", "pr", "gr", "0", "low_mu_power"));
      b.add("transformer", pushPullTransformer());
      break;
    }

    case "pp_pentode": {
      b.add("mains_transformer", vsrc("Vac", "ac", "0", 420));
      b.add("rectifier", diode("D1", "ac", "rect", "tube"));
      b.add("reservoir", cap("Cres", "rect", "0", num(p.reservoir?.reservoir_uf, 47) * 1e-6));
      b.add("choke", ind("L1", "rect", "b", num(p.choke?.choke_h, 10)));
      b.add("filter", cap("Cflt", "b", "0", num(p.filter?.filter_uf, 47) * 1e-6));
      b.add("screen_feed", res("Rscr", "b", "scr", num(p.screen_feed?.screen_feed_ohm, 1000)));
      b.add("phase_splitter", tri("T1a", "gl", "in", "kt", "medium_mu"));
      b.add("phase_splitter", tri("T1b", "gr", "fb", "kt", "medium_mu"));
      b.add("phase_splitter", res("Rtail", "kt", "0", 22000));
      b.add("phase_splitter", res("Rpa", "b", "gl", 47000));
      b.add("phase_splitter", res("Rpb", "b", "gr", 47000));
      b.add("power_left", pent("U1", "pl", "gl", "scr", "0"));
      b.add("power_right", pent("U2", "pr", "gr", "scr", "0"));
      b.add("transformer", pushPullTransformer());
      b.add("feedback", res("Rfb", "out", "fb", 10000));
      b.add("feedback", res("Rfg", "fb", "0", 1000));
      break;
    }

    case "ss_feedback": {
      const vdc = Math.round(num(p.mains_transformer?.secondary_rms_v, 27) * Math.SQRT2);
      const resF = num(p.reservoir?.reservoir_mf, 15) * 1e-3;
      const reIn = num(p.differential?.input_emitter_ohm, 100);
      const rDrv = num(p.drivers?.driver_base_ohm, 100);
      const rEm = num(p.emitter_resistors?.emitter_ohm, 0.22);
      b.add("mains_transformer", vsrc("Vpos", "pos", "0", vdc));
      b.add("mains_transformer", vsrc("Vneg", "neg", "0", -vdc));
      b.add("rectifier", diode("D1", "pos", "vp", "silicon"));
      b.add("rectifier", diode("D2", "vn", "neg", "silicon"));
      b.add("reservoir", cap("Cpos", "vp", "0", resF));
      b.add("reservoir", cap("Cneg", "vn", "0", resF));
      b.add("input_coupling", cap("Cin", "in", "b1", num(p.input_coupling?.input_cap_uf, 10) * 1e-6));
      b.add("input_bias", res("Rin", "b1", "0", num(p.input_bias?.input_bias_ohm, 10000)));
      b.add("tail_source", isrc("I1", "vp", "tail", num(p.tail_source?.tail_ma, 4) * 1e-3));
      b.add("differential", bjt("Q1", "c1", "b1", "e1", "small_p"));
      const vintage = p.differential?.front_end === "vintage";
      b.add("differential", bjt("Q2", vintage ? "vn" : "c2", "fb", "e2", "small_p"));
      b.add("differential", res("Re1", "tail", "e1", reIn));
      b.add("differential", res("Re2", "tail", "e2", reIn));
      if (vintage) {
        b.add("differential", res("Rc1", "c1", "vn", 310));
      } else {
        b.add("differential", bjt("Qm1", "c1", "c2", "em1", "small_n"));
        b.add("differential", bjt("Qm2", "c2", "c2", "em2", "small_n"));
        b.add("differential", res("Rm1", "em1", "vn", 68));
        b.add("differential", res("Rm2", "em2", "vn", 68));
        b.add("vas", bjt("Qbuf", "0", "c1", "buf", "small_n"));
        b.add("vas", res("Rbuf", "buf", "vn", 1000));
      }
      b.add("vas", bjt("Q3", "bn", vintage ? "c1" : "buf", "vn", "small_n"));
      b.add("vas_source", isrc("I2", "vp", "bp", num(p.vas_source?.vas_ma, 6) * 1e-3));
      b.add("miller", cap("Cc", "bn", "c1", num(p.miller?.miller_pf, 100) * 1e-12));
      b.add("bias", bjt("Q4", "bp", "vb", "bn", "small_n"));
      b.add("bias", res("Rvb1", "bp", "vb", num(p.bias?.bias_top_ohm, 1000)));
      b.add("bias", res("Rvb2", "vb", "bn", num(p.bias?.bias_bottom_ohm, 220)));
      b.add("bias", cap("Cvb", "bp", "bn", num(p.bias?.bias_bypass_uf, 22) * 1e-6));
      b.add("drivers", res("Rb5", "bp", "b5", rDrv));
      b.add("drivers", res("Rb6", "bn", "b6", rDrv));
      b.add("drivers", bjt("Q5", "vp", "b5", "e5", "driver_n"));
      b.add("drivers", bjt("Q6", "vn", "b6", "e6", "driver_p"));
      b.add("drivers", res("Rbr", "e5", "e6", num(p.drivers?.driver_bridge_ohm, 220)));
      b.add("drivers", cap("Csp", "e5", "e6", num(p.drivers?.driver_speedup_uf, 0.47) * 1e-6));
      b.add("emitters", bjt("Q7", "vp", "e5", "e7", "power_n"));
      b.add("emitters", bjt("Q8", "vn", "e6", "e8", "power_p"));
      b.add("emitter_resistors", res("Re7", "e7", "mid", rEm));
      b.add("emitter_resistors", res("Re8", "e8", "mid", rEm));
      b.add("feedback", res("Rfb", "mid", "fb", num(p.feedback?.feedback_ohm, 10000)));
      b.add("feedback", res("Rfg", "fb", "fbc", num(p.feedback?.feedback_ground_ohm, 560)));
      b.add("feedback", cap("Cfb", "fbc", "0", num(p.feedback?.feedback_cap_uf, 100) * 1e-6));
      b.add("zobel", res("Rz", "mid", "z", num(p.zobel?.zobel_ohm, 10)));
      b.add("zobel", cap("Cz", "z", "0", num(p.zobel?.zobel_nf, 100) * 1e-9));
      b.add("output_coil", ind("Lo", "mid", "out", num(p.output_coil?.output_coil_uh, 0.7) * 1e-6));
      b.add("output_coil", res("Ro", "mid", "out", num(p.output_coil?.coil_damping_ohm, 10)));
      break;
    }
  }

  return {
    circuit: {
      version: 1,
      nodes: Array.from(b.nodes),
      ports: { input: { node: "in" }, output: { node: "out" } },
      parts: b.parts,
    },
    ownerOf: b.ownerOf,
  };
}
