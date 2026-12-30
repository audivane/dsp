import { describe, expect, it } from "vitest";
import { MOCK_CIRCUIT_PRESETS, MOCK_HARMONICS_SYSTEMS } from "../../api/mock/mockHarmonics";
import {
  assembleCircuit, circuitFamilies, circuitPart, circuitTopology, defaultCircuitPart, optionalCircuitValue, referenceCircuitDevice, splitCircuit, withTube, type CircuitAssembly,
  type StockCircuitModel as CircuitModel,
} from "./harmonicsCircuitAssembly";

const stock = ({ id, model }: { id: string; model: CircuitModel | { kind: "custom" } }) =>
  model.kind === "custom" ? [] : [{ id, model }];

const models = [
  ...MOCK_CIRCUIT_PRESETS.filter(({ circuit }) => circuit.model.kind === "se_triode" || circuit.model.kind === "mosfet_follower")
    .flatMap(({ id, circuit }) => stock({ id, model: circuit.model })),
  ...MOCK_HARMONICS_SYSTEMS.flatMap(({ id, config }) => config.devices.flatMap((device) =>
    device.kind === "amplifier" && device.circuit ? stock({ id: `${id}:${device.id}`, model: device.circuit.model }) : [])),
];

// One row per real topology: the triode supplies, the MOSFET variants,
// and one of each power and output circuit.
const representatives = new Set([
  "se_triode_reference", "se_triode_choke_input", "se_triode_cathode_bias_resistor",
  "mosfet_class_a_se", "mosfet_class_a_unregulated", "mosfet_class_a_pp",
  "class_ab_ss_amp:power", "vintage_class_ab_ss_amp:power", "pp_amp_tube_rectifier:power", "pp_triode_amp_mismatched:power",
  "tube_output_stage:line_stage", "tube_otl_headphone:headphone",
  "set_amp_rectified_dual_mono:power", "pp_amp_dual_mono:power", "pp_triode_amp_cathodyne:power",
  "tube_pre_vintage_ss_power:preamp", "tube_pre_vintage_ss_power:power",
]);

function example(family: CircuitModel["kind"]): CircuitAssembly {
  return splitCircuit(models.find(({ model }) => model.kind === family)!.model);
}

