import { customDemand } from "./customDemand";
import { configFromPath } from "./harmonicsDevices";
import { describe, expect, it } from "vitest";
import type { CustomCircuit, Status } from "../../api/generated";
import {
  customDevice, customMute, muteReason, settleLiveEdit, customTopology, editedParts, importLoad, pathLoads, withCustomCircuit, withPartValues, type ApplicableDraft,
} from "./customCircuit";
import { blankPath, newAmplifier, newLoadBox, type Amplifier } from "./harmonicsDevices";

const circuit: CustomCircuit = {
  version: 1, nodes: ["in", "out", "g", "k"],
  ports: { input: { node: "in" }, output: { node: "out" } },
  parts: [
    { kind: "resistor", id: "r1", pins: { a: "in", b: "g" }, ohm: 1000 },
    { kind: "triode", id: "t1", pins: { plate: "out", grid: "g", cathode: "k" }, model: "high_mu" },
    { kind: "bjt", id: "q1", pins: { collector: "out", base: "g", emitter: "k" }, model: "small_n" },
    { kind: "mosfet", id: "m1", pins: { drain: "out", gate: "g", source: "k" }, model: "class_a_n" },
  ],
};
const draft: ApplicableDraft = {
  circuit, limits: { nodes: 24, nonlinear_ports: 8, reactives: 8, sources: 8, parts: 64, couplings: 10 }, diagnostics: [],
  input: { level: "line", id: "in", impedance: { kind: "resistor", ohm: 47_000 }, nominal_peak_v: 2 },
  output: { id: "out", level: "speaker", impedance_ohm: 0, nominal_peak_v: 6 },
  gate: { state: "admitted", solver_rate_hz: 192_000, condition: 1, probe_peak_v: 6, output_peak_v: 9, responses: [] },
};

describe("custom circuit edits", () => {
  it("changes values and same-pin models, never wiring or other models", () => {
    const edited = withPartValues(circuit, "r1", { ohm: 2200, farad: 1e-6 });
    expect(edited.parts[0]).toEqual({ kind: "resistor", id: "r1", pins: { a: "in", b: "g" }, ohm: 2200 });
    expect(withPartValues(circuit, "t1", { model: "otl_mu2" }).parts[1]).toMatchObject({ model: "otl_mu2" });
    expect(withPartValues(circuit, "q1", { model: "power_n" }).parts[2]).toMatchObject({ model: "power_n" });
    // A polarity flip or an unknown model changes in the file only.
    expect(withPartValues(circuit, "q1", { model: "small_p" }).parts[2]).toMatchObject({ model: "small_n" });
    expect(withPartValues(circuit, "m1", { model: "class_a_p" }).parts[3]).toMatchObject({ model: "class_a_n" });
    expect(editedParts(edited, circuit)).toEqual(["r1"]);
  });

  it("edits sparse overrides, resets one at a time and preserves the import", () => {
    const imported: CustomCircuit = { ...circuit, parts: [{ kind: "jfet", id: "j1", model: "jfet_n",
      pins: { drain: "out", gate: "g", source: "k" }, overrides: { vp: 1.5 } }] };
    const tuned = withPartValues(imported, "j1", { model: "j113_v1", overrides: { idss: 0.016, bf: 100, vp: 9 } });
    expect(tuned.parts[0]).toMatchObject({ model: "j113_v1", overrides: { vp: 1.5, idss: 0.016 } });
    expect(customTopology(tuned)).toBe(customTopology(imported));
    expect(editedParts(tuned, imported)).toEqual(["j1"]);
    const reset = withPartValues(tuned, "j1", { model: "jfet_n", overrides: { idss: undefined } });
    expect(reset).toEqual(imported);
    expect(withPartValues(reset, "j1", { overrides: { vp: undefined } }).parts[0]).not.toHaveProperty("overrides");
    expect(withPartValues(circuit, "q1", { overrides: { bf: 200 } }).parts[2]).toMatchObject({ overrides: { bf: 200 } });
    expect(withPartValues(circuit, "m1", { overrides: { lambda: 0 } }).parts[3]).toMatchObject({ overrides: { lambda: 0 } });
  });

  it("keeps the topology through value edits and swaps, not through rewiring", () => {
    const swapped = withPartValues(withPartValues(circuit, "r1", { ohm: 10 }), "t1", { model: "medium_mu" });
    expect(customTopology(swapped)).toBe(customTopology(circuit));
    const rewired = { ...circuit, parts: circuit.parts.map((part) => part.id === "r1" ? { ...part, pins: { a: "in", b: "k" } } : part) } as CustomCircuit;
    expect(customTopology(rewired)).not.toBe(customTopology(circuit));
  });
});

