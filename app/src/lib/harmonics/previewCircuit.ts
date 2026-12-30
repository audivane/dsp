// Deck syntax shared by the read-only import preview and mock daemon.
// Only a daemon response can authorize Apply.

import type { CustomCircuit, CustomCircuitSize, CustomDiagnostic, CustomOverrides, CustomPart } from "../../api/generated";
import type { CustomPartKind } from "./customCircuit";
import { overrideKeys, overrideProblem } from "./customTuning";
import { formatSi } from "../format";

export const CUSTOM_CIRCUIT_VERSION = 1;
/** The daemon's limits (`CustomCircuitDraft.limits`). */
export const CUSTOM_LIMITS: CustomCircuitSize = { nodes: 24, nonlinear_ports: 8, reactives: 8, sources: 8, parts: 64, couplings: 10 };
// Size::OFFLINE in custom/deck.rs. File limits are common to both modes.
const OFFLINE: CustomCircuitSize = { nodes: 128, nonlinear_ports: 128, reactives: 128, sources: 64, parts: 512, couplings: 512 };
const FILE = { fileBytes: 16 * 1024, lines: 256, lineBytes: 256 };

type ValueKey = "ohm" | "farad" | "henry" | "volts" | "amps" | "fraction";
type ValueSpec = { key: ValueKey; min: number; max: number; unit: string; signed?: boolean };
type Spec = {
  kind: CustomPartKind;
  syntax: string;
  /** Node pins in file order. `ground` must be node 0 and is not stored. */
  pins: readonly string[];
  /** A literal keyword after the pins (`DC`). */
  keyword?: string;
  values: readonly ValueSpec[];
  models?: readonly string[];
  /** Nonlinear ports this part adds. */
  ports: number;
  /** Off-diagonal entries of its Jacobian. */
  couplings?: number;
  reactive?: boolean;
  source?: boolean;
  /** Pin pairs that conduct DC. */
  dc: readonly (readonly [string, string])[];
};

const OHM: ValueSpec = { key: "ohm", min: 0.1, max: 100e6, unit: "Ω" };

export const PART_SPECS: Record<string, Spec> = {
  r: { kind: "resistor", syntax: "R… a b ohm", pins: ["a", "b"], values: [OHM], ports: 0, dc: [["a", "b"]] },
  c: { kind: "capacitor", syntax: "C… a b farad", pins: ["a", "b"], values: [{ key: "farad", min: 1e-12, max: 0.1, unit: "F" }], ports: 0, reactive: true, dc: [] },
  l: { kind: "inductor", syntax: "L… a b henry", pins: ["a", "b"], values: [{ key: "henry", min: 1e-6, max: 500, unit: "H" }], ports: 0, reactive: true, dc: [["a", "b"]] },
  v: { kind: "voltage_source", syntax: "V… plus minus DC volts", pins: ["plus", "minus"], keyword: "dc",
    values: [{ key: "volts", min: -1000, max: 1000, unit: "V", signed: true }], ports: 0, source: true, dc: [["plus", "minus"]] },
  i: { kind: "current_source", syntax: "I… from to DC amps", pins: ["from", "to"], keyword: "dc",
    values: [{ key: "amps", min: -10, max: 10, unit: "A", signed: true }], ports: 0, source: true, dc: [] },
  p: { kind: "pot", syntax: "P… top wiper bottom ohm fraction", pins: ["top", "wiper", "bottom"],
    values: [OHM, { key: "fraction", min: 0, max: 1, unit: "" }], ports: 0, dc: [["top", "wiper"], ["wiper", "bottom"]] },
  d: { kind: "diode", syntax: "D… anode cathode silicon|tube", pins: ["anode", "cathode"], values: [], models: ["silicon", "tube"], ports: 1, dc: [] },
  t: { kind: "triode", syntax: "T… plate grid cathode model", pins: ["plate", "grid", "cathode"], values: [],
    models: ["high_mu", "medium_mu", "low_mu_power", "otl_mu2"], ports: 2, couplings: 2, dc: [] },
  u: { kind: "pentode", syntax: "U… plate grid screen cathode pp_pentode", pins: ["plate", "grid", "screen", "cathode"], values: [],
    models: ["pp_pentode"], ports: 3, couplings: 6, dc: [] },
  q: { kind: "bjt", syntax: "Q… collector base emitter model", pins: ["collector", "base", "emitter"], values: [],
    models: ["small_n", "small_p", "driver_n", "driver_p", "power_n", "power_p"], ports: 2, couplings: 2, dc: [] },
  j: { kind: "jfet", syntax: "J… drain gate source jfet_n|jfet_p|j113_v1", pins: ["drain", "gate", "source"], values: [],
    models: ["jfet_n", "jfet_p", "j113_v1"], ports: 2, couplings: 2, dc: [] },
  m: { kind: "mosfet", syntax: "M… drain gate source class_a_n|class_a_p", pins: ["drain", "gate", "source"], values: [],
    models: ["class_a_n", "class_a_p"], ports: 2, couplings: 2, dc: [] },
  x: { kind: "output_transformer", syntax: "X… plate rail out 0 se_4k8", pins: ["plate", "rail", "out", "ground"], values: [],
    models: ["se_4k8"], ports: 2, couplings: 2, dc: [["plate", "rail"], ["out", "ground"]] },
};

