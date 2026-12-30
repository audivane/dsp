// Mock daemon side of custom circuits: `harmonics_custom_import` drafts from
// deck text, config checks, the playing lanes and their latched mute, live
// value edits and readouts. The gate and readout numbers are plausible, not
// solved.

import type {
  CircuitSolverRate, CustomCircuit, CustomCircuitDraft, CustomCircuitEdit, CustomCircuitLane, CustomCircuitReadout, CustomGate, HarmonicsConfig, LoadRef,
} from "../generated";
import { DaemonError, ErrorCode } from "../transport";
import { overrideProblem } from "../../lib/harmonics/customTuning";
import { unavailableCustomRate, customTopology, CUSTOM_TEXT, CUSTOM_VALUE_LIMITS, CUSTOM_VALUE_KEYS } from "../../lib/harmonics/customCircuit";
import { formatSi } from "../../lib/format";
import { CUSTOM_CIRCUIT_VERSION, CUSTOM_LIMITS, PART_SPECS, parseNetlist, type NetlistPorts } from "../../lib/harmonics/previewCircuit";

const query = new URLSearchParams(typeof location !== "undefined" ? location.search : "");

/** The solver rate a tier resolves to for a custom circuit at `outputRate`. */
export function customSolverRateHz(rate: CircuitSolverRate | undefined, outputRate: number): number {
  const base = outputRate % 44_100 === 0 ? 44_100 : 48_000;
  const standard = base * 4;
  switch (rate) {
    case "high": return base * 8;
    case "highest": return base * 16;
    default: return standard;
  }
}

/** The mock's stand-in for the offline gate: a tube cathode resistor under 500 Ω finds no operating point. */
function gateRefusal(circuit: CustomCircuit, text: string, rateHz: number): CustomCircuitDraft["diagnostics"] {
  const cathodes = new Set(circuit.parts.flatMap((part) => part.kind === "triode" || part.kind === "pentode" ? [part.pins.cathode] : []));
  const starved = circuit.parts.find((part) => part.kind === "resistor" && part.ohm < 500 &&
    ((cathodes.has(part.pins.a) && part.pins.b === "0") || (cathodes.has(part.pins.b) && part.pins.a === "0")));
  if (!starved) return [];
  const lines = text.replace(/\r\n?/g, "\n").split("\n");
  const at = lines.findIndex((line) => line.trim().toLowerCase().split(/\s+/)[0] === starved.id);
  const message = `No stable operating point at ${rateHz / 1000} kHz.`;
  return [at >= 0 ? { line: at + 1, element: starved.id, message: `Line ${at + 1}, ${message}` } : { element: starved.id, message }];
}

function admitted(ports: NetlistPorts, rateHz: number): CustomGate {
  const { input, output } = ports;
  const gain = output.peak_v / input.peak_v;
  const response = (solver_rate_hz: number, scale: number) => ({
    solver_rate_hz, hz: 4.2, gain: gain * 1.03 * scale, peak_v: output.peak_v * 0.97 * scale, sweep_peak_v: output.peak_v * 1.04 * scale,
  });
  return {
    state: "admitted",
    solver_rate_hz: rateHz,
    condition: 3.8e5,
    probe_peak_v: output.peak_v * 1.04,
    output_peak_v: output.peak_v * 1.62,
    responses: [response(rateHz, 1), response(rateHz * 2, 1.001)],
  };
}

/** `harmonics_custom_import`: nothing in the config changes. */
export function mockCustomImport(params: { text: string; expert?: "full" | "bounded"; quick_fit?: boolean; solver_rate?: CircuitSolverRate; output_rate?: number; load?: LoadRef }, outputRate: number): CustomCircuitDraft {
  if (params.expert) throw new DaemonError(ErrorCode.BAD_STATE, "Expert checks require the native engine.");
  if (params.quick_fit) throw new DaemonError(ErrorCode.BAD_STATE, "Quick fit requires the native engine.");
  if (unavailableCustomRate(params.solver_rate)) throw new DaemonError(ErrorCode.INVALID_PARAMS, CUSTOM_TEXT.standard);
  if (params.load?.kind === "resistor" && !(params.load.ohm >= 0.1 && params.load.ohm <= 1e6)) throw new DaemonError(ErrorCode.INVALID_PARAMS, "load must be 0.1 Ohm to 1 MOhm");
  const rateHz = customSolverRateHz(params.solver_rate, params.output_rate ?? outputRate);
  const parsed = parseNetlist(params.text);
  const base = { limits: { ...CUSTOM_LIMITS }, ...(parsed.size ? { size: parsed.size } : {}) };
  if (!parsed.circuit || !parsed.ports) return { ...base, diagnostics: parsed.diagnostics, gate: { state: "not_run" } };
  const { circuit, ports } = parsed;
  const jacks = {
    input: { level: "line", id: "in", impedance: { kind: "resistor", ohm: ports.input.rin_ohm }, nominal_peak_v: ports.input.peak_v },
    output: { id: "out", level: ports.output.level, impedance_ohm: 0, nominal_peak_v: ports.output.peak_v },
  } as const;
  const refusal = gateRefusal(circuit, params.text, rateHz);
  return {
    ...base, circuit, ...jacks,
    diagnostics: refusal,
    gate: refusal.length ? { state: "refused", solver_rate_hz: rateHz } : admitted(ports, rateHz),
  };
}

