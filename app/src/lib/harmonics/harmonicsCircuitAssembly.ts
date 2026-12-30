import type {
  HarmonicsDevice, HarmonicsSystem, CathodeFollower, FeedbackAmpCircuit, FeedbackAmpSupply, CircuitModel, CircuitSupply, DriverLoad, FollowerSupply, GridNetwork,
  LineLoad, LineStageCircuit, MosfetFollowerCircuit, PpPentodeCircuit, PpSupply, PpTransformer, PpTriodeCircuit,
  SeTransformer, SeTriodeCircuit, TriodeStage,
} from "../../api/generated";
import systemData from "../../../../crates/protocol/catalog/harmonics_systems.json";
import topologyData from "../../../../crates/protocol/catalog/harmonics_circuit_topology.json";
import tubePoints from "../../../../crates/protocol/catalog/harmonics_tube_points.json";

/** The stock circuits the assembly editor builds. Custom circuits get their rows from their parts (a later step). */
export type CircuitFamily = Exclude<CircuitModel["kind"], "custom">;
export type StockCircuitModel = Extract<CircuitModel, { kind: CircuitFamily }>;

export type CircuitField = {
  id: string;
  label: string;
  unit?: string;
  options?: readonly { value: string; label: string }[];
  optional?: boolean;
  min?: number;
  max?: number;
};

export type PartDefinition = {
  id: string;
  label: string;
  fields: readonly string[];
  fieldDefinitions: readonly CircuitField[];
};

type CircuitWire = { from: string; to: string; kind: "signal" | "supply" };

export type CircuitAssembly = {
  family: CircuitFamily;
  parts: Record<string, Record<string, unknown>>;
  wires: CircuitWire[];
  lineLoad?: LineLoad;
};

export const DEFAULT_CIRCUIT_LINE_LOAD = { kind: "resistor", ohm: 100_000 } as const;

type Topology = { parts: readonly PartDefinition[]; wires: readonly CircuitWire[] };

export const circuitFamilies: readonly { id: CircuitFamily; label: string }[] = [
  { id: "se_triode", label: "Single-ended triode" },
  { id: "pp_triode", label: "Push-pull triode" },
  { id: "pp_pentode", label: "Push-pull pentode" },
  { id: "ss_feedback", label: "Class AB solid state" },
  { id: "mosfet_follower", label: "Class A solid state" },
  { id: "line_stage", label: "Tube line stage / OTL" },
];

const number = (id: string, label: string, unit: string, min: number, max: number, optional?: boolean): CircuitField =>
  ({ id, label, unit, min, max, optional });
const toggle = (id: string, label: string): CircuitField => ({ id, label });
const choice = (id: string, label: string, options: Record<string, string>): CircuitField =>
  ({ id, label, options: Object.entries(options).map(([value, label]) => ({ value, label })) });
const part = (id: string, label: string, ...fieldDefinitions: CircuitField[]): PartDefinition =>
  ({ id, label, fields: fieldDefinitions.map((field) => field.id), fieldDefinitions });

const tube = choice("tube", "Tube", {
  medium_mu: "Medium-mu triode", high_mu: "High-mu triode", low_mu_power: "Low-mu power triode",
});
const plate = number("plate_v", "Plate voltage", "V", 20, 1000);
const gridBias = number("bias_v", "Grid bias", "V", -300, -0.1);
const tubeDrive = number("drive_v", "Drive", "V peak", 1, 300);
const gridCurrent = toggle("grid_current", "Grid current");
const mains = number("mains_hz", "Mains frequency", "Hz", 40, 70, true);
const independentRails = (component: PartDefinition) => part(component.id, component.label,
  ...component.fieldDefinitions, { ...toggle("dual_mono", "Independent rails (dual mono)"), optional: true });
const tubeSupply = part("supply", "B+ supply",
  choice("kind", "Rectifier", { regulated: "Regulated", tube_rectifier: "Vacuum tube", silicon_rectifier: "Silicon" }),
  choice("filter", "Supply filter", { capacitor_input: "Capacitor input", choke_input: "Choke input" }), mains,
  number("winding_ohm", "Power transformer winding resistance", "Ω", 0, 1000),
  number("reservoir_uf", "Reservoir capacitance", "µF", 1, 10000),
  number("choke_h", "Choke inductance", "H", 0.1, 100),
  number("choke_ohm", "Choke resistance", "Ω", 0, 2000),
  number("filter_uf", "Filter capacitance", "µF", 1, 10000),
);