const LETTERS = "R, C, L, V, I, P, D, T, U, Q, M, J or X";
const NAME = /^[a-z0-9_]{1,32}$/;
const NUMBER = /^([+-]?(?:\d+\.?\d*|\.\d+)(?:e[+-]?\d+)?)(meg|p|n|u|m|k|g)?$/;
const NUMBER_WITH_UNIT = /^[+-]?(?:\d+\.?\d*|\.\d+)(?:e[+-]?\d+)?(?:meg|p|n|u|m|k|g)?[a-z]+$/;
const MULTIPLIERS: Record<string, number> = { p: -12, n: -9, u: -6, m: -3, k: 3, meg: 6, g: 9 };
const MAX_ERRORS = 50;

/** A number in the file's notation: signed decimal, optional exponent and multiplier. */
export function parseNetlistNumber(token: string): { value: number } | { problem: "syntax" | "unit" | "overflow" | "underflow" } {
  const text = token.toLowerCase();
  const match = NUMBER.exec(text);
  if (!match) return { problem: NUMBER_WITH_UNIT.test(text) ? "unit" : "syntax" };
  // Fold the multiplier into the exponent so 220u reads as exactly 220e-6.
  const [base, exponent = "0"] = match[1].split("e");
  const value = Number(`${base}e${Number(exponent) + (match[2] ? MULTIPLIERS[match[2]] : 0)}`);
  if (!Number.isFinite(value)) return { problem: "overflow" };
  if (Number(base) !== 0 && Math.abs(value) < 2.2250738585072014e-308) return { problem: "underflow" };
  return { value };
}

/** Models worth suggesting for a wrong model name: those sharing the most words with it, else all. */
function suggest(token: string, models: readonly string[]): string {
  const words = token.split(/[_\d]+/).filter((word) => word.length >= 2);
  const alike = (word: string, part: string) => word === part || (Math.min(word.length, part.length) >= 3 && (word.startsWith(part) || part.startsWith(word)));
  const scores = models.map((model) => model.split("_").filter((part) => words.some((word) => alike(word, part))).length);
  const best = Math.max(...scores);
  const list = best > 0 ? models.filter((_, at) => scores[at] === best) : models;
  return list.length === 1 ? list[0] : `${list.slice(0, -1).join(", ")} or ${list.at(-1)}`;
}

class Sets {
  private parent = new Map<string, string>();
  find(node: string): string {
    let root = node;
    while (this.parent.has(root) && this.parent.get(root) !== root) root = this.parent.get(root)!;
    this.parent.set(node, root);
    return root;
  }
  join(a: string, b: string): boolean {
    const ra = this.find(a);
    const rb = this.find(b);
    if (ra === rb) return false;
    this.parent.set(ra, rb);
    return true;
  }
}

type Parsed = { part: CustomPart; line: number; label: string; spec: Spec; nodes: Record<string, string> };

export type NetlistPorts = {
  input: { node: string; rin_ohm: number; peak_v: number };
  output: { node: string; level: "line" | "speaker"; peak_v: number };
};

export type NetlistResult = {
  circuit?: CustomCircuit;
  /** The jack data, with `circuit`. */
  ports?: NetlistPorts;
  size?: CustomCircuitSize;
  diagnostics: CustomDiagnostic[];
};

/** The preview may show a deck rejected by the electrical gate. It never returns an admission or jack settings. */
export function previewCircuit(text: string): CustomCircuit | undefined {
  if (text.length > FILE.fileBytes) return undefined;
  return readNetlist(text, "preview").circuit;
}

/** Existing mock admission path with the live size and connectivity checks. */
export function parseNetlist(text: string): NetlistResult {
  return readNetlist(text, "mock");
}

