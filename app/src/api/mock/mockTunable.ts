// The mock engine's tunable cascade (`FilterDesign` kind `tunable_cascade`):
// the bounds of `check.rs` with their indexed paths and messages, the ratio
// rule (one x2 row per doubling), the stage refusals the engine's design
// makes (a Kaiser row over 1,023 taps, an elliptic or inverse Chebyshev
// order too low for its band), the pin notes, and a plausible response: each
// row a smooth low-pass at its own rate, the list their product. Mock only:
// the engine designs and scans the real filters (`design/tunable`). Unlike
// the engine before its runtime, the mock plays every list.

import type { DesignCheck, DesignPlan, FieldError, FilterPhase, RateNote, RateRatio, TunableReport, TunableStage } from "../types";
import { modelPreset } from "./model";
import {
  FIXED_IMAGE_WARN_DB,
  KAISER_MAX_TAPS,
  PIN_FRACTION,
  TUNABLE_MAX_STAGES,
  TUNABLE_ORDER,
  TUNABLE_PASSBAND_END,
  TUNABLE_PASSBAND_END_HZ,
  TUNABLE_RIPPLE_DB,
  TUNABLE_STOP_DB,
  kaiserTaps,
  lowestPassEdge,
  passEdge,
  rowPhase,
  stageInputRate,
  weakestRequest,
  type TunableDesign,
} from "../../lib/upsampling/tunableCascade";
import type { MockCheckContext } from "./mockDesignCheck";

/** The depth each fixed recipe's x2 stage reaches in the mock, dB. The
 *  fixed inverse Chebyshev is shallow so the mixed-list note can be seen. */
const FIXED_DEPTH_DB: Record<string, number> = { fir: 110, fir_minimum: 110, fir_asymmetric: 105, frequency_sampled: 125, elliptic: 100, inverse_chebyshev: 55 };
/** A fixed stage's own delay, samples at its output rate. */
const FIXED_DELAY: Record<string, number> = { fir: 127, fir_minimum: 8, fir_asymmetric: 60, frequency_sampled: 256, elliptic: 6, inverse_chebyshev: 8 };
const FIXED_TAPS: Record<string, number> = { fir: 255, fir_minimum: 255, fir_asymmetric: 255, frequency_sampled: 512, elliptic: 0, inverse_chebyshev: 0 };

const fail = (errors: FieldError[], path: string, message: string) => errors.push({ path: `design.${path}`, message });

function range(errors: FieldError[], path: string, v: number, [lo, hi]: [number, number]) {
  if (!Number.isFinite(v)) fail(errors, path, `must be finite (got ${v})`);
  else if (!(v >= lo && v <= hi)) fail(errors, path, `must be between ${lo} and ${hi} (got ${v})`);
}

/** `check::tunable`: every row's bounds. */
export function tunableFieldErrors(d: TunableDesign): FieldError[] {
  const errors: FieldError[] = [];
  const n = d.stages.length;
  if (!(n >= 1 && n <= TUNABLE_MAX_STAGES)) fail(errors, "stages", `needs 1 to ${TUNABLE_MAX_STAGES} x2 stages, one per doubling of the rate (got ${n})`);
  d.stages.forEach((row, i) => {
    const p = (f: string) => `stages[${i}].${f}`;
    if (row.type === "fixed") return;
    if (row.type !== "kaiser") {
      if (!(Number.isInteger(row.order) && row.order >= TUNABLE_ORDER[0] && row.order <= TUNABLE_ORDER[1])) fail(errors, p("order"), `must be between ${TUNABLE_ORDER[0]} and ${TUNABLE_ORDER[1]} (got ${row.order})`);
      range(errors, p("ripple_db"), row.ripple_db, TUNABLE_RIPPLE_DB);
    }
    range(errors, p("passband_end"), row.passband_end, TUNABLE_PASSBAND_END);
    if (row.passband_end_hz != null) range(errors, p("passband_end_hz"), row.passband_end_hz, TUNABLE_PASSBAND_END_HZ);
    range(errors, p("stop_db"), row.stop_db, TUNABLE_STOP_DB);
  });
  return errors;
}

/** The elliptic order a band needs: the classic nome formula on prewarped edges. */
function ellipticOrder(k: number, d: number): number {
  const kp = Math.sqrt(1 - k * k);
  const q0 = (0.5 * (1 - Math.sqrt(kp))) / (1 + Math.sqrt(kp));
  const q = q0 + 2 * q0 ** 5 + 15 * q0 ** 9 + 150 * q0 ** 13;
  return Math.log10(16 * d) / Math.log10(1 / q);
}

/** The inverse Chebyshev order a band needs. */
const invChebOrder = (k: number, d: number) => Math.acosh(Math.sqrt(d)) / Math.acosh(1 / k);