/** Why the mock daemon refuses a config's custom circuit, if it does. */
export function customConfigProblem(config: HarmonicsConfig): string | undefined {
  for (const device of config.devices) {
    if (device.kind !== "amplifier" || device.circuit?.model.kind !== "custom") continue;
    const { model } = device.circuit;
    if (model.expert) return "Expert circuits require the native engine.";
    if (model.version !== CUSTOM_CIRCUIT_VERSION) return `custom circuit version ${model.version} is not supported (expected ${CUSTOM_CIRCUIT_VERSION})`;
    if ((device.active_model !== "circuit" || device.approximation) && !device.approximation?.circuit_fit) return CUSTOM_TEXT.circuitOnly;
    if (unavailableCustomRate(device.circuit.solver_rate)) return CUSTOM_TEXT.standard;
    const nodes = new Set(["0", ...model.nodes]);
    for (const part of model.parts) {
      if ("model" in part) {
        const spec = PART_SPECS[part.id[0]?.toLowerCase()];
        if (spec?.kind !== part.kind || !spec.models?.includes(part.model)) return `${part.id.toUpperCase()} unknown model.`;
      }
      if ("overrides" in part) {
        for (const [key, value] of Object.entries(part.overrides ?? {})) {
          const problem = overrideProblem(part.kind, key, value);
          if (problem) return `${part.id.toUpperCase()} ${problem}`;
        }
      }
      for (const node of Object.values(part.pins)) if (!nodes.has(node)) return `${part.id.toUpperCase()} names unknown node ${node}`;
      for (const key of CUSTOM_VALUE_KEYS) {
        const value = (part as Record<string, unknown>)[key];
        const { min, max, unit } = CUSTOM_VALUE_LIMITS[key];
        if (typeof value === "number" && !(value >= min && value <= max)) return `${part.id.toUpperCase()} outside ${formatSi(min, unit)} to ${formatSi(max, unit)}.`;
      }
    }
  }
  return undefined;
}

/**
 * The lanes of chain A's playing custom circuits (`Status.custom_circuit_faults`).
 * `?custom_fault`: each device latches its mute (both channels) a few seconds
 * after its circuit starts, once per device and page load. An edit that
 * changes the circuit or `harmonics_custom_reset` clears the latch.
 */
class MockCustomFaults {
  private started = new Map<string, { circuit: string; at: number }>();
  private latched = new Map<string, string>();
  private done = new Set<string>();

  constructor(private readonly enabled = query.has("custom_fault"), private readonly afterMs = 4000) {}

  /** Whether a fault may still latch or clear, so status should be pushed. */
  active(config: HarmonicsConfig | null | undefined): boolean {
    return this.enabled && !!config?.enabled && config.devices.some((device) => device.kind === "amplifier" && device.active_model === "circuit" && device.circuit?.model.kind === "custom");
  }

  lanes(config: HarmonicsConfig | null | undefined, now = Date.now(), revision: (device: string) => number = () => 0): CustomCircuitLane[] {
    if (!config?.enabled) return [];
    const seen = new Set<string>();
    const lanes: CustomCircuitLane[] = [];
    for (const device of config.devices) {
      if (device.kind !== "amplifier" || device.circuit?.model.kind !== "custom" || device.active_model !== "circuit") continue;
      const circuit = JSON.stringify(device.circuit.model);
      seen.add(device.id);
      // An edit that rebuilds the circuit clears the latch.
      if (this.latched.has(device.id) && this.latched.get(device.id) !== circuit) this.latched.delete(device.id);
      const start = this.started.get(device.id);
      if (!start || start.circuit !== circuit) this.started.set(device.id, { circuit, at: now });
      else if (this.enabled && !this.done.has(device.id) && now - start.at >= this.afterMs) {
        this.done.add(device.id);
        this.latched.set(device.id, circuit);
      }
      const muted = this.latched.has(device.id);
      for (let at = 0; at < device.channels.count; at++) {
        const channel = device.channels.first + at;
        const lane = { device: device.id, channel, muted, revision: revision(device.id) };
        lanes.push(muted ? { ...lane, reason: at === 0 ? "repeated_fault" : "other_channel" } : lane);
      }
    }
    for (const id of this.started.keys()) if (!seen.has(id)) this.started.delete(id);
    return lanes;
  }

  /** `harmonics_custom_reset`: clears every latch; the number of devices that were latched. */
  reset(): number {
    const count = this.latched.size;
    this.latched.clear();
    return count;
  }
}

export const mockCustomFaults = new MockCustomFaults();

/** The config with each custom circuit reduced to its topology: equal for a value-only edit. */
function valueFree(config: HarmonicsConfig): string {
  return JSON.stringify({
    ...config,
    devices: config.devices.map((device) => device.kind === "amplifier" && device.circuit?.model.kind === "custom"
      ? { ...device, circuit: { ...device.circuit, model: customTopology(device.circuit.model),
          rebuild: device.circuit.model.parts.map((p) => [p.kind === "jfet" ? p.model : null, "overrides" in p ? p.overrides : null]),
        } } : device),
  });
}

