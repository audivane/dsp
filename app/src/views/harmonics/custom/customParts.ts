// Part rows for a custom circuit, in the shape the assembly editor uses
// (PartDefinition and CircuitField), plus connectivity and gate text.

import type { CustomGate, CustomPart, CustomResponse } from "../../../api/generated";
import {
  CUSTOM_VALUE_KEYS, CUSTOM_VALUE_LIMITS, partValues, swapModels, type CustomPartKind, type CustomPartValues, type CustomValueKey,
} from "../../../lib/harmonics/customCircuit";
import type { CircuitField, PartDefinition } from "../../../lib/harmonics/harmonicsCircuitAssembly";
import { formatSi } from "../../../lib/format";

export const KIND_LABELS: Record<CustomPartKind, string> = {
  resistor: "Resistor", capacitor: "Capacitor", inductor: "Inductor", voltage_source: "DC supply", current_source: "Current source",
  pot: "Pot", diode: "Diode", triode: "Triode", pentode: "Pentode", bjt: "Bipolar transistor", mosfet: "MOSFET", jfet: "JFET",
  output_transformer: "Output transformer",
};

const PIN_LABELS: Record<string, string> = {
  a: "End A", b: "End B", plus: "Plus", minus: "Minus", from: "From", to: "To", top: "Top", wiper: "Wiper", bottom: "Bottom",
  anode: "Anode", cathode: "Cathode", plate: "Plate", grid: "Grid", screen: "Screen", collector: "Collector", base: "Base",
  emitter: "Emitter", drain: "Drain", gate: "Gate", source: "Source", rail: "Rail", out: "Secondary",
};

export const MODEL_LABELS: Record<string, string> = {
  high_mu: "High mu", medium_mu: "Medium mu", low_mu_power: "Low mu power", otl_mu2: "OTL mu 2",
  silicon: "Silicon", tube: "Tube rectifier", pp_pentode: "Power pentode",
  small_n: "Small NPN", small_p: "Small PNP", driver_n: "Driver NPN", driver_p: "Driver PNP", power_n: "Power NPN", power_p: "Power PNP",
  jfet_n: "N-channel JFET", jfet_p: "P-channel JFET", j113_v1: "J113 v1",
  class_a_n: "Class A N-channel", class_a_p: "Class A P-channel", se_4k8: "SE 4.8 kΩ",
};

/** `r1` to `R1`, `vb` to `Vb`. */
export function displayId(id: string): string {
  return id.charAt(0).toUpperCase() + id.slice(1);
}

/** A field over one SI value, shown in `unit` (`scale` SI units each). */
export type CustomField = CircuitField & { key: CustomValueKey | "model"; scale: number };
export type CustomPartDefinition = Omit<PartDefinition, "fieldDefinitions"> & { part: CustomPart; fieldDefinitions: readonly CustomField[] };

const UNIT_SCALES: Record<CustomValueKey, readonly [number, string][]> = {
  ohm: [[1e6, "MΩ"], [1e3, "kΩ"], [1, "Ω"]],
  farad: [[1e-3, "mF"], [1e-6, "µF"], [1e-9, "nF"], [1e-12, "pF"]],
  henry: [[1, "H"], [1e-3, "mH"], [1e-6, "µH"]],
  volts: [[1, "V"]],
  amps: [[1, "A"], [1e-3, "mA"]],
  fraction: [[1, ""]],
};

const FIELD_LABELS: Record<CustomValueKey, string> = {
  ohm: "Resistance", farad: "Capacitance", henry: "Inductance", volts: "Voltage", amps: "Current", fraction: "Wiper position",
};

/** The slider range around the imported value: a decade each way for sizes, half again for supplies, within the file's limits. */
function range(key: CustomValueKey, imported: number): [number, number] {
  const legal = CUSTOM_VALUE_LIMITS[key];
  if (key === "fraction") return [0, 1];
  if (key === "volts" || key === "amps") {
    if (imported === 0) return key === "volts" ? [-10, 10] : [-0.01, 0.01];
    const ends = [imported * 0.5, imported * 1.5].sort((a, b) => a - b);
    return [Math.max(legal.min, ends[0]), Math.min(legal.max, ends[1])];
  }
  return [Math.max(legal.min, imported / 10), Math.min(legal.max, imported * 10)];
}

