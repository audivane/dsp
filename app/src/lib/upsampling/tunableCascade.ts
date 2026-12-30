// The tunable cascade's editor logic: a list of x2 stages, input side first,
// one per doubling (x2 is one row, x64 six). Every row is a fixed cascade
// recipe or an adjustable Kaiser, elliptic or inverse Chebyshev filter.
// Edits return whole new lists; the engine checks and designs them
// (`check_design`, `upsampler_response`). The bounds and edges here mirror
// `crates/dsp-core/src/upsampling/design/check.rs` and `.../tunable/mod.rs`.

import type { CascadeStage, FieldError, FilterDesign, RateRatio, TunableCascade, TunablePhase, TunableStage, UpsamplerResponse } from "../../api/types";
import { fmtInt } from "../format";
import { CASCADE_LABEL, sameDesign } from "./filterDesign";

export type TunableDesign = Extract<FilterDesign, { kind: "tunable_cascade" }>;
export type RowType = TunableStage["type"];
export type AdjustableRow = Exclude<TunableStage, { type: "fixed" }>;
export type IirRow = Extract<TunableStage, { type: "elliptic" | "inverse_chebyshev" }>;

/** Max rows (x64). */
export const TUNABLE_MAX_STAGES = 6;
/** Fraction of the stage's input Nyquist (`check::TUNABLE_PASSBAND_END`). */
export const TUNABLE_PASSBAND_END: [number, number] = [0.5, 0.98];
/** Hz (`check::TUNABLE_PASSBAND_END_HZ`). */
export const TUNABLE_PASSBAND_END_HZ: [number, number] = [1000, 750000];
/** dB (`check::TUNABLE_STOP_DB`). */
export const TUNABLE_STOP_DB: [number, number] = [60, 140];
export const TUNABLE_ORDER: [number, number] = [2, 32];
/** dB (`check::TUNABLE_RIPPLE_DB`). */
export const TUNABLE_RIPPLE_DB: [number, number] = [0.001, 0.1];
export const KAISER_MAX_TAPS = 1023;
/** Fixed row passband end as fraction of input Nyquist (`tunable::FIXED_PASS_EDGE`). */
export const FIXED_PASS_EDGE = 0.8;
/** Valid range for a pinned passband end fraction (`tunable::PIN_FRACTION`). */
export const PIN_FRACTION: [number, number] = [0.02, 0.98];
/** Image depth warning threshold in dB for lists with fixed rows (`tunable::FIXED_IMAGE_WARN_DB`). */
export const FIXED_IMAGE_WARN_DB = 60;
/** Whole-cascade passband ripple limit in dB (`tunable::MAX_RIPPLE_DB`). */
export const MAX_CASCADE_RIPPLE_DB = 0.25;

export const ROW_TYPE_LABEL: Record<RowType, string> = {
  fixed: "Fixed recipe",
  kaiser: "Kaiser FIR",
  elliptic: "Elliptic",
  inverse_chebyshev: "Inverse Chebyshev",
};

/** The fixed recipes a row can use, with the catalogue preset each one comes from. */
export const FIXED_RECIPES: readonly [CascadeStage, string][] = [
  ["fir", "cascade_fir"],
  ["fir_minimum", "cascade_fir_mp"],
  ["fir_asymmetric", "cascade_fir_asym"],
  ["frequency_sampled", "cascade_fft"],
  ["elliptic", "cascade_elliptic"],
  ["inverse_chebyshev", "cascade_inverse_chebyshev"],
];

export const isTunable = (d: FilterDesign | null | undefined): d is TunableDesign => d?.kind === "tunable_cascade";

/** Rows a ratio takes: log2 of a power of two from x2 to x64, else null. */
export function stageCountFor(ratio: RateRatio): number | null {
  if (ratio.down !== 1) return null;
  const n = Math.log2(ratio.up);
  return Number.isInteger(n) && n >= 1 && n <= TUNABLE_MAX_STAGES ? n : null;
}

export const stageInputRate = (sourceRate: number, i: number) => sourceRate * 2 ** i;

