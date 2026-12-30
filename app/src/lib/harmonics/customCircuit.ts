// Custom circuits (`CircuitModel` kind `custom`): the draft from
// `harmonics_custom_import`, the device it becomes, value edits and the
// fixed messages. The typed circuit lives in the device's `circuit.model`;
// its jack data lives in the device's jacks.

import type {
  CircuitModel, CircuitSolverRate, CustomCircuit, CustomCircuitDraft, CustomCircuitEdit, CustomCircuitLane, CustomCircuitMute, CustomCircuitSize, CustomDiagnostic, CustomGate, CustomOverrides, CustomPart, LoadRef, Status,
} from "../../api/generated";
import { deepEqual } from "../chain";
import { overrideKeys, overrideProblem } from "./customTuning";
import { amplifierInputImpedance, type Amplifier, type HarmonicsPath, type PathDevice } from "./harmonicsDevices";

export type CustomCircuitModel = Extract<CircuitModel, { kind: "custom" }>;
export type CustomPartKind = CustomPart["kind"];
export type CustomValueKey = "ohm" | "farad" | "henry" | "volts" | "amps" | "fraction";
export type CustomPartValues = Partial<Record<CustomValueKey, number>> & { model?: string; overrides?: CustomOverrides };

/** The design note's fixed messages, shown where they apply. */
export const CUSTOM_TEXT = {
  circuitOnly: "A custom circuit requires a measured fit for Parametric mode.",
  supplies: "Custom supplies are independent. Shared rails and mains ripple unavailable.",
  standard: "Custom circuits require Standard or higher.",
  loading: "Separate devices use resistive input loading. Put coupled stages in one file.",
  meters: "Stock internal meters unavailable.",
  muted: "Circuit unstable. Muted until edited or reset.",
} as const;

/** The file contract's value ranges, SI. */
export const CUSTOM_VALUE_LIMITS: Record<CustomValueKey, { min: number; max: number; unit: string }> = {
  ohm: { min: 0.1, max: 100e6, unit: "Ω" },
  farad: { min: 1e-12, max: 0.1, unit: "F" },
  henry: { min: 1e-6, max: 500, unit: "H" },
  volts: { min: -1000, max: 1000, unit: "V" },
  amps: { min: -10, max: 10, unit: "A" },
  fraction: { min: 0, max: 1, unit: "" },
};

export const CUSTOM_VALUE_KEYS = Object.keys(CUSTOM_VALUE_LIMITS) as CustomValueKey[];

/**
 * Model swaps that keep a part's pins and polarity, so they apply as a value
 * edit (the note's same-pin tube changes). Other models change in the file.
 */
export const SWAP_MODELS: Partial<Record<CustomPartKind, readonly (readonly string[])[]>> = {
  triode: [["high_mu", "medium_mu", "low_mu_power", "otl_mu2"]],
  diode: [["silicon", "tube"]],
  jfet: [["jfet_n", "j113_v1"]],
  bjt: [["small_n", "driver_n", "power_n"], ["small_p", "driver_p", "power_p"]],
};

/** The models `part` can swap to live (its own included), or none. */
export function swapModels(part: CustomPart): readonly string[] | undefined {
  if (!("model" in part)) return undefined;
  const group = SWAP_MODELS[part.kind]?.find((models) => models.includes(part.model));
  return group && group.length > 1 ? group : undefined;
}

export const SIZE_ROWS: readonly { key: keyof CustomCircuitSize; label: string }[] = [
  { key: "nodes", label: "Nodes" },
  { key: "nonlinear_ports", label: "Nonlinear ports" },
  { key: "reactives", label: "Capacitors and inductors" },
  { key: "sources", label: "Sources, with input and load" },
  { key: "parts", label: "Parts" },
  { key: "couplings", label: "Device couplings" },
];

export function isCustom(model: CircuitModel | undefined): model is CustomCircuitModel {
  return model?.kind === "custom";
}

/** The stored circuit without the variant tag. */
export function customCircuitOf(model: CustomCircuitModel): CustomCircuit {
  const { kind: _kind, ...circuit } = model;
  void _kind;
  return circuit;
}

export function customModel(circuit: CustomCircuit): CustomCircuitModel {
  return { kind: "custom", ...circuit };
}

/** A part's editable values: its numbers and its model. */
export function partValues(part: CustomPart): CustomPartValues {
  const { kind: _kind, id: _id, pins: _pins, ...values } = part;
  void _kind; void _id; void _pins;
  return values;
}

/**
 * `circuit` with part `id`'s values changed. Keys the part does not have and
 * models outside its swap group are ignored: wiring and part count change
 * only by importing again.
 */
