// The harmonics stage's output stage (crates/protocol/src/output_stage.rs):
// ranges, the built-in presets and loads, the editor's comparisons, and the
// circuit's response (the mock's readout and quick checks).

import outputStageData from "../../../../crates/protocol/catalog/harmonics_output_stages.json";
import loadData from "../../../../crates/protocol/catalog/harmonics_loads.json";
import type { ImpedanceCurve, LoadPreset, LoadRef, OutputStage, OutputStagePreset } from "../../api/types";

export const OUTPUT_STAGE_PRESETS = outputStageData as unknown as OutputStagePreset[];
export const LOAD_PRESETS = loadData as unknown as LoadPreset[];

export const OUTPUT_SOURCE_OHM = { min: 0, max: 1000 } as const;
export const OUTPUT_NOMINAL_OHM = { min: 1, max: 1000 } as const;
export const OUTPUT_LOW_HZ = { min: 1, max: 200 } as const;
/** Global feedback around the transformer, dB. */
export const OUTPUT_FEEDBACK_DB = { min: 0, max: 40 } as const;
export const OUTPUT_HIGH_HZ = { min: 5000, max: 500000 } as const;
export const OUTPUT_Q = { min: 0.3, max: 5 } as const;
export const IMPEDANCE_MAX_NAME = 120;
/** The speaker load: what a hand-built output stage drives when it names none (a built-in stage drives its preset's `default_load`). */
export const DEFAULT_LOAD = "ported_2way_8";
/** What a freshly switched-on transformer or resonance starts at. */
export const NEW_LOW_HZ = 15;
export const NEW_HIGH = { hz: 40000, q: 0.7 } as const;

export function maxQ(s: Pick<OutputStage, "source_ohm" | "nominal_ohm">): number {
  const rs = s.source_ohm;
  const r = s.nominal_ohm;
  if (rs <= 0) return OUTPUT_Q.max;
  return Math.min(OUTPUT_Q.max, Math.sqrt((rs + r) / (4 * rs)));
}

/** The stage with its resonance's Q held within `maxQ` (after the output impedance or the tap changes). */
export function clampQ(s: OutputStage): OutputStage {
  if (!s.high) return s;
  const top = maxQ(s);
  // Rounded down to the slider's step, so the value stays valid.
  const q = Math.max(OUTPUT_Q.min, Math.min(s.high.q, Math.floor(top * 1000) / 1000));
  return q === s.high.q ? s : { ...s, high: { ...s.high, q } };
}

export function outputStagePreset(id: string | undefined, presets: readonly OutputStagePreset[] = OUTPUT_STAGE_PRESETS): OutputStagePreset | undefined {
  return id ? presets.find((p) => p.id === id) : undefined;
}

export function loadPreset(id: string, loads: readonly LoadPreset[] = LOAD_PRESETS): LoadPreset | undefined {
  return loads.find((l) => l.id === id);
}

/** A stage from a preset, on, driving `load` (the one the stage had). */
export function stageFromPreset(p: OutputStagePreset, load?: LoadRef): OutputStage {
  const s: OutputStage = { ...structuredClone(p.stage), enabled: true, preset: p.id };
  delete s.load;
  if (load) s.load = structuredClone(load);
  return s;
}

/** The fields that shape the response (not on/off, preset or load). */
/** The stage's display name: its preset's, else "Custom". */
export function outputStageName(s: OutputStage, presets: readonly OutputStagePreset[] = OUTPUT_STAGE_PRESETS): string {
  return outputStagePreset(s.preset, presets)?.name ?? s.preset ?? "Custom output stage";
}

/** The archetype a stage drives when it names no load: its preset's default, else `DEFAULT_LOAD`. */
export function defaultLoad(s: OutputStage, presets: readonly OutputStagePreset[] = OUTPUT_STAGE_PRESETS): string {
  return outputStagePreset(s.preset, presets)?.default_load ?? DEFAULT_LOAD;
}

/** The load a stage drives, with its default. */
export function stageLoad(s: OutputStage, presets: readonly OutputStagePreset[] = OUTPUT_STAGE_PRESETS): LoadRef {
  return s.load ?? { kind: "archetype", id: defaultLoad(s, presets) };
}

/** The load's display name. */
export function loadName(load: LoadRef, loads: readonly LoadPreset[] = LOAD_PRESETS): string {
  if (load.kind === "curve") return load.name || "Imported curve";
  if (load.kind === "resistor") return `Flat (resistor), ${load.ohm} Ω`;
  return loadPreset(load.id, loads)?.name ?? load.id;
}