/**
 * Where an IIR row's stopband starts at its order, as a fraction of its
 * input Nyquist (the engine's `StopEdge`): the lowest edge whose band the
 * order reaches. Past 1 the row refuses.
 */
export function iirStopEdge(row: Extract<TunableStage, { type: "elliptic" | "inverse_chebyshev" }>, pass: number): number {
  const d = (10 ** ((row.stop_db + 1) / 10) - 1) / (10 ** (row.ripple_db / 10) - 1);
  const need = (s: number) => {
    const k = Math.tan((Math.PI * pass) / 4) / Math.tan((Math.PI * s) / 4);
    return row.type === "elliptic" ? ellipticOrder(k, d) : invChebOrder(k, d);
  };
  let lo = pass + 1e-6;
  let hi = 1.999;
  if (need(hi) > row.order) return 2;
  for (let i = 0; i < 60; i++) {
    const mid = (lo + hi) / 2;
    if (need(mid) > row.order) lo = mid;
    else hi = mid;
  }
  return hi;
}

/** What one row is from a stage whose input runs at `rate`: edges (fractions of its input Nyquist), depth, taps, delay. */
interface StageModel {
  pass: number;
  stop: number;
  depth: number;
  taps: number;
  /** Samples at the stage's output rate. */
  delay: number;
  row: TunableStage;
}

function stageModel(row: TunableStage, rate: number): StageModel {
  const pass = passEdge(row, rate).edge;
  switch (row.type) {
    case "fixed":
      return { pass, stop: 1, depth: FIXED_DEPTH_DB[row.stage] ?? 100, taps: FIXED_TAPS[row.stage] ?? 0, delay: FIXED_DELAY[row.stage] ?? 8, row };
    case "kaiser": {
      const taps = kaiserTaps(pass, row.stop_db);
      return { pass, stop: 1, depth: row.stop_db, taps, delay: row.phase === "linear" ? (taps - 1) / 2 : Math.max(2, taps / 24), row };
    }
    default:
      return { pass, stop: iirStopEdge(row, pass), depth: row.stop_db, taps: 0, delay: Math.max(2, 0.6 * row.order / Math.max(0.05, 1 - pass)), row };
  }
}

/** The engine's stage refusals of row `i` (rate independent but for a pin), as (path, message). */
function stageRefusal(row: TunableStage, i: number, rate: number): [string, string] | null {
  const n = i + 1;
  const m = stageModel(row, rate);
  if (row.type === "kaiser" && m.taps > KAISER_MAX_TAPS) {
    return [`design.stages[${i}].passband_end`, `Stage ${n} exceeds ${KAISER_MAX_TAPS} taps (${m.taps} needed for ${row.stop_db} dB from ${m.pass} of its input Nyquist). Widen the transition or lower the depth.`];
  }
  if ((row.type === "elliptic" || row.type === "inverse_chebyshev") && m.stop > 1) {
    return [`design.stages[${i}].order`, `Stage ${n} needs a higher order or a lower passband end: at order ${row.order} its ${row.stop_db} dB stopband starts at ${Math.min(m.stop, 2).toFixed(3)} of its input Nyquist, past the Nyquist`];
  }
  return null;
}

/** Why the list does not build from `rate` at `r`, as (path, message), or null. */
function refusal(d: TunableDesign, rate: number, r: RateRatio): [string, string] | null {
  const ratio = r.down === 1 ? `x${r.up}` : `${r.up}/${r.down}`;
  if (r.down !== 1) return ["design.rates", `the design does not run at ${ratio}: it needs an integer upsampling ratio`];
  const n = Math.log2(r.up);
  if (!(Number.isInteger(n) && n >= 1 && n <= TUNABLE_MAX_STAGES)) return ["design.rates", `the design does not run at ${ratio}: it needs a power-of-two ratio from x2 to x64`];
  if (d.stages.length !== n) return ["design.stages", `${ratio} takes ${n} x2 stages, one per doubling; the list has ${d.stages.length}`];
  for (let i = 0; i < d.stages.length; i++) {
    const s = stageRefusal(d.stages[i], i, stageInputRate(rate, i));
    if (s) return s;
  }
  return null;
}

/** `tunable::notes`: each pin that does not fit its stage from `rate`. */
function pinNotes(d: TunableDesign, rate: number): string[] {
  const out: string[] = [];
  d.stages.forEach((row, i) => {
    const { edge, misfit } = passEdge(row, stageInputRate(rate, i));
    if (misfit !== null) out.push(`at ${rate} Hz, stage ${i + 1}'s pinned passband end comes to ${misfit.toFixed(3)} of its input Nyquist, outside ${PIN_FRACTION[0]} to ${PIN_FRACTION[1]}: it ends at ${edge} of the Nyquist instead`);
  });
  return out;
}