function field(key: CustomValueKey, imported: number): CustomField {
  const magnitude = Math.abs(imported);
  const [scale, unit] = UNIT_SCALES[key].find(([scale]) => magnitude >= scale * 0.9995) ?? UNIT_SCALES[key].at(-1)!;
  const [min, max] = range(key, imported);
  return { id: key, key, label: FIELD_LABELS[key], unit: unit || undefined, min: min / scale, max: max / scale, scale };
}

/** A part as an editor row, its ranges around `imported` (the part as imported, or as it is). */
export function customPartDefinition(part: CustomPart, imported: CustomPart = part): CustomPartDefinition {
  const values = partValues(imported.kind === part.kind ? imported : part);
  const fields: CustomField[] = [];
  for (const key of CUSTOM_VALUE_KEYS) {
    const value = values[key] ?? (part as Record<string, unknown>)[key];
    if (typeof value === "number") fields.push(field(key, value));
  }
  const swap = swapModels(part);
  if (swap) fields.push({ id: "model", key: "model", label: "Model", scale: 1, options: swap.map((value) => ({ value, label: MODEL_LABELS[value] ?? value })) });
  return { id: part.id, label: `${displayId(part.id)} ${KIND_LABELS[part.kind]}`, fields: fields.map((f) => f.id), fieldDefinitions: fields, part };
}

/** A part's value for a field, in the field's display unit. */
export function fieldValue(part: CustomPart, field: CustomField): unknown {
  const value = (part as Record<string, unknown>)[field.key];
  return typeof value === "number" ? value / field.scale : value;
}

/** A display value back to SI. */
export function siValue(field: CustomField, value: unknown): CustomPartValues {
  if (field.key === "model") return typeof value === "string" ? { model: value } : {};
  return typeof value === "number" ? { [field.key]: value * field.scale } : {};
}

/** The read-only model of a part whose model changes only in the file. */
export function fixedModel(part: CustomPart): string | undefined {
  if (!("model" in part) || swapModels(part)) return undefined;
  return MODEL_LABELS[part.model] ?? part.model;
}

/** `100 kΩ`, `High mu`. */
export function partSummary(part: CustomPart): string {
  if (part.kind === "output_transformer" && "plate_right" in part.pins) return "Center-tapped";
  const values = partValues(part);
  return [
    values.ohm !== undefined ? formatSi(values.ohm, "Ω") : undefined,
    values.farad !== undefined ? formatSi(values.farad, "F") : undefined,
    values.henry !== undefined ? formatSi(values.henry, "H") : undefined,
    values.volts !== undefined ? formatSi(values.volts, "V") : undefined,
    values.amps !== undefined ? formatSi(values.amps, "A") : undefined,
    values.fraction !== undefined ? `wiper ${Number(values.fraction.toFixed(3))}` : undefined,
    values.model !== undefined ? MODEL_LABELS[values.model] ?? values.model : undefined,
  ].filter(Boolean).join(", ");
}

/** `Plate p, Grid g, Cathode k`. */
export function pinList(part: CustomPart): { pin: string; label: string; node: string }[] {
  return Object.entries(part.pins).map(([pin, node]) => ({ pin, label: PIN_LABELS[pin] ?? pin, node }));
}

const fmtHz = (hz: number) => hz >= 1000 ? `${Number((hz / 1000).toPrecision(3))} kHz` : `${Number(hz.toPrecision(3))} Hz`;
const fmtDbGain = (gain: number) => `${gain >= 1 ? "+" : "−"}${Math.abs(20 * Math.log10(gain)).toFixed(1)} dB`;

/** "Peak gain +28.2 dB at 4.2 Hz, 6.2 V sweep peak (192 kHz)". */
export function responseText(response: CustomResponse): string {
  return `Peak gain ${fmtDbGain(response.gain)} at ${fmtHz(response.hz)}, ${formatSi(Math.max(response.peak_v, response.sweep_peak_v), "V")} peak in the sweep (${response.solver_rate_hz / 1000} kHz)`;
}

/** The gate's verdict in a line. */
export function gateText(gate: CustomGate): string {
  switch (gate.state) {
    case "not_run": return "Not checked: the deck did not build.";
    case "refused": return `Refused at ${gate.solver_rate_hz / 1000} kHz.`;
    case "admitted": return `Admitted at ${gate.solver_rate_hz / 1000} kHz.`;
  }
}
