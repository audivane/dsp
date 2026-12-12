// The Custom filter editor's logic: a `FilterDesign` edited one field at a
// time. Every edit
// returns a whole new design, keeping the fields that still apply and filling
// the ones a new choice needs, so the editor never sends a design with a
// missing field. Whether the result passes is the engine's to say
// (`check_design`); the couplings fixed by the type (a band length goes with a
// band cutoff, Lanczos is built on the fir paths) are kept here.

import type {
  ArithmeticPath,
  BlockSize,
  CascadeStage,
  Cutoff,
  DesignPlan,
  FilterDesign,
  FlattopSet,
  InterpMethod,
  Length,
  OptimalMethod,
  Phase,
  PhaseMethod,
  RateTarget,
  Sampling,
  Stepped,
  UpsamplerConfig,
  Window,
} from "../../api/types";
import { fmtInt, fmtRate, fmtTaps } from "../format";

export { RECOMMENDED_PRESET } from "./upsamplerRecommended";
export { errorGroup, fieldLabel, groupErrors, isAdvancedGroup, refusalField, type ErrorGroup } from "../../views/upsampling/customDesign/errors";
export { fallbackNote, fallbackNowNote, fmtBytes, fmtCpu, perRateNote, planRows, playsLabel, type PlanRow } from "../../views/upsampling/customDesign/planPresentation";

export type DesignKind = FilterDesign["kind"];
export type SincDesign = Extract<FilterDesign, { kind: "windowed_sinc" }>;
export type LanczosDesign = Extract<FilterDesign, { kind: "lanczos" }>;
export type OptimalDesign = Extract<FilterDesign, { kind: "optimal" }>;
export type KernelDesign = SincDesign | LanczosDesign | OptimalDesign;
export type WindowType = Window["type"];
export type LengthRule = Length["rule"];
export type CutoffMode = Cutoff["mode"];
export type PhaseType = Phase["type"];

// ------------------------------------------------------------ labels

export const KIND_LABEL: Record<DesignKind, string> = {
  windowed_sinc: "Windowed sinc",
  lanczos: "Lanczos",
  optimal: "Optimal",
  cascade: "Cascade",
  interpolator: "Interpolator",
  block_fft: "Block FFT",
};

export const WINDOW_LABEL: Record<WindowType, string> = {
  kaiser: "Kaiser",
  gaussian: "Gaussian",
  flattop: "Flat-top",
  chebyshev: "Chebyshev",
  nuttall: "Nuttall",
  hann: "Hann",
  tukey: "Tukey",
  dpss: "DPSS",
};

export const OPTIMAL_LABEL: Record<OptimalMethod, string> = {
  equiripple: "Equiripple",
  least_squares: "Least squares",
};

export const CASCADE_LABEL: Record<CascadeStage, string> = {
  fir: "FIR",
  fir_minimum: "FIR minimum",
  fir_asymmetric: "FIR asymmetric",
  frequency_sampled: "Frequency-sampled",
  elliptic: "Elliptic",
  inverse_chebyshev: "Inverse Chebyshev",
};

export const INTERP_LABEL: Record<InterpMethod, string> = {
  nos: "NOS (sample hold)",
  cosine: "Cosine",
  catmull_rom: "Catmull-Rom",
  table_sinc: "Table sinc",
};

export const PATH_LABEL: Record<ArithmeticPath, string> = {
  standard: "Standard",
  fir: "FIR",
  fir_after: "FIR, normalised after",
  exact_pi_inverse_after: "Exact (π·1/L), after",
  exact_over_ratio_before: "Exact (fc/L), before",
  exact_pi_inverse_pairwise: "Exact (π·1/L), pairwise",
  double_double: "Double-double",
};

export const FLATTOP_LABEL: Record<FlattopSet, string> = { hft196d: "HFT196D", hft223d: "HFT223D", hft248d: "HFT248D" };

// ------------------------------------------------------------ defaults

const STANDARD_NUMERICS = { path: "standard", grid_cutoff: "design_ratio" } as const;
const FIR_NUMERICS = { path: "fir", grid_cutoff: "scaled" } as const;
/**
 * `upsampling::design::band_rate`: the rate whose Nyquist a band's fractions are of,
 * from `rate` at `ratio`: the lower of the input and output rates (the
 * output rate when decimating), on every path.
 */