/** The load's name as the circuit fitter records it (`load_name`). */
export function fitterLoadName(load: LoadRef, loads: readonly LoadPreset[] = LOAD_PRESETS): string {
  if (load.kind === "curve") return load.name;
  if (load.kind === "resistor") return `Flat ${load.ohm} Ω`;
  return loadPreset(load.id, loads)?.name ?? load.id;
}

/** The load's curve (undefined: an archetype this app does not list). */
export function loadCurve(load: LoadRef, loads: readonly LoadPreset[] = LOAD_PRESETS): ImpedanceCurve | undefined {
  if (load.kind === "curve") return { name: load.name, points: load.points };
  if (load.kind === "resistor") return { name: loadName(load), points: [20, 1000, 20000].map((hz) => ({ hz, ohm: load.ohm, deg: 0 })) };
  return loadPreset(load.id, loads)?.curve;
}

/** The built-in loads in the picker's groups. */
export function loadGroups(loads: readonly LoadPreset[] = LOAD_PRESETS): { label: string; loads: LoadPreset[] }[] {
  return [
    { label: "Speakers", loads: loads.filter((l) => l.kind === "speaker") },
    { label: "Headphones", loads: loads.filter((l) => l.kind === "headphone") },
  ].filter((g) => g.loads.length > 0);
}

/** Check a stage as the engine does; the error names the field. */
export function validateOutputStage(s: OutputStage, loads: readonly LoadPreset[] = LOAD_PRESETS): string | null {
  const f = "harmonics.output_stage";
  const fin = (v: number) => typeof v === "number" && Number.isFinite(v);
  if (!fin(s.source_ohm) || s.source_ohm < OUTPUT_SOURCE_OHM.min || s.source_ohm > OUTPUT_SOURCE_OHM.max) return `${f}.source_ohm must be between 0 and 1000 ohms (got ${s.source_ohm})`;
  if (!fin(s.nominal_ohm) || s.nominal_ohm < OUTPUT_NOMINAL_OHM.min || s.nominal_ohm > OUTPUT_NOMINAL_OHM.max) return `${f}.nominal_ohm must be between 1 and 1000 ohms (got ${s.nominal_ohm})`;
  if (s.low_hz !== undefined && s.low_hz !== null) {
    if (!fin(s.low_hz) || s.low_hz < OUTPUT_LOW_HZ.min || s.low_hz > OUTPUT_LOW_HZ.max) return `${f}.low_hz must be between 1 and 200 Hz (got ${s.low_hz})`;
    if (s.source_ohm <= 0) return `${f}.low_hz needs source_ohm above 0 (a transformer has resistance)`;
  }
  if (s.feedback) {
    const fb = s.feedback;
    if (!fin(fb.db) || fb.db < OUTPUT_FEEDBACK_DB.min || fb.db > OUTPUT_FEEDBACK_DB.max) return `${f}.feedback.db must be between 0 and 40 dB (got ${fb.db})`;
    if (!fin(fb.open_loop_low_hz) || fb.open_loop_low_hz < OUTPUT_LOW_HZ.min || fb.open_loop_low_hz > OUTPUT_LOW_HZ.max) return `${f}.feedback.open_loop_low_hz must be between 1 and 200 Hz (got ${fb.open_loop_low_hz})`;
    const corners = coreCornersHz(s);
    if (!corners) return `${f}.feedback needs a transformer (low_hz)`;
    if (corners[0] >= (s.low_hz ?? 0)) return `${f}.feedback.open_loop_low_hz: the network's corner with the closed-loop source (${corners[0].toFixed(2)} Hz) must sit below low_hz`;
  }
  if (s.high) {
    if (!fin(s.high.hz) || s.high.hz < OUTPUT_HIGH_HZ.min || s.high.hz > OUTPUT_HIGH_HZ.max) return `${f}.high.hz must be between 5000 and 500000 Hz (got ${s.high.hz})`;
    const top = maxQ(s);
    if (!fin(s.high.q) || s.high.q < OUTPUT_Q.min || s.high.q > top) return `${f}.high.q must be between 0.3 and ${top.toFixed(3)} with source_ohm ${s.source_ohm} into nominal_ohm ${s.nominal_ohm} (got ${s.high.q})`;
  }
  const load = s.load;
  if (!load) {
    const id = defaultLoad(s);
    return loadPreset(id, loads) ? null : `${f}.load: unknown load archetype "${id}"`;
  }
  if (load.kind === "archetype") return loadPreset(load.id, loads) ? null : `${f}.load: unknown load archetype "${load.id}"`;
  if (load.kind === "resistor") return fin(load.ohm) && load.ohm >= 0.1 && load.ohm <= 100_000 ? null : `${f}.load: resistance must be between 0.1 and 100000 ohms`;
  if (load.name.length > IMPEDANCE_MAX_NAME) return `${f}.load: name holds at most ${IMPEDANCE_MAX_NAME} characters`;
  const n = load.points.length;
  if (n < 3 || n > 2000) return `${f}.load: points must hold 3 to 2000 points (got ${n})`;
  let last = 0;
  for (const [i, p] of load.points.entries()) {
    if (!fin(p.hz) || p.hz < 1 || p.hz > 200000) return `${f}.load: points[${i}].hz must be between 1 and 200000 Hz (got ${p.hz})`;
    if (p.hz <= last) return `${f}.load: points[${i}].hz must be above the point before it`;
    last = p.hz;
    if (!fin(p.ohm) || p.ohm < 0.1 || p.ohm > 100000) return `${f}.load: points[${i}].ohm must be between 0.1 and 100000 ohms (got ${p.ohm})`;
    if ((p.deg !== undefined) !== (load.points[0].deg !== undefined)) return `${f}.load: either every point has a phase or none has`;
  }
  if (load.points[0].hz > 20 || load.points[n - 1].hz < 20000) return `${f}.load: points must reach from 20 Hz to 20000 Hz`;
  return null;
}