/**
 * `tunable::report`: the engine's account of the designed list from `rate`
 * (none for rows that are one fixed recipe, its preset). The achieved depth
 * is the shallowest row's, at that row's stop edge.
 */
export function tunableReport(d: TunableDesign, rate: number): TunableReport | undefined {
  if (modelPreset(d) !== null || d.stages.length === 0) return undefined;
  const models = d.stages.map((row, i) => stageModel(row, stageInputRate(rate, i)));
  const image_stage = models.reduce((w, m, i) => (m.depth < models[w].depth ? i : w), 0);
  const image_db = models[image_stage].depth;
  const image_hz = Math.max(rate / 2, (Math.min(models[image_stage].stop, 1.98) * stageInputRate(rate, image_stage)) / 2);
  const requested = weakestRequest(d);
  const pass = lowestPassEdge(d, rate);
  const rowRipple = (row: TunableStage) => (row.type === "elliptic" || row.type === "inverse_chebyshev" ? row.ripple_db : 0.001);
  const peak = (m: StageModel) => (m.taps > 0 ? 1.1 : 1.6);
  const delay = tunableMockDesign(d, rate, 0).latency;
  const fixed = d.stages.some((s) => s.type === "fixed");
  return {
    requested_db: requested?.db,
    requested_stage: requested?.stage,
    image_db,
    image_hz,
    image_stage,
    pass_hz: pass.hz,
    pass_dev_db: d.stages.reduce((sum, row) => sum + rowRipple(row), 0),
    pass_stage: pass.stage,
    bounded_peak_db: Math.max(...models.map(peak)) + 0.2 * (models.length - 1),
    delay_frames: delay,
    span_frames: delay * 4,
    image_warning:
      fixed && image_db < FIXED_IMAGE_WARN_DB
        ? `the images reach -${image_db.toFixed(1)} dB at ${Math.round(image_hz)} Hz, above -${FIXED_IMAGE_WARN_DB} dB: stage ${image_stage + 1}'s fixed filter is shallow there`
        : undefined,
    notes: pinNotes(d, rate),
    stages: models.map((m, i) => ({
      input_rate: stageInputRate(rate, i),
      order: m.row.type === "elliptic" || m.row.type === "inverse_chebyshev" ? m.row.order : m.taps > 0 ? m.taps - 1 : 8,
      ...(m.taps > 0 ? { taps: m.taps } : {}),
      passband_end: m.pass,
      pass_dev_db: rowRipple(m.row),
      stop_edge: Math.min(m.stop, 1),
      stop_db: m.depth,
      bounded_peak_db: peak(m),
    })),
  };
}

/** A plan: each row's work at its own output rate (FIR taps, sections), both channels, on the plain model; with the engine's report of the list. */
function plan(d: TunableDesign, rate: number): DesignPlan {
  let macs = 0;
  let resident = 0;
  d.stages.forEach((row, i) => {
    const out = stageInputRate(rate, i) * 2;
    const m = stageModel(row, stageInputRate(rate, i));
    if (m.taps > 0) {
      macs += (out * m.taps) / 2;
      resident += m.taps * 8 * 2;
    } else {
      const sections = row.type === "fixed" ? 8 : Math.ceil((row as { order: number }).order / 2);
      macs += out * sections * 5;
      resident += sections * 64;
    }
  });
  const tunable = tunableReport(d, rate);
  return {
    grid_up: 2 ** d.stages.length,
    grid_down: 1,
    grid_taps: 0,
    grid_taps_exact: true,
    workspace_bytes: 4 << 20,
    resident_bytes: Math.max(32768, resident),
    cpu_load: (2 * macs) / 5e9,
    ...(tunable ? { bounded_peak_db: tunable.bounded_peak_db, tunable } : {}),
  };
}