export function bandRate(rate: number, ratio: { up: number; down: number }): number {
  return Math.min(rate, (rate * ratio.up) / ratio.down);
}

export type PinnedBand = { passband_end: number; passband_end_hz?: number | null; stopband_start: number };

/**
 * `upsampling::design::band_pin_misfit`: the pinned passband end (`passband_end_hz`) as a
 * fraction of the Nyquist at `rate` when it does not fit the band there (it
 * must end below the stopband start, at most at the Nyquist, with a transition
 * no wider than the Nyquist); `null` when it fits or there is no pin.
 */
export function bandPinMisfit(b: PinnedBand, rate: number): number | null {
  if (b.passband_end_hz == null) return null;
  const f = b.passband_end_hz / (rate / 2);
  const se = b.stopband_start;
  const fits = Number.isFinite(f) && f > 0 && f <= 1 && f < se && se - f <= 1;
  return fits ? null : f;
}

/**
 * `upsampling::design::band_passband_end`: a band's passband end as a fraction of the
 * Nyquist at `rate` (`passband_end_hz` pins an absolute frequency; where it
 * does not fit, the fraction stands in).
 */
export function bandPassbandEnd(b: PinnedBand, rate: number): number {
  if (b.passband_end_hz == null || bandPinMisfit(b, rate) !== null) return b.passband_end;
  return b.passband_end_hz / (rate / 2);
}

export const DEFAULT_BAND = { passband_end: 0.9, stopband_start: 1.0, attenuation_db: 150 } as const;
export const DEFAULT_BETA = 14;
export const DEFAULT_GAUSSIAN_DB = 150;
export const DEFAULT_ALPHA = 0.125;
export const DEFAULT_MIX = 0.75;
/** 2^-32: −192.7 dB sidelobes, the Chebyshev presets'. */
export const DEFAULT_SIDELOBE_RATIO = 2 ** -32;
export const DEFAULT_FIXED_TAPS = 65536;
export const DEFAULT_PER_INPUT_TAPS = 511;
export const DEFAULT_LOBES = 23;
/** The DPSS time-bandwidth product a new window starts at (about a 116 dB stopband). */
export const DEFAULT_NW = 4;
/** The engine's NW range (`window_model::DPSS_NW_RANGE`). */
export const NW_RANGE: [number, number] = [1, 10];
/** The optimal designs' tap limits on the grid (`paths::optimal`). */
export const OPTIMAL_MAX_TAPS: Record<OptimalMethod, number> = { equiripple: 4095, least_squares: 65535 };
/** The optimal designs' deepest automatic budget, dB (`check::optimal_max_db`). */
export const OPTIMAL_MAX_DB: Record<OptimalMethod, number> = { equiripple: 150, least_squares: 135 };
/** A new optimal design's length: 160 taps per input sample (about 118 dB at ×8 over 0.9 to 1.0). */
export const DEFAULT_OPTIMAL_TAPS = 160;

/** The basis of Music and Low latency: Kaiser, full band, linear phase, 64k taps. */
function baseDesign(): SincDesign {
  return {
    kind: "windowed_sinc",
    window: { type: "kaiser", beta: DEFAULT_BETA, sampling: "symmetric" },
    length: { rule: "fixed", taps: DEFAULT_FIXED_TAPS },
    decimation: { length: "keep" },
    cutoff: { mode: "fraction", value: 1 },
    phase: { type: "linear" },
    preserve_samples: false,
    rates: { accept: "any", fallback_window: null },
    numerics: { ...STANDARD_NUMERICS },
  };
}

/** A new Custom design: windowed sinc, Kaiser β 16, 4096 taps, stop at Nyquist, linear phase. */
export function defaultDesign(): SincDesign {
  return {
    ...baseDesign(),
    window: { type: "kaiser", beta: 16, sampling: "symmetric" },
    length: { rule: "fixed", taps: 4096 },
    cutoff: { mode: "nyquist_stop" },
  };
}

/** "Music": a long linear-phase Kaiser filter, full band. */
export function musicDesign(): SincDesign {
  return { ...baseDesign(), length: { rule: "fixed", taps: 262144 } };
}

/** "Low latency": a short minimum-phase Kaiser filter, full band. */
export function lowLatencyDesign(): SincDesign {
  return { ...baseDesign(), length: { rule: "fixed", taps: 16384 }, phase: { type: "minimum", method: "reflect" } };
}

// ------------------------------------------------------------ queries