export const ppSupplyParts = [
  part("mains_transformer", "Mains transformer", mains,
    number("secondary_v_rms", "Secondary voltage per half", "V RMS", 120, 450),
    number("winding_ohm", "Winding resistance per half", "Ω", 1, 500)),
  part("rectifier", "Full-wave rectifier", choice("rectifier", "Rectifier", { silicon: "Silicon", tube: "Vacuum tube" })),
  part("reservoir", "Reservoir capacitor", number("reservoir_uf", "Reservoir capacitance", "µF", 1, 1000)),
  part("choke", "Filter choke",
    number("choke_h", "Inductance", "H", 0.5, 30),
    number("choke_ohm", "Winding resistance", "Ω", 1, 500)),
  part("filter", "Filter capacitor", number("filter_uf", "Filter capacitance", "µF", 1, 1000)),
] as const;
export function newPpSupply(): PpSupply {
  const model = referenceCircuitDevice("pp_pentode").circuit.model as PpPentodeCircuit;
  const { mains_hz: _mains, ...supply } = model.supply;
  return supply;
}

export function ppSupplyProblem(supply: Partial<PpSupply>): string | undefined {
  const values = splitPpSupply(supply);
  const invalid = ppSupplyParts.find((part) => !validPart(values[part.id], part));
  if (invalid) return `Check the ${invalid.label.toLowerCase()} settings.`;
  if (supply.rectifier === "tube" && (supply.reservoir_uf ?? 0) > 40) return "A vacuum tube rectifier needs a reservoir capacitor of 40 µF or less.";
}

const ppTransformer = part("transformer", "Ungapped output transformer",
  number("primary_ohm", "Plate-to-plate impedance", "Ω", 1000, 10000),
  number("nominal_ohm", "Nominal tap", "Ω", 4, 16),
  number("left_winding_ohm", "Left primary winding resistance", "Ω", 1, 200),
  number("right_winding_ohm", "Right primary winding resistance", "Ω", 1, 200),
  number("secondary_ohm", "Secondary winding resistance", "Ω", 0.01, 2),
  number("primary_h", "Primary inductance", "H", 10, 200),
  number("leakage_mh", "Leakage inductance", "mH", 1, 50),
  number("winding_nf", "Winding capacitance", "nF", 0.05, 2),
  number("saturation_vs", "Saturation flux", "V s", 1, 15),
);