/** The custom devices whose circuit differs between two configs. */
function changedCustom(before: HarmonicsConfig, after: HarmonicsConfig): string[] {
  const old = new Map(before.devices.map((device) => [device.id, JSON.stringify(device)]));
  return after.devices.filter((device) => device.kind === "amplifier" && device.circuit?.model.kind === "custom" && old.get(device.id) !== JSON.stringify(device))
    .map((device) => device.id);
}

/**
 * Live custom circuit edits (`Status.custom_circuit_edit`): a value-only
 * `set_harmonics` of a playing custom circuit replies at once; the latest
 * one is admitted after `delayMs` and then applied or refused. Values
 * outside the file's ranges, and the gate stand-in (a tube cathode resistor
 * under 500 Ω), are refused and leave the old values playing.
 */
class MockCustomLive {
  edit: CustomCircuitEdit | undefined;
  private requested = 0;
  private applied = 0;
  private revisions = new Map<string, number>();
  private timer: ReturnType<typeof setTimeout> | null = null;

  constructor(private readonly delayMs = 700) {}

  /** Whether `next` is a live edit of `current`: DSP on, no A/B pair, only custom circuit values changed. */
  accepts(current: HarmonicsConfig | null | undefined, next: HarmonicsConfig | null, dspOn: boolean, ab: boolean): boolean {
    if (!dspOn || ab || !current?.enabled || !next?.enabled) return false;
    return changedCustom(current, next).length > 0 && valueFree(current) === valueFree(next);
  }

  /** Accepts the edit; `commit` installs it later, unless a newer one replaces it first. */
  submit(next: HarmonicsConfig, outputRate: number, current: () => HarmonicsConfig | null | undefined, commit: (config: HarmonicsConfig) => void, emit: () => void) {
    this.requested += 1;
    const revision = this.requested;
    this.edit = { requested: revision, applied: this.applied, state: "pending" };
    if (this.timer) clearTimeout(this.timer);
    this.timer = setTimeout(() => {
      this.timer = null;
      const before = current();
      const devices = before ? changedCustom(before, next) : [];
      for (const id of devices) {
        const device = next.devices.find((item) => item.id === id);
        if (device?.kind !== "amplifier" || device.circuit?.model.kind !== "custom") continue;
        const reason = customConfigProblem({ ...next, devices: [device] }) ??
          gateRefusal(device.circuit.model, "", customSolverRateHz(device.circuit.solver_rate, outputRate))[0]?.message;
        if (reason) {
          this.edit = { requested: this.requested, applied: this.applied, state: "refused", device: id, reason };
          emit();
          return;
        }
      }
      this.applied = revision;
      for (const id of devices) this.revisions.set(id, revision);
      this.edit = { requested: this.requested, applied: revision, state: "applied", swap: "crossfade" };
      commit(next);
    }, this.delayMs);
    emit();
  }

  /** A `set_harmonics` that rebuilds: the lanes start from the config again. */
  rebuilt() {
    this.revisions.clear();
  }

  /** Whether an edit is still being admitted (readouts are stale). */
  pending(): boolean {
    return this.edit?.state === "pending";
  }

  revision = (device: string) => this.revisions.get(device) ?? 0;
}

export const mockCustomLive = new MockCustomLive();

/** Readouts of `config`'s custom circuits in Physical mode. */
export function mockCustomReadouts(config: HarmonicsConfig, outputRate: number): CustomCircuitReadout[] {
  return config.devices.flatMap((device) => {
    if (device.kind !== "amplifier" || device.circuit?.model.kind !== "custom" || device.active_model !== "circuit") return [];
    const peak = device.outputs[0]?.nominal_peak_v ?? 1;
    // Seeded by the circuit, so values move with edits and repeat without them.
    const seed = [...JSON.stringify(device.circuit.model)].reduce((sum, char) => (sum * 31 + char.charCodeAt(0)) % 9973, 7) / 9973;
    const point = (input_dbfs: number, freq_hz: number) => {
      const drive = 10 ** (input_dbfs / 20);
      const signed = Array.from({ length: 14 }, (_, at) => {
        const order = at + 2;
        const level = (0.02 + 0.03 * seed) * drive ** (order - 1) / order ** 2.2;
        return (order % 2 === 0 ? 1 : -1) * level;
      }) as CustomCircuitReadout["signed"][number]["signed"];
      return { input_dbfs, freq_hz, signed };
    };
    return [{
      device: device.id,
      solver_rate_hz: customSolverRateHz(device.circuit.solver_rate, outputRate),
      ceiling_v: peak * 1.62 * 1.25,
      rest_v: 0.002 * seed,
      signed: [point(0, 1000), point(-18, 1000), point(0, 40), point(-18, 40)],
      solver: { full: 48_000, halves: Math.round(120 * seed), failed: 0, skipped: 0, faults: 0, mean_evals: 2.1 + seed, max_evals: 9 },
      internal_meters: CUSTOM_TEXT.meters,
    }];
  });
}