export const isKernel = (d: FilterDesign): d is FilterDesign & KernelDesign => d.kind === "windowed_sinc" || d.kind === "lanczos" || d.kind === "optimal";
export const isStandard = (d: KernelDesign) => d.numerics.path === "standard";
/** The phase is made by checked zero reflection. */
export const isReflected = (p: Phase) => p.type !== "linear" && p.method === "reflect";
const searchedLength = (l: Length) => l.rule === "band" || l.rule === "auto";

/** The windows each arithmetic path builds as the presets have them; used to pick a path when a window needs another. */
const PATH_WINDOWS: Record<ArithmeticPath, readonly WindowType[]> = {
  standard: ["kaiser", "gaussian", "tukey"],
  fir: ["kaiser", "gaussian", "flattop", "chebyshev", "nuttall", "hann", "dpss"],
  fir_after: ["kaiser", "gaussian", "flattop", "chebyshev", "nuttall", "hann", "dpss"],
  exact_pi_inverse_after: ["kaiser", "chebyshev", "nuttall"],
  exact_over_ratio_before: ["kaiser", "chebyshev", "nuttall"],
  exact_pi_inverse_pairwise: ["kaiser", "chebyshev", "nuttall"],
  double_double: ["gaussian"],
};

export function pathBuilds(path: ArithmeticPath, w: WindowType): boolean {
  return PATH_WINDOWS[path].includes(w);
}

// ------------------------------------------------------------ stepped values

export function isStepped<T>(v: Stepped<T>): v is { by_source_rate: Array<[number | null, T]> } {
  return typeof v === "object" && v !== null && "by_source_rate" in v;
}

/** The value a stepped value takes at a source rate. */
export function steppedAt<T>(v: Stepped<T>, rate: number): T {
  if (!isStepped(v)) return v;
  for (const [bound, x] of v.by_source_rate) if (bound === null || rate < bound) return x;
  return v.by_source_rate[v.by_source_rate.length - 1][1];
}

/** "167 below 50 kHz, 83 below 100 kHz, 63 above". */
export function steppedText<T>(v: Stepped<T>, fmt: (x: T) => string): string {
  if (!isStepped(v)) return fmt(v);
  const steps = v.by_source_rate;
  return steps
    .map(([bound, x], i) => (bound !== null ? `${fmt(x)} below ${fmtRate(bound)}` : `${fmt(x)} ${i === 0 ? "at every rate" : "above"}`))
    .join(", ");
}

// ------------------------------------------------------------ Chebyshev in dB

/** Sidelobe level in dB (positive) of a Chebyshev sidelobe ratio. */
export const sidelobeDb = (ratio: number) => -20 * Math.log10(ratio);
/** The sidelobe ratio for a level in dB (positive). */
export const sidelobeRatio = (db: number) => 10 ** (-db / 20);

// ------------------------------------------------------------ edits

/** The default window of a type for the design's path and phase. */
export function defaultWindow(type: WindowType, d: KernelDesign): Window {
  const standard = isStandard(d);
  const reflect = isReflected(d.phase);
  const searched = d.kind === "windowed_sinc" && !windowValueGiven(d);
  // The fir paths keep the presets' samplings; a reflected phase needs a symmetric prototype.
  const legacy: Sampling = standard || reflect ? "symmetric" : "periodic";
  switch (type) {
    case "kaiser":
      return { type, beta: searched ? null : DEFAULT_BETA, sampling: legacy };
    case "gaussian":
      return standard
        ? { type, stopband_db: searched ? null : DEFAULT_GAUSSIAN_DB, sampling: "symmetric" }
        : { type, alpha: DEFAULT_ALPHA, sampling: reflect ? "symmetric" : "integer_centre" };
    case "flattop":
      return { type, set: "hft248d", sampling: legacy };
    case "chebyshev":
      return { type, sidelobe_ratio: reflect ? sidelobeRatio(180) : DEFAULT_SIDELOBE_RATIO, sampling: "symmetric" };
    case "nuttall":
      return { type, sampling: "symmetric" };
    case "hann":
      return { type, sampling: legacy };
    case "tukey":
      return { type, taper: 0.25, sampling: "symmetric" };
    case "dpss":
      return { type, nw: searched ? null : DEFAULT_NW, sampling: "symmetric" };
  }
}