export const stageName = (i: number) => `Stage ${i + 1}`;

/**
 * The input stage keeps the audio band (0.9 of its Nyquist); later stages see
 * a band already limited to half their Nyquist, so they take the widest
 * transition (0.5) and stay short.
 */
export function defaultRow(type: RowType, i: number, keep?: TunableStage): TunableStage {
  const first = i === 0;
  const adj = keep && keep.type !== "fixed" ? keep : null;
  const passband_end = adj?.passband_end ?? (first ? (type === "inverse_chebyshev" ? 0.85 : 0.9) : 0.5);
  const pin = adj?.passband_end_hz != null ? { passband_end_hz: adj.passband_end_hz } : {};
  const stop_db = adj?.stop_db ?? 120;
  switch (type) {
    case "fixed":
      return { type, stage: keep?.type === "fixed" ? keep.stage : "fir" };
    case "kaiser":
      return { type, phase: adj?.type === "kaiser" ? adj.phase : "linear", passband_end, ...pin, stop_db };
    case "elliptic":
      return { type, order: iirOrder(adj) ?? (first ? 16 : 10), passband_end, ...pin, ripple_db: rippleOf(adj) ?? 0.01, stop_db };
    case "inverse_chebyshev":
      return { type, order: iirOrder(adj) ?? (first ? 28 : 12), passband_end, ...pin, ripple_db: rippleOf(adj) ?? 0.01, stop_db };
  }
}

const iirOrder = (r: AdjustableRow | null) => (r && r.type !== "kaiser" ? r.order : undefined);
const rippleOf = (r: AdjustableRow | null) => (r && r.type !== "kaiser" ? r.ripple_db : undefined);

export function kaiserRows(n: number): TunableStage[] {
  return Array.from({ length: n }, (_, i) => defaultRow("kaiser", i));
}

export function fixedRows(stage: CascadeStage, n: number): TunableStage[] {
  return Array.from({ length: n }, () => ({ type: "fixed", stage }) as const);
}

export function recipePreset(stage: CascadeStage): string {
  return FIXED_RECIPES.find(([s]) => s === stage)?.[1] ?? "cascade_fir";
}

/**
 * Build a tunable design of `n` rows from `d`, preserving `based_on`
 * (or inferring it from a cascade recipe when absent).
 */
export function startingDesign(d: FilterDesign, n: number): TunableDesign {
  if (d.kind === "tunable_cascade") return { ...d, stages: resizeRows(d.stages, n).rows };
  if (d.kind === "cascade") return { based_on: d.based_on ?? recipePreset(d.stage), kind: "tunable_cascade", stages: fixedRows(d.stage, n) };
  return { ...(d.based_on !== undefined ? { based_on: d.based_on } : {}), kind: "tunable_cascade", stages: kaiserRows(n) };
}

export function setRowType(rows: readonly TunableStage[], i: number, type: RowType): TunableStage[] {
  if (rows[i]?.type === type) return [...rows];
  return rows.map((r, k) => (k === i ? defaultRow(type, i, r) : r));
}

export function setRow(rows: readonly TunableStage[], i: number, row: TunableStage): TunableStage[] {
  return rows.map((r, k) => (k === i ? row : r));
}

export function moveRow(rows: readonly TunableStage[], from: number, to: number): TunableStage[] {
  if (from === to || from < 0 || to < 0 || from >= rows.length || to >= rows.length) return [...rows];
  const out = [...rows];
  const [r] = out.splice(from, 1);
  out.splice(to, 0, r);
  return out;
}

const ordinalList = (xs: number[]) => (xs.length === 1 ? `${xs[0]}` : `${xs.slice(0, -1).join(", ")} and ${xs[xs.length - 1]}`);

/**
 * The rows for `n` stages: rows dropped from or added at the output end.
 * Rows dropped earlier (`spare`, nearest the output first) come back before
 * new ones are made. `note` says what changed, null when nothing did.
 */