const definitions: Record<CircuitFamily, readonly PartDefinition[]> = {
  se_triode: [
    part("driver", "Driver triode", tubeDrive, tube, plate, gridBias),
    part("driver_load", "Driver plate load",
      choice("kind", "Plate load", { current_source: "Current source", resistor: "Plate resistor" }),
      number("ohm", "Resistance", "Ω", 1000, 1000000, true), number("rail_v", "Rail voltage", "V", 50, 1000, true)),
    part("driver_cathode", "Driver cathode resistor", number("driver_ohm", "Resistance", "Ω", 50, 10000)),
    part("driver_bypass", "Driver cathode bypass capacitor", number("driver_bypass_uf", "Capacitance", "µF", 1, 2200)),
    part("coupling", "Grid coupling network",
      choice("coupling", "Coupling", { capacitor: "Capacitor", direct: "Direct" }),
      number("cap_uf", "Coupling capacitance", "µF", 0.01, 10), number("leak_kohm", "Grid leak", "kΩ", 10, 1000),
      number("stopper_ohm", "Grid stopper", "Ω", 0, 100000), gridCurrent),
    part("power", "Power triode", tube, plate, gridBias,
      choice("bias", "Stage bias", { fixed: "Fixed bias", cathode: "Cathode bias" })),
    part("power_cathode", "Power cathode resistor", number("power_ohm", "Resistance", "Ω", 50, 10000)),
    part("power_bypass", "Power cathode bypass capacitor", number("power_bypass_uf", "Capacitance", "µF", 1, 2200)),
    part("transformer", "Gapped output transformer",
      number("plate_load_ohm", "Plate load", "Ω", 500, 20000), number("nominal_ohm", "Nominal tap", "Ω", 1, 600),
      number("primary_ohm", "Primary resistance", "Ω", 0, 5000), number("secondary_ohm", "Secondary resistance", "Ω", 0, 10),
      number("primary_h", "Primary inductance", "H", 1, 500), number("gap_share", "Gap share", "", 0.05, 1),
      number("dc_flux", "DC flux", "", 0, 0.8), number("leakage_mh", "Leakage inductance", "mH", 0.1, 500),
      number("winding_nf", "Winding capacitance", "nF", 0.01, 20)),
    independentRails(tubeSupply),
  ],
  pp_triode: [
    part("driver", "High-mu driver triode", tubeDrive),
    part("phase_splitter", "Phase splitter", {
      ...choice("phase_splitter", "Topology", { long_tail: "Long-tailed pair", cathodyne: "Cathodyne" }), optional: true,
    }),
    part("coupling_left", "Left grid coupling network"),
    part("power_left", "Left power triode", number("bias_v", "Fixed grid bias", "V", -120, -20)),
    part("coupling_right", "Right grid coupling network"),
    part("power_right", "Right power triode", number("mismatch_db", "Mismatch", "dB", -3, 3)),
    ppTransformer,
    ...ppSupplyParts,
  ],
  pp_pentode: [
    part("phase_splitter", "Long-tailed phase splitter"),
    part("power_left", "Left power pentode"),
    part("power_right", "Right power pentode"),
    ppTransformer,
    part("feedback", "Global feedback network"),
    ...ppSupplyParts.map(component => component.id === "mains_transformer" ? independentRails(component) : component),
    part("screen_feed", "Screen feed resistor", number("screen_feed_ohm", "Screen feed resistance", "Ω", 100, 10000)),
  ],
  ss_feedback: [
    part("input_coupling", "Input coupling capacitor",
      number("input_cap_uf", "Input capacitance", "µF", 0.1, 100)),
    part("input_bias", "Input bias resistor",
      number("input_bias_ohm", "Input bias resistance", "Ω", 1000, 100000)),
    part("differential", "Differential input pair",
      choice("front_end", "Front end", { reference: "Reference (buffered mirror)", vintage: "Vintage (classic Lin)" }),
      number("input_emitter_ohm", "Emitter degeneration per transistor", "Ω", 10, 1000)),
    part("tail_source", "Tail current source",
      number("tail_ma", "Tail current", "mA", 1, 10)),
    part("vas", "Voltage amplifier"),
    part("vas_source", "Voltage amplifier current source",
      number("vas_ma", "Voltage amplifier current", "mA", 2, 15)),
    part("miller", "Miller compensation capacitor",
      number("miller_pf", "Miller capacitance", "pF", 50, 1000)),
    part("bias", "Vbe multiplier",
      number("bias_top_ohm", "Upper bias resistance", "Ω", 680, 1500),
      number("bias_bottom_ohm", "Lower bias resistance", "Ω", 180, 330),
      number("bias_trim_ohm", "Bias trim", "Ω", 35, 600),
      number("bias_compensation_ohm", "Current compensation resistance", "Ω", 5, 22),
      number("bias_bypass_uf", "Bias bypass capacitance", "µF", 10, 100)),
    part("drivers", "Complementary driver transistors",
      number("driver_base_ohm", "Base stopper resistance", "Ω", 47, 330),
      number("driver_bridge_ohm", "Driver emitter link", "Ω", 100, 470),
      number("driver_speedup_uf", "Switch-off capacitor", "µF", 0.1, 4.7)),
    part("emitters", "Complementary power transistors"),
    part("emitter_resistors", "Output emitter resistors",
      number("emitter_ohm", "Resistance per emitter", "Ω", 0.1, 1)),
    part("feedback", "Global feedback divider",
      number("feedback_ohm", "Upper feedback resistance", "Ω", 5000, 50000),
      number("feedback_ground_ohm", "Lower feedback resistance", "Ω", 220, 2000),
      number("feedback_cap_uf", "Feedback DC blocking capacitance", "µF", 10, 1000)),
    part("zobel", "Output Zobel network",
      number("zobel_ohm", "Zobel resistance", "Ω", 2, 50),
      number("zobel_nf", "Zobel capacitance", "nF", 10, 1000)),
    part("output_coil", "Damped output inductor",
      number("output_coil_uh", "Output inductance", "µH", 0.1, 3),
      number("coil_damping_ohm", "Inductor damping resistance", "Ω", 2, 50)),
    part("mains_transformer", "Center-tapped mains transformer",
      number("secondary_rms_v", "Secondary voltage per half", "V RMS", 8, 40),
      number("mains_hz", "Mains frequency", "Hz", 40, 70),
      number("winding_ohm", "Winding resistance per half", "Ω", 0.02, 5)),
    part("rectifier", "Bridge rectifier",
      number("diode_v", "Forward drop per diode", "V", 0.2, 1.5),
      number("diode_ohm", "Series resistance per diode", "Ω", 0.001, 0.5)),
    part("reservoir", "Split-rail reservoir capacitors",
      number("reservoir_mf", "Reservoir capacitance per rail", "mF", 1, 100)),
  ],
  mosfet_follower: [
    part("jfet", "JFET input", number("drive_v", "Drive", "V peak", 0.1, 50), number("jfet_bv", "Breakdown voltage", "V", 20, 200)),
    part("gate_protection", "Gate protection zener", number("gate_zener_v", "Zener voltage", "V", 5, 25)),
    part("mosfet", "MOSFET output",
      choice("topology", "Output devices", { single_ended: "N-channel with current sink", push_pull: "Complementary N/P pair" }),
      number("iq", "Standing current", "A", 0.1, 10), number("source_ohm", "Source impedance", "Ω", 0.02, 5),
      number("lambda", "Channel-length modulation", "1/V", 0, 0.02), number("mismatch_db", "P-channel mismatch", "dB", 0, 2),
      number("source_resistor_ohm", "Source resistance", "Ω", 0, 1), number("sink_ohm", "Current sink resistance", "Ω", 100, 100000)),
    part("coupling", "Output coupling", choice("output_coupling", "Coupling", { servo: "DC servo", capacitor: "Capacitor" }),
      number("servo_tau", "Servo time constant", "s", 0.1, 10), number("cap_mf", "Coupling capacitance", "mF", 0.1, 100)),
    part("jfet_supply", "Regulated JFET supply"),
    part("supply", "MOSFET dual-rail supply", number("rail", "Rail voltage", "±V", 5, 100), toggle("regulated", "Regulated"), mains,
      number("winding_ohm", "Power transformer winding resistance", "Ω", 0, 10),
      number("reservoir_uf", "Reservoir capacitance", "µF", 100, 100000), number("series_ohm", "Series resistance", "Ω", 0, 10),
      number("filter_uf", "Filter capacitance", "µF", 100, 100000)),
  ],
  line_stage: [
    part("gain", "Gain triode", number("drive_v", "Drive", "V peak", 0.1, 100), tube, gridCurrent),
    part("plate", "Plate load resistor", number("bplus_v", "Plate supply", "V", 50, 1000), number("plate_ohm", "Resistance", "Ω", 1000, 1000000)),
    part("cathode", "Cathode resistor", number("cathode_ohm", "Resistance", "Ω", 10, 100000)),
    part("bypass", "Cathode bypass capacitor", number("bypass_uf", "Capacitance", "µF", 1, 10000)),
    part("follower", "Cathode follower", plate, gridBias),
    part("follower_cathode", "Follower cathode resistor", number("cathode_ohm", "Resistance", "Ω", 100, 20000, true)),
    part("coupling", "Output coupling capacitor", number("coupling_uf", "Capacitance", "µF", 0.01, 10000)),
    tubeSupply,
  ],
};