/** A manual length for a design that leaves a band or automatic one. */
function manualLength(d: KernelDesign): Length {
  return isStandard(d) ? { rule: "fixed", taps: DEFAULT_FIXED_TAPS } : { rule: "per_input", taps: DEFAULT_PER_INPUT_TAPS };
}

/** A window that a band or automatic length derives (β from the attenuation). */
function derivedWindow(w: Window): Window {
  if (w.type === "kaiser") return { ...w, beta: null };
  if (w.type === "dpss") return { ...w, nw: null };
  if (w.type === "gaussian" && "stopband_db" in w) return { ...w, stopband_db: null };
  return w;
}

/** A window with its own value again, for a manual length. */
function explicitWindow(w: Window): Window {
  if (w.type === "kaiser" && w.beta === null) return { ...w, beta: DEFAULT_BETA };
  if (w.type === "dpss" && w.nw === null) return { ...w, nw: DEFAULT_NW };
  if (w.type === "gaussian" && "stopband_db" in w && w.stopband_db === null) return { ...w, stopband_db: DEFAULT_GAUSSIAN_DB };
  return w;
}

/**
 * Whether the window's own value (Kaiser β, the standard Gaussian's
 * stopband) is given: a fraction or stop-at-Nyquist cutoff needs it, a band
 * cutoff derives it from the depth (or the accuracy target). The engine
 * refuses the other two combinations on every path.
 */
export function windowValueGiven(d: SincDesign): boolean {
  return d.cutoff.mode !== "band";
}

/** The window's value given or derived as the cutoff mode needs. */
export function applyBetaRule(d: SincDesign): SincDesign {
  const window = windowValueGiven(d) ? explicitWindow(d.window) : derivedWindow(d.window);
  return window === d.window ? d : { ...d, window };
}

/**
 * A number of taps as typed: a plain number (commas allowed), a power of
 * two (`2^20`), or a binary suffix (`64k` = 65,536, `1M` = 1,048,576).
 */
export function parseTaps(text: string): number | null {
  const t = text.trim().replace(/[,\s_]/g, "");
  const pow = t.match(/^2\^(\d{1,2})$/);
  if (pow) return 2 ** Number(pow[1]);
  const m = t.match(/^(\d*\.?\d+)([km])?$/i);
  if (!m) return null;
  const v = parseFloat(m[1]) * (m[2] ? (m[2].toLowerCase() === "k" ? 1024 : 1048576) : 1);
  return Number.isFinite(v) && v > 0 ? Math.round(v) : null;
}

/** The power-of-two tap counts the taps menu offers: 16k up to the engine's limit. */
export function tapPresets(maxKernelTaps: number): number[] {
  const out: number[] = [];
  for (let n = 16384; n <= Math.min(maxKernelTaps, 1 << 22); n *= 2) out.push(n);
  return out;
}

/** The arithmetic path changes, and the fields tied to it follow. */
export function setPath<D extends KernelDesign>(d: D, path: ArithmeticPath): D {
  if (d.numerics.path === path) return d;
  const toStandard = path === "standard";
  let next: D = {
    ...d,
    numerics: toStandard ? { ...STANDARD_NUMERICS } : { path, grid_cutoff: d.numerics.path === "standard" ? "scaled" : d.numerics.grid_cutoff },
  };
  // The standard path counts frames: it keeps the length when decimating.
  if (toStandard) next = { ...next, decimation: { length: "keep" } };
  // An optimal design has no window and is built on the fir paths only (the
  // engine says so for the others).
  if (toStandard && d.phase.type !== "linear" && d.phase.method === "cepstral") next = { ...next, phase: { ...d.phase, method: "reflect" } };
  if (next.kind === "windowed_sinc") {
    const w = next.window;
    // The two Gaussians: the standard path's takes a stopband, the others alpha.
    if (w.type === "gaussian" && toStandard !== ("stopband_db" in w)) next = { ...next, window: defaultWindow("gaussian", next) };
  }
  return next;
}

export function setWindowType(d: SincDesign, type: WindowType): SincDesign {
  if (d.window.type === type) return d;
  let next: SincDesign = d;
  if (!pathBuilds(d.numerics.path, type)) next = setPath(next, pathBuilds("standard", type) ? "standard" : "fir");
  if (type === "tukey") {
    // No calibrated stopband: linear phase and a manual length and cutoff.
    next = { ...next, phase: { type: "linear" } };
    if (next.cutoff.mode !== "fraction") next = { ...next, cutoff: { mode: "fraction", value: 1 } };
    if (searchedLength(next.length)) next = { ...next, length: manualLength(next) };
  }
  return { ...next, window: defaultWindow(type, next) };
}

