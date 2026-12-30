import { describe, expect, it } from "vitest";
import type { HarmonicsConfig, HarmonicsLayer } from "../../api/types";
import { MOCK_HARMONICS_SYSTEMS } from "../../api/mock/mockHarmonics";
import { configFromSystem, defaultHarmonics, loadsOf, stageModified, stageSystem } from "../effects";
import {
  blankHarmonics, blankPath, configFromPath, coupledIndex, freshId, knobIndex, movePathDevice, newAmplifier,
  newLoadBox, pathFromConfig, playingInputGainDb, renamePathDevice, replacePathDevice, restoreDevice, terminalLoad,
  wiringProblem, type Amplifier,
} from "./harmonicsDevices";

const line = () => pathFromConfig(defaultHarmonics())!.devices[0];
const power = () => ({ ...newAmplifier("speaker"), approximation: { layers: [], output_network: { nominal_ohm: 8 } } });
const pairedPath = () => {
  const system = MOCK_HARMONICS_SYSTEMS.find(({ id }) => id === "tube_preamps_class_a")!;
  const path = pathFromConfig(system.config)!;
  const [first, second, power] = path.devices as Amplifier[];
  // The stock resistor and receiver sensitivity each separate the last pair.
  return { ...path, devices: [first, second, { ...power, incomingOhm: undefined, input_gain_db: 0, trim_db: 0 }] };
};