export function resizeRows(rows: readonly TunableStage[], n: number, spare: readonly TunableStage[] = []): { rows: TunableStage[]; spare: TunableStage[]; note: string | null } {
  const was = rows.length;
  if (n === was) return { rows: [...rows], spare: [...spare], note: null };
  if (n < was) {
    const dropped = rows.slice(n);
    const nums = dropped.map((_, k) => n + k + 1);
    return {
      rows: rows.slice(0, n),
      // The nearest the output end goes back last: keep them in list order ahead of older spares.
      spare: [...dropped, ...spare],
      note: `×${2 ** n} takes ${n} stage${n === 1 ? "" : "s"}: stage${nums.length === 1 ? "" : "s"} ${ordinalList(nums)} dropped from the output end.`,
    };
  }
  const out = [...rows];
  const rest = [...spare];
  let restored = 0;
  while (out.length < n) {
    const back = rest.shift();
    if (back) restored++;
    // A new row takes the type of the one before it: a fixed recipe repeats
    // (rows of one recipe stay its preset), an adjustable type starts fresh.
    const last = out[out.length - 1];
    out.push(back ?? (last?.type === "fixed" ? { ...last } : defaultRow(last?.type ?? "kaiser", out.length)));
  }
  const nums = Array.from({ length: n - was }, (_, k) => was + k + 1);
  const how = restored === n - was ? "restored as you had them" : restored > 0 ? "partly restored as you had them" : "added";
  return { rows: out, spare: rest, note: `×${2 ** n} takes ${n} stages: stage${nums.length === 1 ? "" : "s"} ${ordinalList(nums)} ${how} at the output end.` };
}

export function withRows(d: TunableDesign, stages: TunableStage[]): TunableDesign {
  return { ...d, stages };
}

export function draftDiffers(draft: FilterDesign | null | undefined, applied: FilterDesign | null | undefined): boolean {
  if (!draft) return false;
  return !applied || !sameDesign(draft, applied);
}

/**
 * Passband end as a fraction of the stage's input Nyquist (`tunable::pass_edge`).
 * Returns `misfit` when `passband_end_hz` falls outside `PIN_FRACTION` and the
 * fractional fallback applies.
 */
export function passEdge(row: TunableStage, rate: number): { edge: number; misfit: number | null } {
  if (row.type === "fixed") return { edge: FIXED_PASS_EDGE, misfit: null };
  if (row.passband_end_hz == null) return { edge: row.passband_end, misfit: null };
  const f = row.passband_end_hz / (rate / 2);
  return f >= PIN_FRACTION[0] && f <= PIN_FRACTION[1] ? { edge: f, misfit: null } : { edge: row.passband_end, misfit: f };
}

/** The lowest pass edge of the list from `sourceRate`, Hz, and the stage that sets it. */
export function lowestPassEdge(t: TunableCascade, sourceRate: number): { hz: number; stage: number } {
  let best = { hz: Infinity, stage: 0 };
  t.stages.forEach((row, i) => {
    const rate = stageInputRate(sourceRate, i);
    const hz = (passEdge(row, rate).edge * rate) / 2;
    if (hz < best.hz) best = { hz, stage: i };
  });
  return best;
}

/** The weakest depth the adjustable rows ask for, and its row; null when every row is fixed. */
export function weakestRequest(t: TunableCascade): { db: number; stage: number } | null {
  let best: { db: number; stage: number } | null = null;
  t.stages.forEach((row, i) => {
    if (row.type !== "fixed" && (best === null || row.stop_db < best.db)) best = { db: row.stop_db, stage: i };
  });
  return best;
}

/** `tunable::kaiser_taps`: the length Kaiser's formula gives a stage, before its search. */
export function kaiserTaps(pass: number, stopDb: number): number {
  const a = stopDb + 1;
  const df = (1 - pass) / 4;
  return (Math.max(3, Math.ceil((a - 7.95) / (14.36 * df))) + 1) | 1;
}

export function rowPhase(row: TunableStage): "linear" | "minimum" | "intermediate" {
  if (row.type === "kaiser") return row.phase;
  if (row.type === "fixed") return row.stage === "fir" || row.stage === "frequency_sampled" ? "linear" : row.stage === "fir_asymmetric" ? "intermediate" : "minimum";
  return "minimum";
}