function readNetlist(text: string, mode: "preview" | "mock"): NetlistResult {
  const limits = mode === "preview" ? OFFLINE : CUSTOM_LIMITS;
  const diagnostics: CustomDiagnostic[] = [];
  const error = (message: string, at: Partial<CustomDiagnostic> = {}) => {
    if (diagnostics.length < MAX_ERRORS) diagnostics.push({ ...at, message, ...(at.element ? { element: at.element.toLowerCase() } : {}) });
  };

  const bytes = new TextEncoder().encode(text).length;
  if (bytes > FILE.fileBytes) {
    error(`The file is ${Math.ceil(bytes / 1024)} KiB. The limit is 16 KiB.`);
    return { diagnostics };
  }
  const lines = text.replace(/\r\n?/g, "\n").split("\n");
  if (lines.at(-1) === "") lines.pop();
  if (lines.length > FILE.lines) {
    error(`The file has ${lines.length} lines. The limit is ${FILE.lines}.`);
    return { diagnostics };
  }

  const parts: Parsed[] = [];
  const ids = new Map<string, number>();
  let input: { node: string; rin_ohm: number; peak_v: number; line: number } | undefined;
  let output: { node: string; level: "line" | "speaker"; peak_v: number; line: number } | undefined;
  let endLine: number | undefined;

  const number = (token: string | undefined, label: string, what: string, spec: Omit<ValueSpec, "key">, line: number): number | undefined => {
    if (token === undefined) return undefined;
    const parsed = parseNetlistNumber(token);
    if ("problem" in parsed) {
      const message = parsed.problem === "unit" ? `${label} ${what} ${token} has a unit after the number. Write it without the unit, for example 100k.`
        : parsed.problem === "overflow" ? `${label} ${what} ${token} is too large.`
        : parsed.problem === "underflow" ? `${label} ${what} ${token} is too small.`
        : `${label} ${what} ${token} is not a number.`;
      error(`Line ${line}, ${message}`, { line, element: label });
      return undefined;
    }
    const { value } = parsed;
    if (value < spec.min || value > spec.max) {
      const range = spec.unit === "F" ? "1 pF to 0.1 F" : spec.signed ? `−${formatSi(spec.max, spec.unit)} to ${formatSi(spec.max, spec.unit)}`
        : `${formatSi(spec.min, spec.unit)} to ${formatSi(spec.max, spec.unit)}`;
      error(`Line ${line}, ${label} outside ${range}.`, { line, element: label });
      return undefined;
    }
    return value;
  };
  const nodeName = (token: string, label: string, line: number): string | undefined => {
    if (NAME.test(token)) return token;
    error(`Line ${line}, ${label} node ${token} is not a valid name. Use up to 32 letters, digits or _.`, { line, element: label });
    return undefined;
  };

  lines.forEach((raw, index) => {
    const line = index + 1;
    if (new TextEncoder().encode(raw).length > FILE.lineBytes) return error(`Line ${line} is longer than ${FILE.lineBytes} bytes.`, { line });
    if (/[^\t\x20-\x7e]/.test(raw)) return error(`Line ${line} has a character outside plain ASCII.`, { line });
    const trimmed = raw.trim();
    if (!trimmed || trimmed.startsWith("*")) return;
    if (endLine !== undefined) return error(`Line ${line}, text after .end.`, { line });
    const original = trimmed.split(/\s+/);
    const tokens = original.map((token) => token.toLowerCase());
    const head = tokens[0];

    if (head.startsWith(".")) {
      if (head === ".end") {
        if (tokens.length > 1) error(`Line ${line}, .end takes nothing after it.`, { line });
        endLine = line;
      } else if (head === ".in") {
        if (input) return error(`Line ${line}, a second .in. The file allows one input (line ${input.line}).`, { line });
        if (tokens.length !== 4) return error(`Line ${line}, .in expects: .in node Rin_ohm peak_V.`, { line });
        const node = nodeName(tokens[1], ".in", line);
        const rin = number(tokens[2], ".in", "input resistance", { min: 50, max: 1e6, unit: "Ω" }, line);
        const peak = number(tokens[3], ".in", "peak", { min: 0.01, max: 1000, unit: "V" }, line);
        if (node === "0") return error(`Line ${line}, the input cannot be ground.`, { line });
        if (node && rin !== undefined && peak !== undefined) input = { node, rin_ohm: rin, peak_v: peak, line };
      } else if (head === ".out") {
        if (output) return error(`Line ${line}, a second .out. The file allows one output (line ${output.line}).`, { line });
        if (tokens.length !== 4) return error(`Line ${line}, .out expects: .out node line|speaker peak_V.`, { line });
        const node = nodeName(tokens[1], ".out", line);
        const level = tokens[2];
        if (level !== "line" && level !== "speaker") error(`Line ${line}, .out level ${original[2]} must be line or speaker.`, { line });
        const peak = number(tokens[3], ".out", "peak", { min: 0.01, max: 1000, unit: "V" }, line);
        if (node === "0") return error(`Line ${line}, the output cannot be ground.`, { line });
        if (node && (level === "line" || level === "speaker") && peak !== undefined) output = { node, level, peak_v: peak, line };
      } else {
        error(`Line ${line}, ${original[0]} is not supported. Use .in, .out and .end only.`, { line });
      }
      return;
    }

    const label = original[0];
    const spec = PART_SPECS[head[0]];
    if (!spec) return error(`Line ${line}, ${label} does not start with a part letter. Parts start with ${LETTERS}.`, { line, element: label });
    if (!NAME.test(head)) return error(`Line ${line}, ${label} is not a valid ID. Use up to 32 letters, digits or _.`, { line, element: label });
    const previous = ids.get(head);
    if (previous !== undefined) return error(`Line ${line}, ${label} is already used on line ${previous}.`, { line, element: label });
    ids.set(head, line);
    const expected = 1 + spec.pins.length + (spec.keyword ? 1 : 0) + spec.values.length + (spec.models ? 1 : 0);
    if (tokens.length < expected || (tokens.length > expected && !overrideKeys(spec.kind).length)) return error(`Line ${line}, ${label} expects: ${spec.syntax}.`, { line, element: label });

    let at = 1;
    const nodes: Record<string, string> = {};
    let ok = true;
    for (const pin of spec.pins) {
      const name = nodeName(tokens[at++], label, line);
      if (name === undefined) ok = false;
      else nodes[pin] = name;
    }
    if (spec.keyword && tokens[at++] !== spec.keyword) {
      error(`Line ${line}, ${label} expects: ${spec.syntax}.`, { line, element: label });
      return;
    }
    const values: Partial<Record<ValueKey, number>> = {};
    for (const value of spec.values) {
      const what = value.key === "fraction" ? "wiper position" : "value";
      const parsed = number(tokens[at++], label, what, value, line);
      if (parsed === undefined) ok = false;
      else values[value.key] = parsed;
    }
    let model: string | undefined;
    if (spec.models) {
      model = tokens[at++];
      if (!spec.models.includes(model)) {
        error(`Line ${line}, ${label} unknown model. Try ${suggest(model, spec.models)}.`, { line, element: label });
        ok = false;
      }
    }
    const overrides: CustomOverrides = {};
    for (const token of tokens.slice(at)) {
      const [name, raw, extra] = token.split("=");
      const key = overrideKeys(spec.kind).find((key) => key === name);
      const parsed = parseNetlistNumber(raw ?? "");
      const problem = !key ? `Unknown override ${name}.`
        : Object.hasOwn(overrides, key) ? `Repeated override ${name}.`
        : extra !== undefined || "problem" in parsed ? `Expected ${name}=number.`
        : overrideProblem(spec.kind, key, parsed.value);
      if (problem) return error(`Line ${line}, ${label} ${problem}`, { line, element: label });
      if (key && "value" in parsed) overrides[key] = parsed.value;
    }
    if (!ok) return;
    if (spec.kind === "output_transformer" && nodes.ground !== "0") {
      return error(`Line ${line}, ${label} secondary must return to ground: ${spec.syntax}.`, { line, element: label });
    }
    const two = spec.pins.length === 2 ? [nodes[spec.pins[0]], nodes[spec.pins[1]]] : undefined;
    if (two && two[0] === two[1]) return error(`Line ${line}, ${label} has both ends on node ${two[0]}.`, { line, element: label });
    const { ground: _ground, ...pins } = nodes;
    void _ground;
    const part = { kind: spec.kind, id: head, pins, ...values, ...(model ? { model } : {}), ...(Object.keys(overrides).length ? { overrides } : {}) } as CustomPart;
    parts.push({ part, line, label, spec, nodes });
  });

  if (!input) error("Missing .in line: .in node Rin_ohm peak_V.");
  if (!output) error("Missing .out line: .out node line|speaker peak_V.");
  if (endLine === undefined) error("Missing .end at the end of the file.");
  if (input && output && input.node === output.node) error(`Line ${output.line}, the output cannot be the input node ${input.node}.`, { line: output.line });

  // Size, counted from every part that parsed.
  const nodeNames = new Set<string>();
  for (const { nodes } of parts) for (const node of Object.values(nodes)) if (node !== "0") nodeNames.add(node);
  if (input) nodeNames.add(input.node);
  if (output) nodeNames.add(output.node);
  const size: CustomCircuitSize = {
    nodes: nodeNames.size,
    nonlinear_ports: parts.reduce((sum, { spec }) => sum + spec.ports, 0),
    reactives: parts.filter(({ spec }) => spec.reactive).length,
    sources: parts.filter(({ spec }) => spec.source).length + 2,
    parts: parts.length,
    couplings: parts.reduce((sum, { spec }) => sum + (spec.couplings ?? 0), 0),
  };
  if (size.nodes > limits.nodes) error(`${size.nodes} nodes exceed ${limits.nodes}.`);
  if (size.nonlinear_ports > limits.nonlinear_ports) error(`${size.nonlinear_ports} nonlinear ports exceed ${limits.nonlinear_ports}.`);
  if (size.reactives > limits.reactives) error(`${size.reactives} capacitors and inductors exceed ${limits.reactives}.`);
  if (size.sources > limits.sources) error(`${size.sources} sources exceed ${limits.sources}, counting the input and the load.`);
  if (size.parts > limits.parts) error(`${size.parts} parts exceed ${limits.parts}.`);
  if (size.couplings > limits.couplings) error(`${size.couplings} device couplings exceed ${limits.couplings}.`);

  const hasErrors = () => diagnostics.length > 0;
  if (hasErrors() || !input || !output) return { size, diagnostics };
  if (mode === "preview" && !parts.length) return { size, diagnostics };
  if (mode === "mock") {
    if (size.nonlinear_ports === 0) error("The circuit has no nonlinear part. Add a tube, diode or transistor (D, T, U, Q, M, J or X).");

    // The output transformer: one, into a speaker output, nothing else on its secondary.
    const transformers = parts.filter(({ part }) => part.kind === "output_transformer");
    if (transformers.length > 1) error(`Line ${transformers[1].line}, only one output transformer is allowed.`, { line: transformers[1].line, element: transformers[1].label });
    for (const { part, line, label } of transformers) {
      if (part.kind !== "output_transformer") continue;
      if (output.level !== "speaker") error(`Line ${line}, ${label} needs a speaker output: .out ${output.node} speaker peak_V.`, { line, element: label });
      if (part.pins.out !== output.node) error(`Line ${line}, ${label} secondary must drive the output node ${output.node}.`, { line, element: label });
      else if (parts.some((other) => other.part !== part && Object.values(other.nodes).includes(part.pins.out))) {
        error(`Node ${part.pins.out} connects to more than ${label} and the load.`, { node: part.pins.out });
      }
    }

    // Connectivity. The input is an ideal source to ground; the output sees the external load to ground.
    const all = new Sets();
    const dc = new Sets();
    const ideal = new Sets();
    for (const sets of [all, dc, ideal]) sets.join(input.node, "0");
    all.join(output.node, "0");
    dc.join(output.node, "0");
    for (const { part, line, label, spec, nodes } of parts) {
      const pins = Object.values(nodes);
      for (const node of pins.slice(1)) all.join(pins[0], node);
      for (const [a, b] of spec.dc) dc.join(nodes[a], nodes[b]);
      if (part.kind === "voltage_source" && !ideal.join(part.pins.plus, part.pins.minus)) {
        error(`Line ${line}, ${label} closes a loop of ideal voltage sources.`, { line, element: label });
      }
    }
    const islands = new Map<string, string[]>();
    for (const node of nodeNames) {
      const root = all.find(node);
      if (root !== all.find("0")) islands.set(root, [...(islands.get(root) ?? []), node]);
    }
    for (const nodes of islands.values()) {
      error(nodes.length === 1 ? `Node ${nodes[0]} is not connected to the rest of the circuit.`
        : `Nodes ${nodes.join(", ")} are not connected to the rest of the circuit.`, { node: nodes[0] });
    }
    if (!islands.size) {
      for (const node of nodeNames) if (dc.find(node) !== dc.find("0")) error(`Node ${node} has no DC return.`, { node });
    }

    if (hasErrors()) return { size, diagnostics };
  }

  const nodes: string[] = [];
  const add = (node: string) => { if (node !== "0" && !nodes.includes(node)) nodes.push(node); };
  add(input.node);
  add(output.node);
  for (const { nodes: pins } of parts) for (const node of Object.values(pins)) add(node);
  return {
    size,
    diagnostics,
    circuit: {
      version: CUSTOM_CIRCUIT_VERSION,
      nodes,
      ports: { input: { node: input.node }, output: { node: output.node } },
      parts: parts.map(({ part }) => part),
    },
    ports: {
      input: { node: input.node, rin_ohm: input.rin_ohm, peak_v: input.peak_v },
      output: { node: output.node, level: output.level, peak_v: output.peak_v },
    },
  };
}