describe("Harmonics graph editor", () => {
  it("traverses edges even when the device array is shuffled", () => {
    const config = configFromPath({ ...blankPath(true), devices: [line(), power(), newLoadBox()] });
    const shuffled = { ...config, devices: [...config.devices].reverse(), edges: [...config.edges].reverse() };
    expect(pathFromConfig(shuffled)).toEqual(pathFromConfig(config));
    const path = pathFromConfig(shuffled)!;
    expect(configFromPath(path, shuffled)).toEqual(config);
    expect(pathFromConfig({ ...config, edges: config.edges.slice(1) })).toBeUndefined();
  });

  it("validates jacks", () => {
    expect(wiringProblem([line(), power()])).toBeUndefined();
    expect(wiringProblem([power(), line()])).toMatch(/load box/);
    expect(wiringProblem([line(), newLoadBox()])).toMatch(/speaker or headphone output/);
    expect(wiringProblem([power(), newLoadBox(), line()])).toBeUndefined();
    expect(terminalLoad([power()], blankPath(true).termination).kind).toBe("speaker");
  });

  it("takes a custom circuit's level from its output jack", () => {
    const custom: Amplifier = {
      ...newAmplifier("line"),
      active_model: "circuit",
      circuit: {
        model: {
          kind: "custom", version: 1, nodes: ["in", "out"],
          ports: { input: { node: "in" }, output: { node: "out" } },
          parts: [{ kind: "resistor", id: "r1", pins: { a: "in", b: "out" }, ohm: 1000 }],
        },
      },
    };
    expect(custom.output.level).toBe("line");
    expect(wiringProblem([custom, power()])).toBeUndefined();
  });

  it("keeps the volume position, protection and gain across a device edit", () => {
    const base = configFromPath({ ...blankPath(true), devices: [{ ...line(), id: "pre" }, power(), newLoadBox()] });
    const config = { ...base, volume_position: { kind: "device" as const, device: "pre" }, amp_gain: "plus3" as const, amp_protection: "limiter" as const };
    const path = pathFromConfig(config)!;
    const edited = configFromPath({ ...path, dc_block: false }, config);
    expect(edited.volume_position).toEqual({ kind: "device", device: "pre" });
    expect(edited.amp_gain).toBe("plus3");
    expect(edited.amp_protection).toBe("limiter");
    // The device it named is gone: the volume falls back to digital.
    const removed = configFromPath({ ...path, devices: path.devices.slice(1) }, config);
    expect(removed.volume_position).toBeUndefined();
    const after = configFromPath(path, { ...config, volume_position: { kind: "after_harmonics" } });
    expect(after.volume_position).toEqual({ kind: "after_harmonics" });
  });

  it("keeps the volume position on a device that is renamed", () => {
    const base = configFromPath({ ...blankPath(true), devices: [{ ...line(), id: "pre" }, { ...power(), id: "amp" }, newLoadBox()] });
    const config = { ...base, volume_position: { kind: "device" as const, device: "pre" } };
    const renamed = renamePathDevice(config, 0, "line_stage");
    expect(renamed.volume_position).toEqual({ kind: "device", device: "line_stage" });
    expect(renamed.devices.some((d) => d.id === "line_stage")).toBe(true);
    // Another device's rename leaves it alone.
    expect(renamePathDevice(config, 1, "power").volume_position).toEqual({ kind: "device", device: "pre" });
  });

  it("places the knob from the volume position, after the Recording slot", () => {
    const tape = { ...newAmplifier("line"), id: "tape", approximation: { layers: [{ kind: "hysteresis" } as never] } };
    const devices = [tape, { ...line(), id: "pre" }, { ...power(), id: "amp" }];
    expect(knobIndex(devices, undefined)).toBeUndefined();
    expect(knobIndex(devices, { kind: "digital" })).toBeUndefined();
    expect(knobIndex(devices, { kind: "pot" })).toBe(1);
    expect(knobIndex(devices, { kind: "device", device: "amp" })).toBe(2);
    expect(knobIndex(devices, { kind: "device", device: "gone" })).toBeUndefined();
    // No Volume device in a built config: the volume position places it.
    expect(configFromPath({ ...blankPath(true), devices }).devices.map((d) => d.kind))
      .toEqual(["source", "amplifier", "amplifier", "amplifier", "load"]);
  });

  it("allows a recording device only in the Recording slot", () => {
    const tape = { ...newAmplifier("line"), approximation: { layers: [{ kind: "hysteresis" } as never] } };
    expect(wiringProblem([tape, line()])).toBeUndefined();
    expect(wiringProblem([tape, tape, line()])).toBeUndefined();
    expect(wiringProblem([line(), tape])).toMatch(/Recording slot/);
  });

  it("keeps the system catalog graph and identifies changes without selection metadata", () => {
    const config = blankHarmonics(true);
    const system = { id: "example", name: "Example", gear: "", sound: "", config };
    expect(configFromSystem(system)).toEqual({ ...config, system: "example" });
    expect(stageSystem(config, [system])).toEqual(system);
    expect(stageModified({ ...config, dc_block: false }, system)).toBe(true);
    expect(stageModified({ ...config, enabled: false }, system)).toBe(false);
  });

  it("keeps the listener's load across system presets unless the system carries one", () => {
    const set = MOCK_HARMONICS_SYSTEMS.find(({ id }) => id === "set_amp")!;
    const other = MOCK_HARMONICS_SYSTEMS.find(({ id }) => id === "class_ab_ss_amp")!;
    const tape = MOCK_HARMONICS_SYSTEMS.find(({ id }) => id === "tape_mastering")!;
    const loadOf = (c: HarmonicsConfig) => c.devices.find((d) => d.kind === "load")!;
    const mine = structuredClone(set.config);
    loadOf(mine).inputs[0].impedance = { kind: "resistor", ohm: 6 };
    const loaded = configFromSystem(other, true, loadsOf(mine));
    expect(loadOf(loaded).inputs[0].impedance).toEqual({ kind: "resistor", ohm: 6 });
    // The system's calibration (its load input nominal) comes along.
    expect(loadOf(loaded).inputs[0].nominal_peak_v).toBe(loadOf(other.config).inputs[0].nominal_peak_v);
    // The kept load is not a change to the system.
    expect(stageSystem(loaded, [other])).toBe(other);
    expect(configFromSystem({ ...other, carries_load: true }, true, loadsOf(mine))).toEqual(configFromSystem(other, true));
    // A line preset keeps its line load, and the speaker load comes back
    // with the next speaker amp.
    let loads = loadsOf(mine);
    const line = configFromSystem(tape, true, loads);
    expect(line).toEqual(configFromSystem(tape, true));
    loads = loadsOf(line, loads);
    expect(loadOf(configFromSystem(other, true, loads)).inputs[0].impedance).toEqual({ kind: "resistor", ohm: 6 });
  });

  it("names the system a config was loaded from, which is not a change to it", () => {
    const set = MOCK_HARMONICS_SYSTEMS.find(({ id }) => id === "set_amp")!;
    const loaded = configFromSystem(set, true);
    expect(loaded.system).toBe("set_amp");
    expect(stageSystem(loaded, [set])).toBe(set);
    // A config saved before it was named is still that system.
    const { system: _system, ...unnamed } = loaded;
    expect(stageSystem(unnamed, [set])).toBe(set);
  });

  // A passive path, a rectified amp, and a graph with a volume edge and
  // several device kinds.
  const paths = new Set(["tape_mastering", "set_amp_rectified", "tube_preamps_class_a"]);
  it.each(MOCK_HARMONICS_SYSTEMS.filter(({ id }) => paths.has(id)))("round-trips the $id catalog path", ({ config }) => {
    const path = pathFromConfig(config);
    expect(path).toBeDefined();
    expect(wiringProblem(path!.devices, knobIndex(path!.devices, config.volume_position))).toBeUndefined();
    expect(configFromPath(path!, config)).toEqual(config);
  });

  it.each([[3, 0], [0, -3], [3, -3], [13.41, 0]])("splits mixed-rate pairs at %s dB drive and %s dB trim", (input_gain_db, trim_db) => {
    const [first, line, power] = pairedPath().devices;
    const receiver = { ...power, input_gain_db, trim_db, circuit: { ...power.circuit!, solver_rate: "high" as const } };
    expect(coupledIndex([first, line, receiver], 2, undefined)).toBe(-1);
    expect(wiringProblem([first, line, receiver])).toBeUndefined();
    expect(wiringProblem([first, line, { ...receiver, input_gain_db: 0, trim_db: 0 }])).toMatch(/same solver rate/);
  });

  it("checks the new circuit pair when a preamp moves", () => {
    const [first, second, power] = pairedPath().devices;
    const differentRate = { ...first, circuit: { ...first.circuit!, solver_rate: "high" as const } };
    const devices = [differentRate, second, power];
    expect(coupledIndex(devices, 1, undefined)).toBe(2);
    expect(wiringProblem(devices)).toBeUndefined();

    const moved = movePathDevice(devices, 0, 1);
    expect(devices).toEqual([differentRate, second, power]);
    expect(moved).toEqual([second, differentRate, power]);
    expect(wiringProblem(moved)).toMatch(/same solver rate/);
    const position = { kind: "device" as const, device: power.id! };
    expect(wiringProblem(moved, knobIndex(moved, position))).toBeUndefined();
  });

  it.each(["high", undefined] as const)("restores stock parts with the coupled partner's rate (%s)", (rate) => {
    const path = pairedPath();
    const [first, stock, power] = path.devices;
    const original = { ...stock, circuit: { ...stock.circuit!, solver_rate: "low" as const } };
    const edited = { ...stock, id: "renamed", incomingOhm: 120, trim_db: -3, circuit: { ...stock.circuit!, solver_rate: rate } };
    path.devices = [first, edited, { ...power, circuit: { ...power.circuit!, solver_rate: rate } }];

    const restored = restoreDevice(path, 1, original, undefined) as Amplifier;
    expect(restored).toMatchObject({ id: edited.id, incomingOhm: edited.incomingOhm });
    expect(restored.trim_db).toBe(original.trim_db);
    expect(restored.circuit?.model).toEqual(original.circuit.model);
    expect(restored.circuit?.solver_rate).toBe(rate);
    expect(wiringProblem(replacePathDevice(path.devices, 1, restored))).toBeUndefined();
    expect(path.devices[1]).toBe(edited);
    if (rate === undefined) expect(restored.circuit).not.toHaveProperty("solver_rate");

    const isolated = restoreDevice(path, 1, original, { kind: "device", device: power.id! }) as Amplifier;
    expect(isolated.circuit?.solver_rate).toBe("low");
  });

  it("assigns the first unused path device ID", () => {
    const devices = [{ ...line(), id: "device-3" }, { ...line(), id: "device-1" }, line()];
    expect(freshId(devices)).toBe("device-2");
  });

  it("keeps separate input gains for the circuit and the approximation", () => {
    const curve = { kind: "chebyshev", amount: 1, drive_db: 0 } as unknown as HarmonicsLayer;
    const amp = {
      ...newAmplifier("line"), input_gain_db: 12,
      approximation: { layers: [curve], input_gain_db: 6.02 },
    };
    expect(playingInputGainDb(amp)).toBe(6.02);
    expect(playingInputGainDb({ ...amp, active_model: "circuit" })).toBe(12);
  });
});