describe("custom circuit devices", () => {
  it("installs the draft's circuit and jacks in Physical mode, at Standard or higher", () => {
    expect(customDevice(draft)).toMatchObject({
      active_model: "circuit", circuit: { model: { kind: "custom", ...circuit } },
      input: { level: "line", id: "in", impedance_ohm: 47_000, nominal_peak_v: 2 }, output: draft.output,
    });
    const old: Amplifier = { ...newAmplifier("line"), id: "pre", preset: "stock", circuit: { model: { kind: "custom", ...circuit }, solver_rate: "low" },
      approximation: { layers: [] } };
    const next = withCustomCircuit(old, draft);
    expect(next).toMatchObject({ id: "pre", active_model: "circuit", circuit: { solver_rate: "standard" }, output: { level: "speaker" } });
    expect(next.approximation).toBeUndefined();
    expect(next.preset).toBeUndefined();
    expect(next.import_revision).toBeTruthy();
    expect(withCustomCircuit(old, draft).import_revision).not.toBe(next.import_revision);
    expect(withCustomCircuit({ ...old, circuit: { ...old.circuit!, solver_rate: "output" } }, draft).circuit?.solver_rate).toBe("standard");
    expect(withCustomCircuit({ ...old, circuit: { ...old.circuit!, solver_rate: "auto" } }, draft).circuit?.solver_rate).toBe("auto");
  });

  it("drops inherited sensitivity while keeping path controls for live and Quick fit imports", () => {
    const controls = { id: "pre", incomingOhm: 1000, trim_db: -4, pot: { ohm: 10_000 } };
    const old: Amplifier = { ...customDevice(draft), ...controls, preset: "stock", input_gain_db: 12 };
    const fit: ApplicableDraft = {
      input: draft.input, output: draft.output, limits: draft.limits, diagnostics: [], gate: { state: "not_run" },
      quick_fit: {
        approximation: { layers: [], input_gain_db: 3 }, load: { kind: "resistor", ohm: 8 },
        elapsed_ms: 1, gain_db: 0, gain_error_db: 0, harmonic_error_dbc: -80, imd_error_dbc: -80, recovery_error_db: 0,
      },
    };
    for (const replacement of [draft, fit]) {
      const next = withCustomCircuit(old, replacement);
      expect(next).toStrictEqual({ ...controls, ...customDevice(replacement), import_revision: expect.any(String) });
      expect(next).not.toHaveProperty("input_gain_db");
    }
  });

  it("imports against the path's load at the deck's level", () => {
    const path = blankPath(true);
    expect(pathLoads(undefined, path)).toEqual({ line: { kind: "resistor", ohm: 100_000 } });
    expect(pathLoads({ ...newAmplifier("line"), incomingOhm: 1000 }, path)).toEqual({ line: { kind: "resistor", ohm: 101_000 } });
    const box = newLoadBox();
    expect(pathLoads(box, path)).toEqual({ speaker: box.load });
    expect(importLoad(".in in 1k 1\n.out out speaker 6\n.end", pathLoads(box, path))).toEqual(box.load);
    expect(importLoad(".in in 1k 1\n.out out line 2\n.end", pathLoads(box, path))).toBeUndefined();
  });

  it("reads a device's shared latch from its lanes", () => {
    const status = { custom_circuit_faults: [
      { device: "amp", channel: 0, muted: true, reason: "other_channel" },
      { device: "amp", channel: 1, muted: true, reason: "runaway" },
      { device: "pre", channel: 0, muted: false },
    ] } as unknown as Status;
    expect(customMute(status, "amp")).toMatchObject({ channel: 1, reason: "runaway" });
    expect(muteReason(customMute(status, "amp")!)).toBe("The circuit ran away.");
    expect(customMute(status, "pre")).toBeUndefined();
    expect(customMute({ custom_circuit_faults: [] } as unknown as Status, "amp")).toBeUndefined();
  });
});