export function rowSummary(row: TunableStage): string {
  switch (row.type) {
    case "fixed":
      return `${CASCADE_LABEL[row.stage]} (fixed)`;
    case "kaiser":
      return `Kaiser ${row.phase}, ${row.stop_db} dB`;
    default:
      return `${ROW_TYPE_LABEL[row.type]} order ${row.order}, ${row.stop_db} dB`;
  }
}

export function stagePath(path: string): { index: number | null; field: string | null } | null {
  const p = path.replace(/^(?:chain\.)?upsampler\./, "");
  if (p === "design.stages" || p === "design" || p === "design.rates") return { index: null, field: null };
  const m = /^design\.stages\[(\d+)\](?:\.([a-z_]+))?$/.exec(p);
  return m ? { index: Number(m[1]), field: m[2] ?? null } : null;
}

const FIELD_WORDS: Record<string, string> = {
  order: "order",
  passband_end: "passband end",
  passband_end_hz: "passband end in Hz",
  ripple_db: "ripple",
  stop_db: "depth",
  phase: "phase",
  stage: "recipe",
  type: "type",
};

const num = (s: string) => {
  const v = Number(s);
  return Number.isFinite(v) && Math.abs(v) >= 1000 ? fmtInt(v) : s;
};

const times = (s: string) => s.replace(/\bx(\d+)\b/g, "×$1");

const cap = (s: string) => s.charAt(0).toUpperCase() + s.slice(1);
const stop = (s: string) => (/[.!?]$/.test(s) ? s : s + ".");

const NO_RUNTIME = /has no runtime yet/;

export interface PlainRefusal {
  /** Null for list-level errors. */
  index: number | null;
  field: string | null;
  text: string;
  detail?: string;
}

export function plainRefusal(e: FieldError, rows?: readonly TunableStage[]): PlainRefusal {
  const at = stagePath(e.path) ?? { index: null, field: null };
  const msg = e.message.trim();
  const who = at.index !== null ? stageName(at.index) : "The list";
  const row = at.index !== null ? rows?.[at.index] : undefined;
  const base = { index: at.index, field: at.field };
  const bound = /^must be between (\S+) and (\S+) \(got ([^)]*)\)$/.exec(msg);
  if (bound) {
    const word = FIELD_WORDS[at.field ?? ""] ?? at.field ?? "value";
    return { ...base, text: `${who} ${word} must be ${num(bound[1])} to ${num(bound[2])}${at.field === "stop_db" || at.field === "ripple_db" ? " dB" : at.field === "passband_end_hz" ? " Hz" : ""}.`, detail: `Got ${bound[3]}.` };
  }
  if (/^must be finite/.test(msg)) return { ...base, text: `${who} ${FIELD_WORDS[at.field ?? ""] ?? "value"} must be a number.` };
  if (NO_RUNTIME.test(msg)) {
    return { ...base, text: "This list has no runtime yet: it checks and previews here, and plays once the engine can run it. The current design keeps playing.", detail: msg };
  }
  if (at.field === "phase" && row && row.type !== "kaiser") return { ...base, text: "IIR phase is fixed: elliptic and inverse Chebyshev rows are minimum phase.", detail: msg };
  if (/unknown field `phase`/.test(msg)) return { ...base, text: "IIR phase is fixed: elliptic and inverse Chebyshev rows are minimum phase.", detail: msg };
  // "Stage 1 exceeds 1023 taps (1601 needed for 120 dB from 0.98 of its input Nyquist). Widen the transition or lower the depth."
  const taps = /^(Stage \d+) exceeds (\d+) taps \(([^)]*)\)\.\s*(.*)$/.exec(msg);
  if (taps) return { ...base, text: `${taps[1]} exceeds ${num(taps[2])} taps. ${stop(taps[4] || "Widen the transition")}`, detail: cap(stop(taps[3])) };
  // "Stage 2 needs a higher order or a lower passband end: at order 8 its ..."
  const head = /^(Stage \d+[^:]*?): (.*)$/.exec(msg);
  if (head) return { ...base, text: stop(times(head[1])), detail: cap(stop(times(head[2]))) };
  if (/^Stage \d+/.test(msg)) return { ...base, text: stop(times(msg)) };
  // The whole cascade's limits, named by their row: keep the sentence, say the row first.
  const cascade = /^the (cascade's .*?)(?:: stage (\d+) (contributes most|covers that band))?$/.exec(msg);
  if (cascade && at.index !== null) {
    const what = /passband/.test(cascade[1]) ? "the combined passband ripple" : "the combined image depth";
    return { ...base, text: `${who} limits ${what}.`, detail: cap(stop(times(msg))) };
  }
  return { ...base, text: cap(stop(times(msg))) };
}