/** Change one parameter of the current window (same type). */
export function setWindow(d: SincDesign, w: Window): SincDesign {
  return { ...d, window: w };
}

export function setLengthRule(d: SincDesign, rule: LengthRule, prev?: Partial<Record<LengthRule, Length>>): SincDesign {
  if (d.length.rule === rule) return d;
  const remembered = prev?.[rule];
  const length: Length =
    remembered ??
    (rule === "fixed"
      ? { rule, taps: DEFAULT_FIXED_TAPS }
      : rule === "per_input"
        ? { rule, taps: DEFAULT_PER_INPUT_TAPS }
        : rule === "output_span"
          ? { rule, taps: "ladder" }
          : rule === "auto"
            ? { rule, budget: "match_output" }
            : { rule: "band" });
  let next: SincDesign = { ...d, length };
  if (searchedLength(length)) {
    // A band or automatic length goes with a band cutoff, and β comes from it.
    if (next.cutoff.mode !== "band") next = { ...next, cutoff: { mode: "band", ...DEFAULT_BAND } };
    if (next.window.type === "tukey") next = { ...next, window: defaultWindow("kaiser", next) };
    if (next.preserve_samples) next = { ...next, preserve_samples: false };
  } else if (next.cutoff.mode === "band") next = { ...next, cutoff: { mode: "fraction", value: 1 } };
  return applyBetaRule(next);
}

/** The length rules an optimal design takes. */
export type OptimalLengthRule = "fixed" | "per_input" | "auto";

export function setOptimalLengthRule(d: OptimalDesign, rule: OptimalLengthRule): OptimalDesign {
  if (d.length.rule === rule) return d;
  const max = OPTIMAL_MAX_DB[d.method];
  const length: Length =
    rule === "fixed"
      ? { rule, taps: DEFAULT_OPTIMAL_TAPS * 8 - 1 }
      : rule === "per_input"
        ? { rule, taps: DEFAULT_OPTIMAL_TAPS }
        : { rule, budget: { db: Math.min(120, max) } };
  return { ...d, length };
}

/** The method changes; an automatic budget past the new method's depth comes down to it. */
export function setOptimalMethod(d: OptimalDesign, method: OptimalMethod): OptimalDesign {
  if (d.method === method) return d;
  let next: OptimalDesign = { ...d, method };
  const l = next.length;
  if (l.rule === "auto" && l.budget !== "match_output" && l.budget.db > OPTIMAL_MAX_DB[method]) next = { ...next, length: { rule: "auto", budget: { db: OPTIMAL_MAX_DB[method] } } };
  return next;
}

export function setCutoffMode(d: SincDesign, mode: CutoffMode): SincDesign {
  if (d.cutoff.mode === mode) return d;
  if (mode === "band") {
    const length: Length = searchedLength(d.length) ? d.length : { rule: "band" };
    return applyBetaRule({ ...d, cutoff: { mode, ...DEFAULT_BAND }, length, preserve_samples: false });
  }
  const cutoff: Cutoff = mode === "fraction" ? { mode, value: 1 } : { mode };
  const next: SincDesign = { ...d, cutoff, preserve_samples: mode === "fraction" && d.preserve_samples };
  return applyBetaRule(searchedLength(d.length) ? { ...next, length: manualLength(d) } : next);
}

export function setPhaseType<D extends KernelDesign>(d: D, type: PhaseType): D {
  const cur = d.phase;
  if (cur.type === type) return d;
  if (type === "linear") return { ...d, phase: { type } };
  // An optimal design defaults to the reflected phase (exact magnitude: the
  // cepstral transform's passband floor would cost its accuracy).
  const method: PhaseMethod = cur.type !== "linear" ? cur.method : isStandard(d) || d.kind === "optimal" ? "reflect" : "cepstral";
  const phase: Phase = type === "minimum" ? { type, method } : { type, method, mix: cur.type === "intermediate" ? cur.mix : DEFAULT_MIX };
  return { ...d, phase, preserve_samples: false };
}