describe("live edits", () => {
  const before = { kind: "custom" as const, ...circuit };
  const sent = { ...before, parts: withPartValues(circuit, "r1", { ohm: 2200 }).parts };
  const view = { sent, since: 4 };
  const edit = (patch: object) => ({ requested: 5, applied: 4, state: "pending", ...patch }) as never;

  it("keeps the sent values while the daemon admits them, then settles", () => {
    // The app's own draft or an older edit state does not settle it.
    expect(settleLiveEdit(view, sent, true, edit({}), "amp", undefined)).toBe(view);
    expect(settleLiveEdit(view, before, false, edit({ requested: 4, state: "applied", applied: 4 }), "amp", undefined)).toBe(view);
    expect(settleLiveEdit(view, before, false, edit({}), "amp", undefined)).toBe(view);
    expect(settleLiveEdit(view, before, false, edit({ state: "superseded" }), "amp", undefined)).toBe(view);
    expect(settleLiveEdit(view, before, false, edit({ state: "applied", applied: 5 }), "amp", undefined)).toEqual({ since: 4 });
    expect(settleLiveEdit(view, before, false, edit({ state: "rebuilt", applied: 5 }), "amp", undefined)).toEqual({ since: 4 });
    expect(settleLiveEdit(view, sent, false, undefined, "amp", undefined)).toEqual({ since: 4 });
  });

  it("reverts to the config with the reason when refused, and on a refused call", () => {
    expect(settleLiveEdit(view, before, false, edit({ state: "refused", device: "amp", reason: "Node g has no DC return." }), "amp", undefined))
      .toEqual({ since: 4, refused: "Node g has no DC return." });
    expect(settleLiveEdit(view, before, false, edit({ state: "refused", device: "pre", reason: "x" }), "amp", undefined)).toEqual({ since: 4 });
    expect(settleLiveEdit(view, before, false, undefined, "amp", "Refused.")).toEqual({ since: 4 });
    expect(settleLiveEdit({ ...view, error: "Refused." }, before, false, undefined, "amp", "Refused.")).toEqual({ ...view, error: "Refused." });
  });
});

describe("demanding custom circuits", () => {
  const device = { ...customDevice(draft), id: "amp" };
  const path = { ...blankPath(true), devices: [device] };
  const stage = configFromPath(path);
  const status = { dsp_enabled: true, output_rate: 48000, volume: {}, cpu_projection: {
    load: 0.65, dominant_stage: "harmonics", pinned_solver_overload: false,
  } } as unknown as Status;

  it("requires an active custom model and the playing, visible side", () => {
    expect(customDemand({ ...path, devices: [{ ...device, active_model: "approximation" }] }, stage, status)).toBeUndefined();
    expect(customDemand(path, { ...stage, enabled: false }, status)).toBeUndefined();
    for (const ab of [{ enabled: true, current: "b" }, { enabled: true, current: "a", blind: true }]) {
      expect(customDemand(path, stage, { ...status, ab } as Status)).toBeUndefined();
    }
  });

  it("separates eight ports, estimated pressure and a live custom warning", () => {
    const quiet = { ...status, cpu_projection: { ...status.cpu_projection!, load: 0.649 } };
    expect(customDemand(path, stage, quiet)).toBeUndefined();
    expect(customDemand(path, stage, status)?.warning).toContain("Estimated");
    const eight = customDevice({ ...draft, circuit: { ...circuit, parts: [...circuit.parts, circuit.parts[1]] } });
    expect(customDemand({ ...path, devices: [eight] }, stage, quiet)?.warning).toContain("eight");
    const floor = { action: "circuit_floor", stage: "harmonics", output_rate: 48000, message: "The custom circuit cannot keep up", episode: 2 };
    expect(customDemand(path, stage, { ...quiet, circuit_floor: floor } as Status)?.episode).toBe(2);
    expect(customDemand(path, stage, { ...quiet, circuit_floor: { ...floor, output_rate: 96000 } } as Status)).toBeUndefined();
  });

  it("requires an upstream knob and a measured threshold below the top after margin", () => {
    for (const clip of [undefined, NaN, Infinity, 1]) expect(customDemand(path, stage, status, clip)?.reason).toBeTruthy();
    expect(customDemand(path, stage, status, 0.99)?.reason).toBeNull();
    expect(customDemand(path, { ...stage, volume_position: { kind: "after_harmonics" } }, status, -3)?.reason).toContain("before");
    expect(customDemand(path, { ...stage, volume_position: { kind: "device", device: "gone" } }, status, -3)?.reason).toContain("before");
  });

  it("keeps timing holds distinct and prioritizes numerical faults", () => {
    const lane = { device: "amp", muted: true, reason: "overload" as const, revision: 0, channel: 0 };
    const held = { ...status, custom_circuit_faults: [lane] };
    expect(muteReason(customDemand(path, stage, held)!.mute!)).toContain("source may still be playing");
    expect(customMute({ ...held, custom_circuit_faults: [lane, { ...lane, reason: "runaway" }] }, "amp")?.reason).toBe("runaway");
  });
});