// ---------------------------------------------------------------- circuit

type C = [number, number];
const add = (a: C, b: C): C => [a[0] + b[0], a[1] + b[1]];
const mul = (a: C, b: C): C => [a[0] * b[0] - a[1] * b[1], a[0] * b[1] + a[1] * b[0]];
const div = (a: C, b: C): C => {
  const d = b[0] * b[0] + b[1] * b[1];
  return [(a[0] * b[0] + a[1] * b[1]) / d, (a[1] * b[0] - a[0] * b[1]) / d];
};
const par = (a: C, b: C): C => div(mul(a, b), add(a, b));
const abs = (a: C) => Math.hypot(a[0], a[1]);

/**
 * The transformer core's corners `[f_core, f_open]`, as
 * `OutputStage::core_corners_hz`: without feedback both are `low_hz`; with
 * it the core turns at the network's corner with the closed-loop source,
 * `f_open` against the open-loop one (null: no transformer).
 */
export function coreCornersHz(s: OutputStage): [number, number] | null {
  if (s.low_hz === undefined || s.low_hz === null) return null;
  if (!s.feedback) return [s.low_hz, s.low_hz];
  const r = s.nominal_ohm;
  const k = Math.pow(10, s.feedback.db / 20);
  const par = (a: number) => (a * r) / (a + r);
  const fo = s.feedback.open_loop_low_hz;
  return [(fo * par(s.source_ohm)) / par(s.source_ohm * k), fo];
}

/** The element values (SI units), as `OutputStage::elements` (`loopHp`: the feedback loop's own bass roll-off, Hz). */
export function outputElements(s: OutputStage): { rs: number; lp: number | null; ls: number; c: number; loopHp: number | null } {
  const rs = s.source_ohm;
  const r = s.nominal_ohm;
  let lp: number | null = null;
  let loopHp: number | null = null;
  if (s.low_hz !== undefined && s.low_hz !== null) {
    if (s.feedback) {
      const ro = rs * Math.pow(10, s.feedback.db / 20);
      lp = (ro * r) / (ro + r) / (2 * Math.PI * s.feedback.open_loop_low_hz);
      const fn = (rs * r) / (rs + r) / (2 * Math.PI * lp);
      const fc = s.low_hz;
      loopHp = Math.sqrt(Math.max(0, (2 * fc ** 4) / (fc * fc + fn * fn) - fc * fc));
    } else lp = (rs * r) / (rs + r) / (2 * Math.PI * s.low_hz);
  }
  if (!s.high) return { rs, lp, ls: 0, c: 0, loopHp };
  const w0 = 2 * Math.PI * s.high.hz;
  const p = (rs + r) / (r * w0 * w0);
  const sum = (rs + r) / (w0 * s.high.q);
  let c: number;
  if (rs > 0) {
    const disc = Math.max(0, sum * sum - 4 * rs * r * p);
    c = (sum - Math.sqrt(disc)) / (2 * rs * r);
  } else c = p / sum;
  return { rs, lp, ls: p / c, c, loopHp };
}