type SeTubePoint = { plate_v: number; bias_v: number; cathode_ohm: number };
type LineTubePoint = { plate_ohm: number; cathode_ohm: number };

/**
 * The parts after giving `part` another tube: the tube's operating point
 * for its role (the engine's table, `harmonics_tube_points.json`), so the
 * previous tube's bias never cuts the new one off. A SET stage takes the
 * grid bias and its cathode resistor if present. A resistor-loaded driver
 * gets its plate voltage from the load line. A line stage's gain triode
 * takes its plate and cathode resistors.
 */
export function withTube(family: CircuitFamily, parts: CircuitAssembly["parts"], part: string, tube: string): CircuitAssembly["parts"] {
  if (parts[part]?.tube === tube) return parts;
  const next: CircuitAssembly["parts"] = { ...parts, [part]: { ...parts[part], tube } };
  if (family === "se_triode" && (part === "driver" || part === "power")) {
    const point = (tubePoints.se_triode[part] as Record<string, SeTubePoint>)[tube];
    if (!point) return next;
    next[part].bias_v = point.bias_v;
    if (part === "power" || parts.driver_load?.kind === "current_source") next[part].plate_v = point.plate_v;
    const cathode = `${part}_cathode`;
    if (next[cathode]) next[cathode] = { ...next[cathode], [`${part}_ohm`]: point.cathode_ohm };
  } else if (family === "line_stage" && part === "gain") {
    const point = (tubePoints.line_stage as Record<string, LineTubePoint>)[tube];
    if (!point) return next;
    if (next.plate) next.plate = { ...next.plate, plate_ohm: point.plate_ohm };
    if (next.cathode) next.cathode = { ...next.cathode, cathode_ohm: point.cathode_ohm };
  }
  return next;
}

export function circuitParts(family: CircuitFamily): readonly PartDefinition[] {
  return definitions[family];
}

const referenceSystems: Record<CircuitFamily, string> = {
  se_triode: "set_amp",
  pp_triode: "pp_triode_amp",
  pp_pentode: "pp_amp",
  ss_feedback: "class_ab_ss_amp",
  mosfet_follower: "class_a_ss_amp",
  line_stage: "tube_output_stage",
};
type CircuitDevice = Extract<HarmonicsDevice, { kind: "amplifier" }> & {
  circuit: NonNullable<Extract<HarmonicsDevice, { kind: "amplifier" }>["circuit"]> & { model: StockCircuitModel };
};