export function setPhaseMethod<D extends KernelDesign>(d: D, method: PhaseMethod): D {
  if (d.phase.type === "linear" || d.phase.method === method) return d;
  let next: D = { ...d, phase: { ...d.phase, method } };
  // A reflected phase needs a symmetric (linear-phase) prototype.
  if (method === "reflect" && next.kind === "windowed_sinc" && next.window.sampling !== "symmetric") {
    next = { ...next, window: { ...next.window, sampling: "symmetric" } as Window };
  }
  return next;
}

export function setMix<D extends KernelDesign>(d: D, mix: number): D {
  if (d.phase.type !== "intermediate") return d;
  return { ...d, phase: { ...d.phase, mix } };
}

/** Kernel designs left behind by a kind switch, so switching back restores them. */
export type KindMemory = Partial<Record<DesignKind, FilterDesign>>;

export function setKind(d: FilterDesign, kind: DesignKind, memory: KindMemory = {}): FilterDesign {
  if (d.kind === kind) return d;
  const based = d.based_on !== undefined ? { based_on: d.based_on } : {};
  const kept = memory[kind];
  if (kept) return { ...kept, ...based };
  switch (kind) {
    case "windowed_sinc": {
      if (d.kind === "lanczos") {
        const { lobes: _lobes, kind: _k, ...rest } = d;
        const base = { ...rest, kind: "windowed_sinc", window: { type: "kaiser", beta: DEFAULT_BETA, sampling: "periodic" }, length: { rule: "per_input", taps: DEFAULT_PER_INPUT_TAPS }, cutoff: { mode: "fraction", value: 1 } } as SincDesign;
        return { ...base, window: defaultWindow("kaiser", base) };
      }
      return { ...defaultDesign(), ...based };
    }
    case "optimal": {
      const src: KernelDesign = isKernel(d) ? d : defaultDesign();
      let next: OptimalDesign = {
        ...based,
        kind: "optimal",
        method: "equiripple",
        length: { rule: "per_input", taps: DEFAULT_OPTIMAL_TAPS },
        passband_end: DEFAULT_BAND.passband_end,
        stopband_start: DEFAULT_BAND.stopband_start,
        decimation: { length: "scale", odd: "down", base_taps: null },
        phase: src.phase,
        preserve_samples: false,
        rates: { accept: "any", fallback_window: null },
        numerics: { ...FIR_NUMERICS },
      };
      if (src.numerics.path === "fir_after") next = { ...next, numerics: { ...src.numerics } };
      return next;
    }
    case "lanczos": {
      const src: KernelDesign = d.kind === "windowed_sinc" || d.kind === "lanczos" ? d : defaultDesign();
      let next: LanczosDesign = {
        ...based,
        kind: "lanczos",
        lobes: DEFAULT_LOBES,
        decimation: src.decimation,
        phase: src.phase,
        preserve_samples: false,
        rates: { accept: "upsampling", fallback_window: null },
        numerics: src.numerics,
      };
      // The Lanczos kernel is built on the fir paths.
      if (next.numerics.path !== "fir" && next.numerics.path !== "fir_after") {
        next = { ...next, numerics: { ...FIR_NUMERICS }, decimation: { length: "scale", odd: "down", base_taps: null } };
        if (next.phase.type !== "linear" && next.phase.method === "reflect") next = { ...next, phase: { ...next.phase, method: "cepstral" } };
      }
      return next;
    }
    case "cascade":
      return { ...based, kind, stage: "fir" };
    case "interpolator":
      return { ...based, kind, method: "table_sinc" };
    case "block_fft":
      return { ...based, kind, block: { input: 16384 }, overlap: "quarter_average" };
  }
}

/** Powers of two a block FFT block can be: input 2^10..2^16, output 2^11..2^22. */
export function blockChoices(which: "input" | "output"): number[] {
  const [lo, hi] = which === "input" ? [10, 16] : [11, 22];
  const out: number[] = [];
  for (let e = lo; e <= hi; e++) out.push(2 ** e);
  return out;
}

export function blockSize(b: BlockSize): { which: "input" | "output"; size: number } {
  return "input" in b ? { which: "input", size: b.input } : { which: "output", size: b.output };
}

// ------------------------------------------------------------ comparing

function canonical(v: unknown): unknown {
  if (Array.isArray(v)) return v.map(canonical);
  if (v && typeof v === "object") {
    const o = v as Record<string, unknown>;
    return Object.fromEntries(
      Object.keys(o)
        .filter((k) => o[k] !== undefined)
        .sort()
        .map((k) => [k, canonical(o[k])]),
    );
  }
  return v;
}