/** The curve's impedance at `f` (log-frequency interpolation of ln|Z| and phase; held past its ends; no phase given: resistive). */
export function curveImpedance(curve: ImpedanceCurve, f: number): C {
  const pts = curve.points;
  let mag: number;
  let deg: number;
  if (f <= pts[0].hz) {
    mag = pts[0].ohm;
    deg = pts[0].deg ?? 0;
  } else if (f >= pts[pts.length - 1].hz) {
    const p = pts[pts.length - 1];
    mag = p.ohm;
    deg = p.deg ?? 0;
  } else {
    let i = 1;
    while (pts[i].hz < f) i++;
    const a = pts[i - 1];
    const b = pts[i];
    const t = Math.log(f / a.hz) / Math.log(b.hz / a.hz);
    mag = Math.exp(Math.log(a.ohm) + t * (Math.log(b.ohm) - Math.log(a.ohm)));
    deg = (a.deg ?? 0) + t * ((b.deg ?? 0) - (a.deg ?? 0));
  }
  const th = (deg * Math.PI) / 180;
  return [mag * Math.cos(th), mag * Math.sin(th)];
}

/** The circuit at `f`: `H = V_load / V_s` and the output impedance the load sees. */
export function circuitAt(s: OutputStage, zl: C, f: number): { h: C; zout: C } {
  const e = outputElements(s);
  const w = 2 * Math.PI * f;
  const BIG: C = [1e30, 0];
  const zc: C = e.c > 0 ? [0, -1 / (w * e.c)] : BIG;
  const zls: C = [0, w * e.ls];
  const zlp: C = e.lp !== null ? [0, w * e.lp] : BIG;
  const zb = e.c > 0 ? par(zl, zc) : zl;
  const za1 = add(zls, zb);
  const za = e.lp !== null ? par(za1, zlp) : za1;
  const rs: C = [e.rs, 0];
  let h = mul(div(za, add(rs, za)), div(zb, za1));
  if (e.loopHp !== null && e.loopHp > 0) h = mul(h, div([0, f], [e.loopHp, f]));
  const src = e.lp !== null && e.rs > 0 ? par(rs, zlp) : rs;
  const zo1 = add(src, zls);
  const zout = e.c > 0 ? par(zo1, zc) : zo1;
  return { h, zout };
}

/** Log-spaced frequencies, `n` from `lo` to `hi`. */
export function logFreqs(lo: number, hi: number, n: number): number[] {
  return Array.from({ length: n }, (_, i) => lo * Math.pow(hi / lo, i / (n - 1)));
}

/**
 * The circuit's response over `freqs`: dB normalised by its log mean over
 * 200 Hz to 5 kHz (that mean is `referenceDb`), the load and the output
 * impedance it sees.
 */
export function circuitResponse(s: OutputStage, curve: ImpedanceCurve, freqs: readonly number[]): { db: number[]; referenceDb: number; loadOhm: number[]; loadDeg: number[]; sourceOhm: number[] } {
  const raw: number[] = [];
  const loadOhm: number[] = [];
  const loadDeg: number[] = [];
  const sourceOhm: number[] = [];
  for (const f of freqs) {
    const zl = curveImpedance(curve, f);
    const { h, zout } = circuitAt(s, zl, f);
    raw.push(20 * Math.log10(Math.max(1e-12, abs(h))));
    loadOhm.push(abs(zl));
    loadDeg.push((Math.atan2(zl[1], zl[0]) * 180) / Math.PI);
    sourceOhm.push(abs(zout));
  }
  const mid = logFreqs(200, 5000, 64).map((f) => 20 * Math.log10(Math.max(1e-12, abs(circuitAt(s, curveImpedance(curve, f), f).h))));
  const referenceDb = mid.reduce((a, b) => a + b, 0) / mid.length;
  return { db: raw.map((v) => v - referenceDb), referenceDb, loadOhm, loadDeg, sourceOhm };
}

/** `nominal_ohm / |Z_out(1 kHz)|` (null: no output impedance). */
export function dampingFactor(s: OutputStage): number | null {
  if (s.source_ohm <= 0) return null;
  return s.nominal_ohm / abs(circuitAt(s, [s.nominal_ohm, 0], 1000).zout);
}