function catalogCircuit(system: string, family: CircuitFamily): CircuitDevice {
  const device = (systemData as unknown as HarmonicsSystem[]).find(({ id }) => id === system)
    ?.config.devices.find((device): device is CircuitDevice =>
      device.kind === "amplifier" && device.circuit?.model.kind === family);
  if (!device) throw new Error(`Missing ${family} circuit in catalog system ${system}`);
  return device;
}

export function referenceCircuitDevice(family: CircuitFamily, powerOutput = false): CircuitDevice {
  return catalogCircuit(family === "line_stage" && powerOutput ? "tube_otl_headphone" : referenceSystems[family], family);
}

export function defaultCircuitPart(family: CircuitFamily, id: string, powerOutput = false): Record<string, unknown> {
  const reference = circuitPart(referenceCircuitDevice(family, powerOutput).circuit.model, id);
  if (Object.keys(reference).length) return reference;
  if (family === "se_triode" && (id.endsWith("_cathode") || id.endsWith("_bypass"))) {
    return circuitPart(catalogCircuit("set_amp_cathode_bias", family).circuit.model, id);
  }
  if (family === "line_stage") {
    // The optional gain-stage bypass is absent from both catalog line stages.
    if (id === "bypass") return { bypass_uf: 2200 };
    return circuitPart(referenceCircuitDevice(family, true).circuit.model, id);
  }
  return reference;
}

export function optionalCircuitValue(family: CircuitFamily, part: string, field: string): unknown {
  if (field === "mains_hz") return (referenceCircuitDevice("pp_pentode").circuit.model as PpPentodeCircuit).supply.mains_hz;
  if (part === "driver_load") return circuitPart(catalogCircuit("set_amp_cathode_bias", "se_triode").circuit.model, part)[field];
  return defaultCircuitPart(family, part)[field];
}

export const coupledInputFields = [
  number("source_ohm", "Source resistance", "Ω", 0, 1_000_000),
  number("cap_uf", "Coupling capacitance", "µF", 0.01, 10),
] as const;

export const coupledInputCapacitance = [
  { id: "line_caps", label: "Line stage capacitance" },
  { id: "driver_caps", label: "Driver capacitance" },
  { id: "power_caps", label: "Power triode capacitance" },
] as const;

export const electrodeFields = [
  number("grid_plate_pf", "Grid to plate", "pF", 0, 1000),
  number("grid_cathode_pf", "Grid to cathode", "pF", 0, 1000),
  number("plate_cathode_pf", "Plate to cathode", "pF", 0, 1000),
] as const;

export function circuitValue(field: CircuitField, value: unknown): string {
  if (typeof value === "number") return Number.isFinite(value)
    ? [String(Number.isInteger(value) ? value : Number(value.toPrecision(4))).replace("-", "−"), field.unit].filter(Boolean).join(" ")
    : "Invalid";
  return field.options?.find((option) => option.value === value)?.label ??
    (typeof value === "boolean" ? value ? "On" : "Off" : "Default");
}

export function circuitFieldProblem(field: CircuitField, value: unknown): string | undefined {
  if (field.optional && value === undefined) return;
  if (field.options) return field.options.some((option) => option.value === value) ? undefined : `Choose a value for ${field.label.toLowerCase()}.`;
  if (field.min === undefined) return typeof value === "boolean" ? undefined : `Check ${field.label.toLowerCase()}.`;
  if (typeof value !== "number" || !Number.isFinite(value)) return `Enter a number for ${field.label.toLowerCase()}.`;
  if (value < field.min || value > field.max!) {
    return `${field.label} must be between ${circuitValue(field, field.min)} and ${circuitValue(field, field.max)}.`;
  }
}

const topology = topologyData as Record<CircuitFamily, Record<string, readonly CircuitWire[]>>;

/** Connections between the components the solver exposes as independent blocks. */
export function circuitTopology(family: CircuitFamily, parts: CircuitAssembly["parts"] = {}): Topology {
  const variants = topology[family];
  let variant = "base";
  if (family === "se_triode" && ["driver_cathode", "driver_bypass", "power_cathode", "power_bypass"].some((id) => Object.hasOwn(parts, id))) {
    variant = "cathode";
  } else if (family === "line_stage") {
    variant = ["follower", "bypass"].filter((id) => Object.hasOwn(parts, id)).join("_") || "base";
  } else if (family === "mosfet_follower" && parts.coupling?.output_coupling === "capacitor") {
    variant = "capacitor";
  }
  const wires = variants[variant];
  const connected = new Set(wires.flatMap(({ from, to }) => [from, to]));
  return { parts: circuitParts(family).filter(({ id }) => connected.has(id)), wires };
}