/** The design's values as a stable string, `based_on` left out. */
export function designKey(d: FilterDesign): string {
  const { based_on: _b, ...rest } = d;
  return JSON.stringify(canonical(rest));
}

/** Deep equality of two designs' values (the basis name is not a value). */
export function sameDesign(a: FilterDesign, b: FilterDesign): boolean {
  return designKey(a) === designKey(b);
}

// ------------------------------------------------------------ plan timing

/** The nearest graph quantum to the 48 kHz target duration. Ties round up. */
export function scaledQuantum(quantum: number, rate: number): number {
  const referenceRate = 48000;
  const scaled = Math.min(8192 * referenceRate, Math.max(32 * referenceRate, Math.max(32, quantum) * Math.max(8000, rate)));
  const lower = 2 ** Math.floor(Math.log2(Math.floor(scaled / referenceRate)));
  return 2 * scaled >= 3 * lower * referenceRate ? 2 * lower : lower;
}

/** The chain block supplied to the engine at this graph rate. */
export function chainMaxBlock(quantum: number, rate: number): number {
  return Math.max(512, scaledQuantum(quantum, rate));
}

/** The input block used by the upsampler's FFT polyphase engine. */
export function upsamplerEngineBlock(quantum: number, rate: number): number {
  return Math.min(1024, chainMaxBlock(quantum, rate));
}

/**
 * The delay a design adds at a source rate, ms, from its plan: half the kernel
 * for a linear-phase kernel of known length, plus (at an integer ratio) the
 * partitioned convolution's block × the ratio, as `status.filter_latency_ms`
 * counts it. The block needs the engine's `quantum`; without it the figure is
 * the kernel's alone. Null when only the designed kernel can tell (minimum or
 * intermediate phase, an estimated length, the runtime kinds): the measured
 * response gives it then.
 */
export function planLatencyMs(d: FilterDesign, plan: DesignPlan, sourceRate: number, quantum?: number): number | null {
  if (!isKernel(d) || d.phase.type !== "linear" || !plan.grid_taps_exact || plan.grid_taps <= 0) return null;
  const gridRate = sourceRate * plan.grid_up;
  const kernelMs = ((plan.grid_taps - 1) / 2 + (plan.bridge?.delay_intermediate_frames ?? 0)) / gridRate * 1000;
  // A rational ratio runs a direct polyphase filter: no block delay.
  if (plan.grid_down !== 1 || plan.grid_up <= 1 || quantum === undefined) return kernelMs;
  return kernelMs + (upsamplerEngineBlock(quantum, sourceRate) / sourceRate) * 1000;
}

// ------------------------------------------------------------ summaries

function lengthShort(l: Length): string {
  switch (l.rule) {
    case "fixed":
      return fmtTaps(l.taps);
    case "per_input":
      return isStepped(l.taps) ? "compact" : `${fmtInt(l.taps)}/in`;
    case "output_span":
      return l.taps === "ladder" ? "constant time" : fmtTaps(l.taps);
    case "band":
      return "band";
    case "auto":
      return "auto";
  }
}

/** The design part of the sidebar line: "Kaiser 64k · linear". */
export function designSummary(d: FilterDesign): string {
  switch (d.kind) {
    case "windowed_sinc":
      return `${WINDOW_LABEL[d.window.type]} ${lengthShort(d.length)} · ${d.phase.type}`;
    case "lanczos":
      return `Lanczos ${d.lobes} · ${d.phase.type}`;
    case "optimal":
      return `${OPTIMAL_LABEL[d.method]} ${lengthShort(d.length)} · ${d.phase.type}`;
    case "cascade":
      return `Cascade ${CASCADE_LABEL[d.stage]}`;
    case "interpolator":
      return INTERP_LABEL[d.method];
    case "block_fft":
      return "Block FFT";
  }
}

// ------------------------------------------------------------ config patches

/**
 * Merge a patch into an upsampler config: a preset clears the design and a
 * design clears the preset (exactly one of them is set on the wire).
 */
export function patchUpsampler(cur: UpsamplerConfig, patch: Partial<UpsamplerConfig>): UpsamplerConfig {
  const target: RateTarget = patch.target ?? cur.target;
  if (patch.preset) return { target, preset: patch.preset, design: null };
  if (patch.design) return { target, preset: null, design: patch.design };
  return { ...cur, target };
}