export function refusalsByRow(errors: readonly FieldError[], rows?: readonly TunableStage[]): { list: PlainRefusal[]; rows: Map<number, PlainRefusal[]> } {
  const list: PlainRefusal[] = [];
  const byRow = new Map<number, PlainRefusal[]>();
  const seen = new Set<string>();
  for (const e of errors) {
    const key = e.path + "\n" + e.message;
    if (seen.has(key)) continue;
    seen.add(key);
    const r = plainRefusal(e, rows);
    if (r.index === null || (rows && r.index >= rows.length)) list.push(r);
    else byRow.set(r.index, [...(byRow.get(r.index) ?? []), r]);
  }
  return { list, rows: byRow };
}

export interface CascadeReadout {
  requested: { db: number; stage: number } | null;
  /** Shallowest image between source and output Nyquist (positive dB). */
  image: { db: number; hz: number; stage: number };
  /** Largest passband deviation through the lowest pass edge (dB, Hz). */
  pass: { db: number; edgeHz: number; stage: number };
  /** Bounded-input peak in dB (`Safety::l1_db`). */
  boundedPeakDb: number;
  delayMs: number;
  imageWarning: string | null;
  notes: string[];
  /** True when achieved image depth falls short of requested depth. */
  short: boolean;
}

export function cascadeReadout(r: UpsamplerResponse): CascadeReadout | null {
  const t = r.plan?.tunable;
  if (!t) return null;
  const requested = t.requested_db != null && t.requested_stage != null ? { db: t.requested_db, stage: t.requested_stage } : null;
  return {
    requested,
    image: { db: t.image_db, hz: t.image_hz, stage: t.image_stage },
    pass: { db: t.pass_dev_db, edgeHz: t.pass_hz, stage: t.pass_stage },
    boundedPeakDb: t.bounded_peak_db,
    delayMs: (r.latency_samples / r.output_rate) * 1000,
    imageWarning: t.image_warning ? sentence(t.image_warning) : null,
    notes: t.notes.map(sentence),
    short: !!(requested && t.image_db < requested.db - 0.05),
  };
}

const sentence = (m: string) => {
  const s = m.charAt(0).toUpperCase() + m.slice(1);
  return /[.!?]$/.test(s) ? s : `${s}.`;
};

export interface PreviewRequest {
  design: TunableDesign;
  /** Source rate of the list, Hz. */
  rate: number;
  /** Single stage index, or null for the whole list. */
  stage: number | null;
}

export function previewRequest(d: TunableDesign, sourceRate: number, stage: number | null): PreviewRequest {
  if (stage === null || stage < 0 || stage >= d.stages.length) return { design: d, rate: sourceRate, stage: null };
  return { design: d, rate: sourceRate, stage };
}

/** Reject stale replies (older draft, different stage, or different source rate). */
export function previewMatches(r: UpsamplerResponse | null, req: PreviewRequest): boolean {
  if (!r || (r.stage ?? null) !== req.stage) return false;
  if (r.source_rate !== (req.stage === null ? req.rate : stageInputRate(req.rate, req.stage))) return false;
  if (!r.design) return false;
  // A list of identical fixed rows may come back as its cascade preset.
  if (r.design.kind === "cascade") return req.design.stages.every((s) => s.type === "fixed" && s.stage === (r.design as { stage: CascadeStage }).stage);
  return sameDesign(r.design, req.design);
}

export type { TunablePhase };