/** `check_design` of a tunable list: bounds, then each rate's ratio and stages. */
export function checkTunable(d: TunableDesign, ctx: MockCheckContext): DesignCheck {
  const errors = tunableFieldErrors(d);
  if (errors.length > 0) return { errors, plans: [], notes: [] };
  const cases = ctx.rates
    .map((rate) => ({ rate, r: ctx.ratioAt(rate) }))
    .filter(({ r }) => r.up !== r.down)
    .map(({ rate, r }) => ({ rate, r, refusal: refusal(d, rate, r) }));
  const pins: RateNote[] = cases.filter((c) => !c.refusal).flatMap((c) => pinNotes(d, c.rate).map((message) => ({ source_rate: c.rate, path: "design.stages", message })));
  const failing = cases.filter((c) => c.refusal);
  if (failing.length === 0) return { errors, plans: cases.map((c) => ({ source_rate: c.rate, ratio: c.r, plan: plan(d, c.rate) })), notes: pins };
  const applied = failing.length < cases.length;
  const details = failing.map((c) => ({ source_rate: c.rate, ratio: c.r, path: c.refusal![0], message: c.refusal![1] }));
  if (!applied) {
    // One refusal per field, as the engine names it.
    const seen = new Set<string>();
    const out: FieldError[] = [];
    for (const c of failing) {
      const [path, message] = c.refusal!;
      if (seen.has(path)) continue;
      seen.add(path);
      out.push({ path, message });
    }
    return { errors: out, plans: [], notes: [], advice: { message: out[0].message, applied: false, details, fixes: [] } };
  }
  const rates = failing.map((c) => `${Number((c.rate / 1000).toFixed(3))}k`).join(", ");
  return {
    errors,
    plans: cases.filter((c) => !c.refusal).map((c) => ({ source_rate: c.rate, ratio: c.r, plan: plan(d, c.rate) })),
    notes: [...pins, ...failing.map((c) => ({ source_rate: c.rate, path: c.refusal![0], message: c.refusal![1].replace(/\bx(\d+)\b/g, "×$1"), plays: "recommended" }))].sort((a, b) => a.source_rate - b.source_rate),
    advice: { message: `The list has a row per doubling, so it plays at one ratio: ${rates} play Recommended. Set the target to one power-of-two ratio to play it everywhere.`, applied: true, details, fixes: [] },
  };
}

/** The common phase of the rows, intermediate when they differ (`FilterDesign::filter_phase`). */
export function tunablePhase(d: TunableDesign): FilterPhase {
  const phases = new Set(d.stages.map(rowPhase));
  return phases.size === 1 ? [...phases][0] : "intermediate";
}

/** The mock's picture of a list from `sourceRate`: what `MockDaemon.design` returns. */
export function tunableMockDesign(d: TunableDesign, sourceRate: number, block: number) {
  const models = d.stages.map((row, i) => stageModel(row, stageInputRate(sourceRate, i)));
  const n = models.length;
  const latency = Math.round(models.reduce((sum, m, i) => sum + m.delay * 2 ** (n - 1 - i), 0)) + block;
  const lowest = Math.min(...models.map((m, i) => (m.pass * stageInputRate(sourceRate, i)) / sourceRate));
  const first = models[0];
  return {
    ratio: { up: 2 ** n, down: 1 },
    taps: models.reduce((s, m) => s + m.taps, 0),
    phase: tunablePhase(d),
    cutoff: (lowest + 1) / 2,
    atten: Math.min(...models.map((m) => m.depth)),
    beta: 0,
    tw: Math.max(0.5, ((first?.stop ?? 1) - (first?.pass ?? 0.9)) * (sourceRate / 2)),
    latency,
    band: { pass: Math.min(lowest, 0.999), stop: 1 },
  };
}

/** One row's magnitude (linear) at `x`, a fraction of its input Nyquist (0..2). */
function stageGain(m: StageModel, x: number): number {
  const a = 10 ** (-m.depth / 20);
  const stop = Math.min(m.stop, 1.98);
  const c = (m.pass + stop) / 2;
  // Half the depth's level at the stop edge, where the lobes start from zero.
  const scale = Math.max(1e-4, (stop - m.pass) / 2 / Math.log(2 / a - 1));
  const trans = 1 / (1 + Math.exp((x - c) / scale));
  let pass = 1;
  const row = m.row;
  if (row.type === "elliptic") pass = 10 ** ((-row.ripple_db / 2) * (1 - Math.cos((row.order * Math.PI * Math.min(x, m.pass)) / m.pass / 2)) / 20);
  else if (row.type === "inverse_chebyshev") pass = 10 ** ((-row.ripple_db * Math.min(1, x / m.pass) ** (2 * row.order)) / 20);
  const lobes = x <= stop ? 0 : row.type === "elliptic" || row.type === "inverse_chebyshev" ? Math.abs(Math.sin((x - stop) * 9)) : Math.abs(Math.sin((x - stop) * 40)) * Math.max(0.05, 1 - (x - stop));
  return trans * pass + (1 - trans) * a * lobes;
}

/** The list's magnitude (dB) at `f` Hz from `sourceRate`: the product of its rows, each periodic at its own output rate. */
export function tunableMagnitude(d: TunableDesign, sourceRate: number): (f: number) => number {
  const models = d.stages.map((row, i) => stageModel(row, stageInputRate(sourceRate, i)));
  return (f: number) => {
    let g = 1;
    models.forEach((m, i) => {
      const rate = stageInputRate(sourceRate, i);
      const out = 2 * rate;
      let h = f % out;
      if (h > rate) h = out - h;
      g *= stageGain(m, h / (rate / 2));
    });
    return 20 * Math.log10(Math.max(1e-12, g));
  };
}