type SolverParts = {
  se_triode: {
    driver: TriodeStage & Pick<SeTriodeCircuit, "drive_v">;
    driver_load: DriverLoad;
    coupling: GridNetwork;
    power: TriodeStage & Pick<SeTriodeCircuit, "bias">;
    transformer: SeTransformer;
    supply: CircuitSupply & Pick<SeTriodeCircuit, "dual_mono">;
  };
  pp_triode: {
    driver: Pick<PpTriodeCircuit, "drive_v">;
    power_right: Pick<PpTriodeCircuit, "mismatch_db">;
    power_left: Pick<PpTriodeCircuit, "bias_v">;
    transformer: PpTransformer;
  };
  pp_pentode: {
    transformer: PpTransformer;
    screen_feed: Pick<PpPentodeCircuit, "screen_feed_ohm">;
  };
  ss_feedback: {
    input_coupling: Pick<FeedbackAmpCircuit, "input_cap_uf">;
    input_bias: Pick<FeedbackAmpCircuit, "input_bias_ohm">;
    differential: Pick<FeedbackAmpCircuit, "front_end" | "input_emitter_ohm">;
    tail_source: Pick<FeedbackAmpCircuit, "tail_ma">;
    vas_source: Pick<FeedbackAmpCircuit, "vas_ma">;
    miller: Pick<FeedbackAmpCircuit, "miller_pf">;
    bias: Pick<FeedbackAmpCircuit, "bias_top_ohm" | "bias_bottom_ohm" | "bias_trim_ohm" | "bias_compensation_ohm" | "bias_bypass_uf">;
    drivers: Pick<FeedbackAmpCircuit, "driver_base_ohm" | "driver_bridge_ohm" | "driver_speedup_uf">;
    emitter_resistors: Pick<FeedbackAmpCircuit, "emitter_ohm">;
    feedback: Pick<FeedbackAmpCircuit, "feedback_ohm" | "feedback_ground_ohm" | "feedback_cap_uf">;
    zobel: Pick<FeedbackAmpCircuit, "zobel_ohm" | "zobel_nf">;
    output_coil: Pick<FeedbackAmpCircuit, "output_coil_uh" | "coil_damping_ohm">;
    mains_transformer: Pick<FeedbackAmpSupply, "secondary_rms_v" | "mains_hz" | "winding_ohm">;
    rectifier: Pick<FeedbackAmpSupply, "diode_v" | "diode_ohm">;
    reservoir: Pick<FeedbackAmpSupply, "reservoir_mf">;
  };
  mosfet_follower: {
    jfet: Pick<MosfetFollowerCircuit, "drive_v" | "jfet_bv">;
    gate_protection: Pick<MosfetFollowerCircuit, "gate_zener_v">;
    mosfet: Omit<MosfetFollowerCircuit, "drive_v" | "jfet_bv" | "gate_zener_v" | "output_coupling" | "servo_tau" | "cap_mf" | "rail" | "supply">;
    coupling: Pick<MosfetFollowerCircuit, "output_coupling" | "servo_tau" | "cap_mf">;
    supply: FollowerSupply & Pick<MosfetFollowerCircuit, "rail">;
  };
  line_stage: {
    gain: Pick<LineStageCircuit, "drive_v" | "tube" | "grid_current">;
    plate: Pick<LineStageCircuit, "bplus_v" | "plate_ohm">;
    cathode: Pick<LineStageCircuit, "cathode_ohm">;
    bypass?: Pick<LineStageCircuit, "bypass_uf">;
    follower?: Omit<CathodeFollower, "cathode_ohm">;
    follower_cathode?: Pick<CathodeFollower, "cathode_ohm">;
    coupling: Pick<LineStageCircuit, "coupling_uf">;
    supply: CircuitSupply;
  };
};

function splitPpSupply(supply: Partial<PpSupply>, dualMono?: boolean): CircuitAssembly["parts"] {
  return Object.fromEntries(ppSupplyParts.map(({ id, fields }) => [
    id, {
      ...Object.fromEntries(Object.entries(supply).filter(([field]) => fields.includes(field))),
      ...(id === "mains_transformer" && dualMono !== undefined ? { dual_mono: dualMono } : {}),
    },
  ]));
}

function assemblePpSupply(parts: CircuitAssembly["parts"]): PpSupply {
  const { mains_transformer: { dual_mono: _dualMono, ...mains_transformer }, rectifier, reservoir, choke, filter } = parts;
  return { ...mains_transformer, ...rectifier, ...reservoir, ...choke, ...filter } as PpSupply;
}