export function withPartValues<C extends CustomCircuit>(circuit: C, id: string, values: CustomPartValues): C {
  return {
    ...circuit,
    parts: circuit.parts.map((part) => {
      if (part.id !== id) return part;
      const next: Record<string, unknown> = { ...part };
      for (const key of CUSTOM_VALUE_KEYS) {
        const value = values[key];
        if (value !== undefined && key in part) next[key] = value;
      }
      if (values.model !== undefined && swapModels(part)?.includes(values.model)) next.model = values.model;
      if (values.overrides && overrideKeys(part.kind).length) {
        const overrides = { ...partValues(part).overrides };
        for (const key of overrideKeys(part.kind)) {
          if (!Object.hasOwn(values.overrides, key)) continue;
          const value = values.overrides[key];
          if (value === undefined) delete overrides[key];
          else if (!overrideProblem(part.kind, key, value)) overrides[key] = value;
        }
        if (Object.keys(overrides).length) next.overrides = overrides;
        else delete next.overrides;
      }
      return next as CustomPart;
    }),
  };
}

/**
 * What only importing again changes: nodes, ports, part IDs, kinds, pins and
 * the models that cannot swap live. Two circuits with the same topology
 * differ only in editable values.
 */
export function customTopology(circuit: CustomCircuit): string {
  return JSON.stringify([
    circuit.version, ...(circuit.expert ? [circuit.expert] : []), circuit.nodes, circuit.ports.input.node, circuit.ports.output.node,
    circuit.parts.map((part) => {
      const swap = swapModels(part);
      const model = "model" in part ? (swap ? swap.join("|") : part.model) : null;
      return [part.id, part.kind, Object.entries(part.pins).sort(([a], [b]) => a.localeCompare(b)), model];
    }),
  ]);
}

/** Part IDs whose values differ between `circuit` and `imported`. */
export function editedParts(circuit: CustomCircuit, imported: CustomCircuit | undefined): string[] {
  if (!imported) return [];
  const before = new Map(imported.parts.map((part) => [part.id, part]));
  return circuit.parts.filter((part) => {
    const original = before.get(part.id);
    return original && !deepEqual(partValues(part), partValues(original));
  }).map((part) => part.id);
}

type FitDraft = CustomCircuitDraft & Required<Pick<CustomCircuitDraft, "quick_fit" | "input" | "output">> & { circuit?: never };
export type ApplicableDraft = FitDraft | CustomCircuitDraft & { quick_fit?: never } & Required<Pick<CustomCircuitDraft, "circuit" | "input" | "output">> & { gate: Extract<CustomGate, { state: "admitted" }> };

export function applicable(draft: CustomCircuitDraft | undefined): draft is ApplicableDraft {
  if (!draft?.input || !draft.output || draft.diagnostics.length) return false;
  return draft.quick_fit
    ? !draft.circuit && draft.gate.state === "not_run"
    : !!draft.circuit && draft.gate.state === "admitted";
}

/** The draft's jacks as a path device's. A line input jack's resistor is its input impedance. */
function draftJacks(draft: ApplicableDraft): Pick<Amplifier, "input" | "output"> {
  const { impedance, ...input } = draft.input;
  return {
    input: { ...input, impedance_ohm: impedance.kind === "resistor" ? impedance.ohm : 0 },
    output: { ...draft.output },
  };
}

/** Tiers custom circuits refuse: Low, and Match output (an output rate change could land it below Standard). */
export function unavailableCustomRate(rate: CircuitSolverRate | undefined): boolean {
  return rate === "low" || rate === "output";
}

/** A tier custom circuits refuse moves to Standard; others stay. */
export function customRate(rate: CircuitSolverRate | undefined): CircuitSolverRate | undefined {
  return unavailableCustomRate(rate) ? "standard" : rate;
}

/** Replace the model and its input sensitivity while keeping the path controls. */
export function withCustomCircuit(device: Amplifier, draft: ApplicableDraft): Amplifier {
  const { circuit, approximation, preset, input_gain_db, ...rest } = device;
  void approximation; void preset; void input_gain_db;
  const next = customDevice(draft);
  const rate = customRate(circuit?.solver_rate);
  if (next.circuit && rate) next.circuit.solver_rate = rate;
  return { ...rest, ...next };
}

/** A new path device for the draft. */
export function customDevice(draft: ApplicableDraft): Amplifier {
  const import_revision = crypto.getRandomValues(new Uint32Array(4)).join("-");
  if (draft.quick_fit) return {
    kind: "amplifier", import_revision,
    ...draftJacks(draft),
    active_model: "approximation",
    approximation: draft.quick_fit.approximation,
  };
  return {
    kind: "amplifier", import_revision,
    ...draftJacks(draft),
    active_model: "circuit",
    circuit: { model: customModel(draft.circuit) },
  };
}

/** The `.out` level the text declares, if a `.out` line reads that far. */
export function declaredOutputLevel(text: string): "line" | "speaker" | undefined {
  for (const raw of text.split(/\r\n?|\n/)) {
    const tokens = raw.trim().toLowerCase().split(/\s+/);
    if (tokens[0] === ".out" && (tokens[2] === "line" || tokens[2] === "speaker")) return tokens[2];
  }
  return undefined;
}

/** What the device drives at each level, from the path. */
export type PathLoads = { line?: LoadRef; speaker?: LoadRef };