describe("circuit assembly", () => {
  it.each([
    ["se_triode_tube_clc_dual_mono", { kind: "se_triode", dual_mono: true }],
    ["pp_triode_cathodyne", { kind: "pp_triode", phase_splitter: "cathodyne" }],
    ["pp_pentode_silicon_dual_mono", { kind: "pp_pentode", dual_mono: true }],
  ] as const)("round trips the %s circuit preset", (id, topology) => {
    const model = MOCK_CIRCUIT_PRESETS.find(preset => preset.id === id)?.circuit.model;
    expect(model).toMatchObject(topology);
    if (!model || model.kind === "custom") throw new Error(`Missing stock circuit preset ${id}`);
    expect(assembleCircuit(splitCircuit(model))).toEqual(model);
  });


  it("selects the cathodyne and restores the implicit long-tailed pair", () => {
    const model = referenceCircuitDevice("pp_triode").circuit.model;
    const assembly = splitCircuit(model);
    const splitter = assembly.parts.phase_splitter;
    expect(splitter.phase_splitter).toBe("long_tail");
    splitter.phase_splitter = "cathodyne";
    const changed = assembleCircuit(assembly)!;
    expect(changed).toEqual({ ...model, phase_splitter: "cathodyne" });
    expect(splitCircuit(changed)).toEqual(assembly);
    splitter.phase_splitter = "unknown";
    expect(assembleCircuit(assembly)).toBeUndefined();
    splitter.phase_splitter = "long_tail";
    expect(assembleCircuit(assembly)).toEqual(model);
    delete splitter.phase_splitter;
    expect(assembleCircuit(assembly)).toEqual(model);
  });

  it.each([
    ["se_triode", "supply"], ["pp_pentode", "mains_transformer"],
  ] as const)("round trips independent %s rails at the model root", (family, part) => {
    const model = referenceCircuitDevice(family).circuit.model;
    const assembly = splitCircuit(model);
    const supply = assembly.parts[part];
    expect(supply.dual_mono).toBe(false);
    supply.dual_mono = true;
    const changed = assembleCircuit(assembly)!;
    expect(changed).toEqual({ ...model, dual_mono: true });
    expect(splitCircuit(changed)).toEqual(assembly);
    supply.dual_mono = "false";
    expect(assembleCircuit(assembly)).toBeUndefined();
    supply.dual_mono = false;
    expect(assembleCircuit(assembly)).toEqual(model);
    delete supply.dual_mono;
    expect(assembleCircuit(assembly)).toEqual(model);
  });

  it.each(models.filter(({ id }) => representatives.has(id)))("loads and manually builds $id with the same solver settings", ({ model }) => {
    const preset = splitCircuit(model);
    expect(assembleCircuit(preset)).toEqual(model);

    const manual: CircuitAssembly = { family: model.kind, parts: {}, wires: [], ...(preset.lineLoad ? { lineLoad: preset.lineLoad } : {}) };
    const topology = circuitTopology(model.kind, preset.parts);
    for (const { id } of topology.parts) {
      const values = circuitPart(model, id);
      manual.parts[id] = defaultCircuitPart(model.kind, id);
      for (const key of Object.keys(manual.parts[id])) {
        if (!Object.hasOwn(values, key)) delete manual.parts[id][key];
      }
      Object.assign(manual.parts[id], values);
      expect(assembleCircuit(manual)).toBeUndefined();
    }
    for (const wire of topology.wires.slice(0, -1)) {
      manual.wires.push(wire);
      expect(assembleCircuit(manual)).toBeUndefined();
    }
    manual.wires.push(topology.wires.at(-1)!);
    expect(manual).toEqual(preset);
    expect(assembleCircuit(manual)).toEqual(model);
  });

  it.each(circuitFamilies)("builds $label from independent default parts", ({ id }) => {
    const topology = circuitTopology(id);
    const parts = Object.fromEntries(topology.parts.map((part) => [part.id, defaultCircuitPart(id, part.id)]));
    expect(assembleCircuit({ family: id, parts, wires: [...topology.wires] })).toEqual(referenceCircuitDevice(id).circuit.model);
  });

  it("gives a swapped tube its operating point", () => {
    const set = MOCK_HARMONICS_SYSTEMS.find(({ id }) => id === "set_amp_cathode_bias")!;
    const device = set.config.devices.find((d) => d.kind === "amplifier" && d.circuit)!;
    const assembly = splitCircuit((device as { circuit: { model: CircuitModel } }).circuit.model);
    const parts = withTube("se_triode", assembly.parts, "power", "high_mu");
    expect(parts.power).toMatchObject({ tube: "high_mu", plate_v: 300, bias_v: -2.2 });
    expect(parts.power_cathode).toEqual({ power_ohm: 1360 });
    expect(parts.driver).toEqual(assembly.parts.driver);
    const model = assembleCircuit({ ...assembly, parts });
    expect(model).toMatchObject({ power: { tube: "high_mu", plate_v: 300, bias_v: -2.2 }, cathode: { power_ohm: 1360 } });
    expect(withTube("se_triode", assembly.parts, "driver", "high_mu")).toEqual({
      ...assembly.parts,
      driver: { ...assembly.parts.driver, tube: "high_mu", bias_v: -1.5 },
      driver_cathode: { driver_ohm: 1740 },
    });
    const line = example("line_stage");
    const swapped = withTube("line_stage", line.parts, "gain", "high_mu");
    expect([swapped.gain.tube, swapped.plate.plate_ohm, swapped.cathode.cathode_ohm]).toEqual(["high_mu", 100_000, 1500]);
  });

  it.each([
    ["driver", "high_mu", 200, -1.5],
    ["power", "medium_mu", 300, -13],
    ["power", "high_mu", 300, -2.2],
  ])("retunes the stock fixed-bias %s for %s", (part, tube, plate_v, bias_v) => {
    const assembly = splitCircuit(referenceCircuitDevice("se_triode").circuit.model);
    assembly.parts.coupling.stopper_ohm = 2200;
    assembly.parts.driver.drive_v = 31;
    const parts = withTube("se_triode", assembly.parts, part, tube);
    expect(parts[part]).toEqual({ ...assembly.parts[part], tube, plate_v, bias_v });
    expect(parts).toEqual({ ...assembly.parts, [part]: parts[part] });
    expect(assembleCircuit({ ...assembly, parts })).toMatchObject({ [part]: { tube, plate_v, bias_v } });
  });

  it("assembles the high-mu power swap with the editor's default driver resistor and rail", () => {
    const assembly = splitCircuit(referenceCircuitDevice("se_triode").circuit.model);
    assembly.parts.driver_load = {
      kind: "resistor",
      ohm: optionalCircuitValue("se_triode", "driver_load", "ohm"),
      rail_v: optionalCircuitValue("se_triode", "driver_load", "rail_v"),
    };
    const parts = withTube("se_triode", assembly.parts, "power", "high_mu");
    expect(assembleCircuit({ ...assembly, parts })).toMatchObject({
      driver_load: { kind: "resistor", ohm: 22_000, rail_v: 300 },
      grid: { coupling: "capacitor" },
      power: { tube: "high_mu", plate_v: 300, bias_v: -2.2 },
    });
  });

  it("rejects missing parts, reversed connections, duplicate edges, and signals used as power", () => {
    const assembly = example("se_triode");
    const { transformer: _transformer, ...parts } = assembly.parts;
    expect(assembleCircuit({ ...assembly, parts })).toBeUndefined();
    const [first, second, ...rest] = assembly.wires;
    expect(assembleCircuit({ ...assembly, wires: [second, ...rest] })).toBeUndefined();
    expect(assembleCircuit({ ...assembly, wires: [{ ...first, from: first.to, to: first.from }, second, ...rest] })).toBeUndefined();
    expect(assembleCircuit({ ...assembly, wires: [second, second, ...rest] })).toBeUndefined();
    expect(assembleCircuit({ ...assembly, wires: [{ ...first, kind: "supply" }, second, ...rest] })).toBeUndefined();
    expect(assembleCircuit({ ...assembly, wires: [...assembly.wires].reverse() })).toEqual(assembleCircuit(assembly));
  });

  it("rejects out-of-range, missing, and incompatible component settings", () => {
    const assembly = example("se_triode");
    assembly.parts.driver.plate_v = NaN;
    expect(assembleCircuit(assembly)).toBeUndefined();
    assembly.parts.driver.plate_v = 200;
    assembly.parts.driver_load.kind = "resistor";
    expect(assembleCircuit(assembly)).toBeUndefined();
    assembly.parts.driver_load.ohm = 100000;
    assembly.parts.driver_load.rail_v = 350;
    expect(assembleCircuit(assembly)).toMatchObject({ driver_load: { kind: "resistor", ohm: 100000, rail_v: 350 } });
    assembly.parts.transformer.primary_ohm = 2100;
    expect(assembleCircuit(assembly)).toBeUndefined();
  });
});