function solverParts(model: StockCircuitModel): CircuitAssembly["parts"] {
  switch (model.kind) {
    case "se_triode": return {
      driver: { ...model.driver, drive_v: model.drive_v }, driver_load: { ...model.driver_load },
      coupling: { ...model.grid }, power: { ...model.power, bias: model.bias },
      transformer: { ...model.transformer }, supply: { ...model.supply, dual_mono: model.dual_mono ?? false },
      ...(model.cathode ? {
        driver_cathode: { driver_ohm: model.cathode.driver_ohm },
        driver_bypass: { driver_bypass_uf: model.cathode.driver_bypass_uf },
        power_cathode: { power_ohm: model.cathode.power_ohm },
        power_bypass: { power_bypass_uf: model.cathode.power_bypass_uf },
      } : {}),
    } satisfies SolverParts["se_triode"];
    case "pp_triode": return {
      driver: { drive_v: model.drive_v }, phase_splitter: { phase_splitter: model.phase_splitter ?? "long_tail" },
      coupling_left: {}, power_left: { bias_v: model.bias_v }, coupling_right: {},
      power_right: { mismatch_db: model.mismatch_db }, transformer: { ...model.transformer }, ...splitPpSupply(model.supply),
    };
    case "pp_pentode": return {
      phase_splitter: {}, power_left: {}, power_right: {}, transformer: { ...model.transformer }, feedback: {},
      ...splitPpSupply(model.supply, model.dual_mono ?? false), screen_feed: { screen_feed_ohm: model.screen_feed_ohm },
    };
    case "ss_feedback": return {
      input_coupling: { input_cap_uf: model.input_cap_uf },
      input_bias: { input_bias_ohm: model.input_bias_ohm },
      differential: { front_end: model.front_end ?? "reference", input_emitter_ohm: model.input_emitter_ohm },
      tail_source: { tail_ma: model.tail_ma },
      vas: {},
      vas_source: { vas_ma: model.vas_ma },
      miller: { miller_pf: model.miller_pf },
      bias: { bias_top_ohm: model.bias_top_ohm, bias_bottom_ohm: model.bias_bottom_ohm, bias_trim_ohm: model.bias_trim_ohm, bias_compensation_ohm: model.bias_compensation_ohm, bias_bypass_uf: model.bias_bypass_uf },
      drivers: { driver_base_ohm: model.driver_base_ohm, driver_bridge_ohm: model.driver_bridge_ohm, driver_speedup_uf: model.driver_speedup_uf },
      emitters: {},
      emitter_resistors: { emitter_ohm: model.emitter_ohm },
      feedback: { feedback_ohm: model.feedback_ohm, feedback_ground_ohm: model.feedback_ground_ohm, feedback_cap_uf: model.feedback_cap_uf },
      zobel: { zobel_ohm: model.zobel_ohm, zobel_nf: model.zobel_nf },
      output_coil: { output_coil_uh: model.output_coil_uh, coil_damping_ohm: model.coil_damping_ohm },
      mains_transformer: { secondary_rms_v: model.supply.secondary_rms_v, mains_hz: model.supply.mains_hz, winding_ohm: model.supply.winding_ohm },
      rectifier: { diode_v: model.supply.diode_v, diode_ohm: model.supply.diode_ohm },
      reservoir: { reservoir_mf: model.supply.reservoir_mf },
    } satisfies SolverParts["ss_feedback"] & Record<string, Record<string, unknown>>;
    case "mosfet_follower": {
      const { kind: _kind, drive_v, jfet_bv, gate_zener_v, output_coupling, servo_tau, cap_mf, rail, supply, ...mosfet } = model;
      return { jfet: { drive_v, jfet_bv }, gate_protection: { gate_zener_v }, mosfet,
        coupling: { output_coupling, servo_tau, cap_mf }, supply: { ...supply, rail }, jfet_supply: {},
      } satisfies SolverParts["mosfet_follower"] & Record<string, Record<string, unknown>>;
    }
    case "line_stage": return {
      gain: { drive_v: model.drive_v, tube: model.tube, grid_current: model.grid_current },
      plate: { bplus_v: model.bplus_v, plate_ohm: model.plate_ohm }, cathode: { cathode_ohm: model.cathode_ohm },
      ...(model.bypass_uf === undefined ? {} : { bypass: { bypass_uf: model.bypass_uf } }),
      ...(model.follower === undefined ? {} : {
        follower: { plate_v: model.follower.plate_v, bias_v: model.follower.bias_v },
        follower_cathode: model.follower.cathode_ohm === undefined ? {} : { cathode_ohm: model.follower.cathode_ohm },
      }),
      coupling: { coupling_uf: model.coupling_uf }, supply: { ...model.supply },
    } satisfies SolverParts["line_stage"];
  }
}

export function circuitPart(model: StockCircuitModel, id: string): Record<string, unknown> {
  const parts = solverParts(model);
  return Object.hasOwn(parts, id) ? parts[id] : {};
}

export function splitCircuit(model: StockCircuitModel): CircuitAssembly {
  const parts = solverParts(model);
  return { family: model.kind, parts, wires: circuitTopology(model.kind, parts).wires.map((wire) => ({ ...wire })),
    ...(model.kind === "line_stage" ? { lineLoad: model.load } : {}) };
}