/**
 * What a device feeding `next` (or the path's end) drives, with the series
 * resistance in between on a line connection.
 */
export function pathLoads(next: PathDevice | undefined, path: Pick<HarmonicsPath, "termination" | "terminalOhm">): PathLoads {
  const series = (next ? next.incomingOhm : path.terminalOhm) ?? 0;
  const line = (ohm: number): PathLoads => ({ line: { kind: "resistor", ohm: ohm + series } });
  if (next?.kind === "load_box") return { speaker: next.load };
  if (next?.kind === "amplifier") return line(amplifierInputImpedance(next));
  return path.termination.kind === "line" ? line(path.termination.impedance_ohm) : { speaker: path.termination.load };
}

/** The load to import against: the path's at the deck's declared level, else the daemon's default. */
export function importLoad(text: string, loads: PathLoads | undefined): LoadRef | undefined {
  const level = declaredOutputLevel(text);
  return level && loads?.[level];
}

/** The draft's problems in one sentence, or undefined when it can apply. */
export function draftProblem(draft: CustomCircuitDraft): string | undefined {
  const count = draft.diagnostics.length;
  if (draft.gate.state === "refused") {
    const kHz = draft.gate.solver_rate_hz / 1000;
    return count === 1 ? draft.diagnostics[0].message : count ? `Refused at ${kHz} kHz. Fix ${count} problems to continue.` : `Refused at ${kHz} kHz.`;
  }
  if (count) return count === 1 ? "Fix the error to continue." : `Fix ${count} errors to continue.`;
  if (draft.quick_fit) return applicable(draft) ? undefined : "Incomplete quick fit.";
  if (draft.gate.state === "not_run") return "The circuit was not checked.";
  if (!draft.circuit || !draft.input || !draft.output) return "The circuit did not build.";
  return undefined;
}

/** "Line 7, Q1 unknown model." to "Q1 unknown model.", for showing beside line 7. */
export function lineMessage(diagnostic: CustomDiagnostic): string {
  const rest = diagnostic.message.replace(/^Line \d+,\s*/, "");
  return rest.charAt(0).toUpperCase() + rest.slice(1);
}

/** The OTL example from the design note. */
export const EXAMPLE_DECK = `* OTL headphone amplifier
.in in 100k 0.24
.out out speaker 6
Vd drv 0 DC 200
Vb b 0 DC 275.570811
R1 in g 1k
R2 drv p 100k
R3 k 0 1.5k
T1 p g k high_mu
R4 p fg 1k
T2 b fg fk otl_mu2
R5 fk 0 3.3k
C1 fk out 220u
.end
`;

/**
 * Device `id`'s latched mute, if it is muted: all its lanes (channels, on
 * chain A, chain B or a follower) share one latch.
 */
export function customMute(status: Status | null | undefined, id: string | undefined): CustomCircuitLane | undefined {
  if (!status || !id) return undefined;
  const lanes = (status.custom_circuit_faults ?? []).filter((lane) => lane.device === id && lane.muted);
  return lanes.find((lane) => lane.reason === "runaway" || lane.reason === "repeated_fault") ?? lanes.find((lane) => lane.reason === "overload") ?? lanes[0];
}

const MUTE_REASONS: Record<CustomCircuitMute, string> = {
  overload: "Processing could not keep up. Your source may still be playing.",
  runaway: "The circuit ran away.",
  repeated_fault: "The solver failed twice within 100 ms.",
  other_channel: "The other channel faulted.",
};

/** Why a lane muted, in words. */
export function muteReason(lane: CustomCircuitLane): string | undefined {
  return lane.reason && MUTE_REASONS[lane.reason];
}

/**
 * The editor's view of its live value edits. `sent` is the latest circuit
 * sent while the config still shows another (shown in its place, so sliders
 * stay where they were left); `since` is `CustomCircuitEdit.requested` when
 * it was sent, so only later edit states settle it.
 */
export type LiveEditView = { sent?: CustomCircuitModel; since: number; refused?: string; error?: string };

/**
 * `view` once the config, the daemon's edit state or a refused config call
 * has moved on. `model` counts only as the daemon's config (`drafting`
 * false), not the app's own draft of the edit.
 */
export function settleLiveEdit(view: LiveEditView, model: CircuitModel | undefined, drafting: boolean, edit: CustomCircuitEdit | undefined, device: string | undefined, stageError: string | undefined): LiveEditView {
  if (!view.sent) return view;
  const settled = { since: view.since };
  if (!drafting && deepEqual(model, view.sent)) return settled;
  // A call refused at once: the config keeps the old values.
  if (stageError && stageError !== view.error) return settled;
  if (!edit || edit.requested <= view.since) return view;
  // The daemon keeps the old values playing: show the config's again.
  if (edit.state === "refused") return edit.device === device ? { ...settled, refused: edit.reason } : settled;
  if ((edit.state === "applied" || edit.state === "rebuilt") && edit.applied >= edit.requested) return settled;
  return view;
}