function validPart(values: Record<string, unknown>, definition: PartDefinition): boolean {
  if (typeof values !== "object" || values === null || Array.isArray(values)) return false;
  return Object.keys(values).every((id) => definition.fields.includes(id)) &&
    definition.fieldDefinitions.every((field) => !circuitFieldProblem(field, values[field.id]));
}

function wireKey({ from, to, kind }: CircuitWire): string {
  return JSON.stringify([from, to, kind]);
}

/** Compile only a complete, explicitly connected instance of a supported solver model. */
export function assembleCircuit({ family, parts, wires, lineLoad = DEFAULT_CIRCUIT_LINE_LOAD }: CircuitAssembly): StockCircuitModel | undefined {
  if (!Object.hasOwn(topology, family)) return;
  const expected = circuitTopology(family, parts);
  if (Object.keys(parts).length !== expected.parts.length || expected.parts.some((part) => !validPart(parts[part.id], part))) return;
  const connected = new Set(wires.map(wireKey));
  if (wires.length !== expected.wires.length || expected.wires.some((wire) => !connected.has(wireKey(wire)))) return;

  // The topology definitions above establish the shape of each solver's parts.
  switch (family) {
    case "se_triode": {
      const { driver, driver_load, coupling: grid, power, transformer, supply: { dual_mono, ...supply } } = parts as SolverParts["se_triode"];
      const { drive_v, ...driverTube } = driver;
      const { bias, ...powerTube } = power;
      if (transformer.primary_ohm > transformer.plate_load_ohm / 2) return;
      let driverLoad: DriverLoad = { kind: "current_source" };
      if (driver_load.kind === "resistor") {
        if (driver_load.ohm === undefined || driver_load.rail_v === undefined) return;
        driverLoad = { kind: "resistor", ohm: driver_load.ohm, rail_v: driver_load.rail_v };
      }
      const { driver_cathode, driver_bypass, power_cathode, power_bypass } = parts;
      if (driver_cathode && bias !== "cathode") return;
      const cathode = driver_cathode
        ? { ...driver_cathode, ...driver_bypass, ...power_cathode, ...power_bypass } as NonNullable<SeTriodeCircuit["cathode"]>
        : undefined;
      return { kind: family, drive_v, driver: driverTube, driver_load: driverLoad, grid: { ...grid },
        power: powerTube, bias, transformer: { ...transformer }, supply, ...(dual_mono ? { dual_mono } : {}), ...(cathode ? { cathode } : {}) };
    }
    case "pp_triode": {
      const { driver, power_left, power_right, transformer } = parts as SolverParts["pp_triode"];
      const supply = assemblePpSupply(parts);
      if (ppSupplyProblem(supply)) return;
      return { kind: family, ...driver, ...power_left, ...power_right, transformer, supply,
        ...(parts.phase_splitter.phase_splitter === "cathodyne" ? { phase_splitter: "cathodyne" } : {}) };
    }
    case "pp_pentode": {
      const { transformer, screen_feed } = parts as SolverParts["pp_pentode"];
      const supply = assemblePpSupply(parts);
      if (ppSupplyProblem(supply)) return;
      return { kind: family, transformer, supply, ...screen_feed,
        ...(parts.mains_transformer.dual_mono ? { dual_mono: true } : {}) };
    }
    case "ss_feedback": {
      const { input_coupling, input_bias, differential, tail_source, vas_source, miller, bias, drivers, emitter_resistors, feedback, zobel, output_coil, mains_transformer, rectifier, reservoir } = parts as SolverParts["ss_feedback"];
      return { kind: family, ...input_coupling, ...input_bias, ...differential, ...tail_source, ...vas_source, ...miller, ...bias, ...drivers, ...emitter_resistors, ...feedback, ...zobel, ...output_coil,
        supply: { ...mains_transformer, ...rectifier, ...reservoir } };
    }
    case "mosfet_follower": {
      const { jfet, gate_protection, mosfet, coupling, supply: { rail, ...supply } } = parts as SolverParts["mosfet_follower"];
      return { kind: family, ...jfet, ...gate_protection, ...mosfet, ...coupling, rail, supply };
    }
    case "line_stage": {
      const { gain, plate, cathode, bypass, follower, follower_cathode, coupling, supply } = parts as SolverParts["line_stage"];
      if (lineLoad.kind === "output_stage" && !follower) return;
      return { kind: family, ...gain, ...plate, ...cathode, ...bypass, ...(follower && follower_cathode ? { follower: { ...follower, ...follower_cathode } } : {}),
        ...coupling, load: lineLoad, supply: { ...supply } };
    }
  }
}
