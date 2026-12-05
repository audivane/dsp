// Pure helpers for the effect stages (DC block, pitch, crossfeed, harmonics,
// limiter) and the dither list: defaults, sidebar summaries, and the small
// pieces of the engine's maths the views show (crossfeed level and
// response, harmonics layers, DC-block response). Ranges and formulas follow
// docs/control-plane.md and crates/dsp-core.

import type {
  ChainConfig,
  CrossfeedConfig,
  CrossfeedMode,
  StereoWidthShape,
  DcBlockConfig,
  DitherKind,
  EngineState,
  ChebyshevLayer,
  ClipDevice,
  ClipSide,
  HarmonicsClip,
  HarmonicsCrossover,
  HarmonicSign,
  HarmonicsBias,
  HarmonicsLoadLaw,
  HarmonicsConfig,
  LoadRef,
  HarmonicsLayer,
  HysteresisBassEq,
  TapeEq,
  TapeMachine,
  HarmonicsPreset,
  HarmonicsSystem,
  HarmonicsReadoutPoint,
  HarmonicsSag,
  HarmonicsScreen,
  HarmonicsSupply,
  HarmonicsTilt,
  OrderTilt,
  TiltShelf,
  LimiterConfig,
  LimiterMode,
  LimiterStatus,
  PitchConfig,
  PitchQuality,
  VarispeedConfig,
  CircuitPreset,
} from "../api/types";
import type { CircuitModel } from "../api/generated";
import { fmtRate } from "./format";
import { blankPath, configFromPath, newAmplifier, pathFromConfig, type HarmonicsPath, type LayerSettings } from "./harmonicsDevices";
import { fmtSpeedPercent } from "./varispeed";
import presetData from "../../../crates/protocol/src/harmonics_presets.json";

// ---------------------------------------------------------------- ranges

export const DC_CUTOFF = { min: 1, max: 20, def: 5 } as const;
export const BINAURAL_TRIM = { min: -12, max: 12 } as const;
export const CROSSFEED_CUTOFF = { min: 300, max: 2000 } as const;
export const CROSSFEED_FEED = { min: 1, max: 15 } as const;
/** Stereo width: the side gain `k` (1 = unchanged). */
export const STEREO_WIDTH = { min: 0, max: 2 } as const;
export const HARMONIC_DB = { min: -120, max: -20 } as const;
export const PITCH_CENTS = { min: -1200, max: 1200 } as const;
export const LIMITER_CEILING = { min: -6, max: 0, def: -0.5 } as const;
export const LIMITER_LOOKAHEAD = { min: 5, max: 20, def: 5 } as const;
export const LIMITER_RELEASE = { min: 10, max: 2000, def: 100 } as const;

const sign = (v: number, digits = 1) => (v > 0 ? "+" : v < 0 ? "−" : "") + Math.abs(v).toFixed(digits);
const trim = (v: number, digits = 1) => Number(v.toFixed(digits)).toString();

// ---------------------------------------------------------------- DC block

export function dcBlockOn(c: DcBlockConfig | null | undefined): boolean {
  return !!c && (c.enabled ?? true);
}

export function dcBlockSummary(c: DcBlockConfig | null | undefined): string {
  if (!dcBlockOn(c)) return "Off";
  return `${trim(c!.cutoff_hz)} Hz high-pass`;
}

/** Magnitude of the 2nd-order Butterworth high-pass at `f` (analog prototype; the engine prewarps), dB. */
export function dcBlockDb(cutoffHz: number, f: number): number {
  const r = Math.pow(f / cutoffHz, 4);
  return 10 * Math.log10(r / (1 + r));
}

// ---------------------------------------------------------------- pitch

export const PITCH_QUALITY: Record<PitchQuality, { label: string; latencyMs: number; title: string }> = {
  low: { label: "Low", latencyMs: 120, title: "Fastest: 120 ms window, 30 ms hop, least CPU. Adds an audible warble on pure tones (faint sidebands about 33 Hz either side, around −50 dB, and a few cents of pitch drift) and can smear transients. Fine for speech or a quick preview; High and Max are far cleaner." },
  high: { label: "High", latencyMs: 120, title: "The default: 120 ms window, 15 ms hop. Runs as Low above 192 kHz." },
  max: { label: "Max", latencyMs: 240, title: "240 ms window: the smoothest tone, twice the delay. Runs as High above 96 kHz." },
};

/** The quality the engine actually runs at a source rate (it steps down at high rates). */
export function effectivePitchQuality(q: PitchQuality, rate: number): PitchQuality {
  if (q === "max" && rate > 96000) return effectivePitchQuality("high", rate);
  if (q === "high" && rate > 192000) return "low";
  return q;
}

/** Effective shift in cents (same rule as `PitchConfig::effective_cents`). */
export function pitchCents(p: PitchConfig | null | undefined): number {
  if (!p) return 0;
  if (p.reference_hz != null && p.target_hz != null && p.reference_hz > 0 && p.target_hz > 0) {
    return 1200 * Math.log2(p.target_hz / p.reference_hz);
  }
  if (p.semitones != null) return p.semitones * 100;
  return p.cents;
}

/** Whether the shifter changes the sound (the engine's `is_active`): on, with a shift. */
export function pitchActive(p: PitchConfig | null | undefined): boolean {
  return !!p && p.enabled && pitchCents(p) !== 0;
}

export function pitchUsesTuning(p: PitchConfig | null | undefined): boolean {
  return !!p && p.reference_hz != null && p.target_hz != null;
}

/** "+3 st −14 ¢", "−50 ¢", "0". */
export function fmtCents(cents: number): string {
  const c = Math.round(cents * 10) / 10;
  if (c === 0) return "0 ¢";
  const st = Math.trunc(c / 100);
  const rest = Math.round((c - st * 100) * 10) / 10;
  const parts: string[] = [];
  if (st !== 0) parts.push(`${st > 0 ? "+" : "−"}${Math.abs(st)} st`);
  if (rest !== 0) parts.push(`${rest > 0 ? "+" : "−"}${trim(Math.abs(rest))} ¢`);
  return parts.join(" ");
}

/** A shift as cents only (the other ways of stating it cleared). */
export function pitchWithCents(p: PitchConfig, cents: number): PitchConfig {
  const c = Math.max(PITCH_CENTS.min, Math.min(PITCH_CENTS.max, Math.round(cents * 10) / 10));
  return { ...p, cents: c, semitones: null, reference_hz: null, target_hz: null };
}

/** A shift as a tuning change, reference → target Hz. */
export function pitchWithTuning(p: PitchConfig, referenceHz: number, targetHz: number): PitchConfig {
  return { ...p, cents: 0, semitones: null, reference_hz: referenceHz, target_hz: targetHz };
}

/**
 * The same shift as a tuning change (reference 440 Hz), for the Tuning
 * editor. The shift and the on/off state stay exactly as they were.
 */
export function pitchAsTuning(p: PitchConfig): PitchConfig {
  if (pitchUsesTuning(p)) return p;
  const c = pitchCents(p);
  return { ...p, cents: 0, semitones: null, reference_hz: 440, target_hz: 440 * Math.pow(2, c / 1200) };
}

/** The same shift in cents, for the Cents editor; the on/off state stays. */
export function pitchAsCents(p: PitchConfig): PitchConfig {
  if (!pitchUsesTuning(p) && p.semitones == null) return p;
  // Rounded only to 1e-9 cents, which clears float noise from the Hz round trip
  // but keeps the shift that was playing (the field rounds for display only).
  const c = Math.max(PITCH_CENTS.min, Math.min(PITCH_CENTS.max, Math.round(pitchCents(p) * 1e9) / 1e9));
  return { ...p, cents: c, semitones: null, reference_hz: null, target_hz: null };
}

export function pitchSummary(p: PitchConfig | null | undefined): string {
  if (!p || !p.enabled) return "Off";
  const c = pitchCents(p);
  if (c === 0) return "On · no shift";
  const q = PITCH_QUALITY[p.quality]?.label ?? p.quality;
  if (pitchUsesTuning(p)) return `${trim(p.reference_hz!)} → ${trim(p.target_hz!)} Hz · ${q.toLowerCase()}`;
  return `${fmtCents(c)} · ${q.toLowerCase()}`;
}

/** The Pitch page's one switch reads on when either pitch shift or varispeed is on. */
export function pitchPageOn(p: PitchConfig | null | undefined, v: VarispeedConfig | null | undefined): boolean {
  return !!p?.enabled || !!v?.enabled;
}

/** The sidebar line for the Pitch page: the shift and the speed, when set. */
export function pitchPageSummary(p: PitchConfig | null | undefined, v: VarispeedConfig | null | undefined): string {
  if (!pitchPageOn(p, v)) return "Off";
  const parts: string[] = [];
  if (p?.enabled && pitchCents(p) !== 0) parts.push(pitchSummary(p));
  if (v?.enabled && Math.abs(v.speed - 1) > 1e-9) parts.push(`${parts.length ? "speed" : "Speed"} ${fmtSpeedPercent(v.speed)}`);
  return parts.length ? parts.join(" · ") : "On · no shift";
}

// ---------------------------------------------------------------- crossfeed

export const CROSSFEED_MODES: { mode: CrossfeedMode; label: string; title: string }[] = [
  { mode: "none", label: "None", title: "No crossfeed: only the width acts." },
  { mode: "bs2b_default", label: "Default", title: "bs2b default: 700 Hz, 4.5 dB. A gentle, natural blend." },
  { mode: "bs2b_chu_moy", label: "Chu Moy", title: "bs2b Chu Moy: 700 Hz, 6 dB. Closer to speakers in a room." },
  { mode: "bs2b_jan_meier", label: "Jan Meier", title: "bs2b Jan Meier: 650 Hz, 9.5 dB. The lightest blend." },
  { mode: "linkwitz", label: "Linkwitz", title: "Linkwitz-style: 796 Hz, 6 dB, 0.3 ms delay at low frequencies. Mono stays exactly flat." },
  { mode: "bs2b_custom", label: "Custom", title: "Choose the cutoff and the feed level yourself." },
];

/** Inter-channel correlation of the stereo reference the engine matches loudness for (`MATCHED_CORRELATION`). */
export const CROSSFEED_MATCHED_CORRELATION = 0.5;

export function defaultCrossfeed(): CrossfeedConfig {
  return {
    enabled: true,
    mode: "bs2b_default",
    cutoff_hz: 700,
    feed_db: 4.5,
    width: 1,
    width_shape: "flat",
    width_corner_hz: 700,
    speaker_azimuth_deg: 30,
    speaker_elevation_deg: 0,
    binaural_left_trim_db: 0,
    binaural_right_trim_db: 0,
  };
}

/** The width's named steps: Mono, two narrower, unchanged, two wider. */
export const STEREO_WIDTH_DETENTS: { value: number; label: string }[] = [
  { value: 0, label: "Mono" },
  { value: 0.5, label: "−2" },
  { value: 0.75, label: "−1" },
  { value: 1, label: "0" },
  { value: 1.25, label: "+1" },
  { value: 1.5, label: "+2" },
];

export const STEREO_WIDTH_SHAPES: { shape: StereoWidthShape; label: string; title: string }[] = [
  { shape: "flat", label: "Flat", title: "The same width at every frequency, as on an M/S side level control." },
  { shape: "above_bass", label: "Above the bass", title: "The bass keeps its width; the width acts above about 700 Hz. Spares the ears inverted, wide bass." },
];

/** Side gain `k` of a config (an engine before the width has none: 1). */
export function stereoWidth(c: CrossfeedConfig): number {
  return c.width ?? 1;
}

/** The detent's name for `k` ("+1", "Mono"), else the number. */
export function stereoWidthLabel(k: number): string {
  return STEREO_WIDTH_DETENTS.find((d) => Math.abs(d.value - k) < 1e-9)?.label ?? k.toFixed(2);
}

/** The side gain in dB ("+1.9 dB"; "−∞ dB" for mono). */
export function stereoWidthSideDb(k: number): string {
  return k <= 0 ? "−∞ dB" : `${sign(20 * Math.log10(k), 1)} dB`;
}

/** True when the stage changes the signal (as `CrossfeedConfig::is_active`). */
export function crossfeedActive(c: CrossfeedConfig | null | undefined): boolean {
  return !!c && c.enabled && (c.mode !== "none" || stereoWidth(c) !== 1);
}

/** Effective `(cutoff_hz, feed_db)` (same as `CrossfeedConfig::effective_params`). */
export function crossfeedParams(c: CrossfeedConfig): { cutoffHz: number; feedDb: number } {
  switch (c.mode) {
    case "bs2b_default":
      return { cutoffHz: 700, feedDb: 4.5 };
    case "bs2b_chu_moy":
      return { cutoffHz: 700, feedDb: 6 };
    case "bs2b_jan_meier":
      return { cutoffHz: 650, feedDb: 9.5 };
    case "linkwitz":
      return { cutoffHz: 796.4, feedDb: 6 };
    default:
      return { cutoffHz: c.cutoff_hz, feedDb: c.feed_db };
  }
}

export function crossfeedOn(c: CrossfeedConfig | null | undefined): boolean {
  return !!c && c.enabled;
}

export function crossfeedLabel(mode: CrossfeedMode): string {
  if (mode === "binaural") return "Binaural (measured)";
  return CROSSFEED_MODES.find((m) => m.mode === mode)?.label ?? mode;
}

/** True when the stage is configured to use measured responses. */
export function crossfeedBinaural(c: CrossfeedConfig | null | undefined): boolean {
  return !!c && c.mode === "binaural";
}

export function crossfeedSummary(c: CrossfeedConfig | null | undefined): string {
  if (!crossfeedOn(c)) return "Off";
  const k = stereoWidth(c!);
  const width = k === 1 ? "" : k === 0 ? "Mono" : `Width ${stereoWidthLabel(k)}`;
  const shaped = width && c!.width_shape === "above_bass" ? `${width} above bass` : width;
  if (c!.mode === "none") return shaped ? shaped : "No crossfeed, width 0";
  if (c!.mode === "binaural") {
    const path = c!.binaural_path ?? "";
    const file = path.split(/[\\/]/).pop() || "no file";
    const az = c!.speaker_azimuth_deg ?? 30;
    const xf = `Binaural · ${file} · ±${Math.round(az)}°`;
    return shaped ? `${xf} · ${shaped}` : xf;
  }
  const { cutoffHz, feedDb } = crossfeedParams(c!);
  const xf = `${crossfeedLabel(c!.mode)} · ${Math.round(cutoffHz)} Hz, ${trim(feedDb)} dB`;
  return shaped ? `${xf} · ${shaped}` : xf;
}

interface OnePole {
  b0: number;
  b1: number;
  a1: number;
}

/** Exact L1 norm of a stable first-order section (as dsp-core's `l1_norm`). */
function l1(c: OnePole): number {
  const p = -c.a1;
  return Math.abs(c.b0) + Math.abs(c.b1 + c.b0 * p) / (1 - Math.abs(p));
}

/** Direct and cross paths, unscaled (ports `bs2b_design` / `complementary_design`). */
function crossfeedDesign(c: CrossfeedConfig, fs: number): { direct: OnePole; cross: OnePole } {
  const { cutoffHz, feedDb } = crossfeedParams(c);
  if (c.mode === "none") return { direct: { b0: 1, b1: 0, a1: 0 }, cross: { b0: 0, b1: 0, a1: 0 } };
  if (c.mode === "linkwitz") {
    const fc = Math.min(cutoffHz, 0.49 * fs);
    const r = Math.pow(10, feedDb / 20);
    const gc = 1 / (1 + r);
    const gd = r / (1 + r);
    const k = Math.tan((Math.PI * fc) / fs);
    const inv = 1 / (k + 1);
    const a1 = (k - 1) * inv;
    return {
      cross: { b0: gc * k * inv, b1: gc * k * inv, a1 },
      direct: { b0: (gd * k + 1) * inv, b1: (gd * k - 1) * inv, a1 },
    };
  }
  const gbLo = (feedDb * -5) / 6 - 3;
  const gbHi = feedDb / 6 - 3;
  const gLo = Math.pow(10, gbLo / 20);
  const gHi = 1 - Math.pow(10, gbHi / 20);
  const fcHi = cutoffHz * Math.pow(2, (gbLo - 20 * Math.log10(gHi)) / 12);
  const x = Math.exp((-2 * Math.PI * cutoffHz) / fs);
  const xh = Math.exp((-2 * Math.PI * fcHi) / fs);
  return {
    cross: { b0: gLo * (1 - x), b1: 0, a1: -x },
    direct: { b0: 1 - gHi * (1 - xh), b1: -xh, a1: -xh },
  };
}

/** Complex response of a first-order section at `f`: `[re, im]`. */
function onePoleResponse(c: OnePole, f: number, fs: number): [number, number] {
  const w = (2 * Math.PI * f) / fs;
  const cr = Math.cos(w);
  const si = Math.sin(w);
  const nr = c.b0 + c.b1 * cr;
  const ni = -c.b1 * si;
  const dr = 1 + c.a1 * cr;
  const di = -c.a1 * si;
  const den = dr * dr + di * di;
  return [(nr * dr + ni * di) / den, (ni * dr - nr * di) / den];
}

type Cx = [number, number];

/**
 * The whole stage as dsp-core builds it (`Kernel`): the crossfeed paths
 * scaled by `scale`, then the width `u = g·d` (or `g·HP₁(d)`), `L′ = L + u`.
 */
interface XfStage {
  direct: OnePole;
  cross: OnePole;
  crossfeed: boolean;
  scale: number;
  g: number;
  hp: OnePole | null;
}

function highPass(fc: number, fs: number): OnePole {
  const k = Math.tan((Math.PI * Math.min(fc, 0.49 * fs)) / fs);
  const inv = 1 / (k + 1);
  return { b0: inv, b1: -inv, a1: (k - 1) * inv };
}

function stageOf(c: CrossfeedConfig, fs: number, scale: number): XfStage {
  const { direct, cross } = crossfeedDesign(c, fs);
  const s = (p: OnePole): OnePole => ({ b0: p.b0 * scale, b1: p.b1 * scale, a1: p.a1 });
  return {
    direct: s(direct),
    cross: s(cross),
    crossfeed: c.mode !== "none",
    scale,
    g: (stereoWidth(c) - 1) / 2,
    hp: c.width_shape === "above_bass" ? highPass(c.width_corner_hz ?? 700, fs) : null,
  };
}

/** Direct and cross responses of the stage at `f`: `D′ = d + w`, `C′ = c − w`, `w = g·H·(d − c)`. */
function stagePaths(st: XfStage, f: number, fs: number): [Cx, Cx] {
  const d: Cx = st.crossfeed ? onePoleResponse(st.direct, f, fs) : [st.scale, 0];
  const c: Cx = st.crossfeed ? onePoleResponse(st.cross, f, fs) : [0, 0];
  if (st.g === 0) return [d, c];
  const [hr, hi] = st.hp ? onePoleResponse(st.hp, f, fs) : [1, 0];
  const er = d[0] - c[0];
  const ei = d[1] - c[1];
  const wr = st.g * (hr * er - hi * ei);
  const wi = st.g * (hr * ei + hi * er);
  return [
    [d[0] + wr, d[1] + wi],
    [c[0] - wr, c[1] - wi],
  ];
}

/** Exact worst-case peak gain of the stage, summed from its impulse response (as `Kernel::l1_bound`). */
function stageL1(st: XfStage): number {
  let p = 0;
  if (st.crossfeed) p = Math.max(Math.abs(st.direct.a1), Math.abs(st.cross.a1));
  if (st.hp && st.g !== 0) p = Math.max(p, Math.abs(st.hp.a1));
  const n = p > 0 ? Math.min(1e7, Math.max(1, Math.ceil(Math.log(1e-20) / Math.log(p)))) : 1;
  const z = [0, 0, 0, 0, 0];
  const step = (c: OnePole, i: number, x: number) => {
    const y = c.b0 * x + z[i];
    z[i] = c.b1 * x - c.a1 * y;
    return y;
  };
  let sum = 0;
  for (let i = 0; i <= n; i++) {
    const xl = i === 0 ? 1 : 0;
    let yl = xl * st.scale;
    let yr = 0;
    if (st.crossfeed) {
      yl = step(st.direct, 0, xl) + step(st.cross, 1, 0);
      yr = step(st.direct, 2, 0) + step(st.cross, 3, xl);
    }
    if (st.g !== 0) {
      const d = st.hp ? step(st.hp, 4, yl - yr) : yl - yr;
      yl += st.g * d;
      yr -= st.g * d;
    }
    sum += Math.abs(yl) + Math.abs(yr);
  }
  return sum;
}

/** IEC 61672 A-weighting power at `f` (1 at 1 kHz), as `loudness::a_weighting_db`. */
function aWeightPower(f: number): number {
  const f2 = f * f;
  const num = 12194 ** 2 * f2 * f2;
  const den = (f2 + 20.6 ** 2) * Math.sqrt((f2 + 107.7 ** 2) * (f2 + 737.9 ** 2)) * (f2 + 12194 ** 2);
  return Math.pow(10, (20 * Math.log10(num / den) + 1.9998584723051205) / 10);
}

/**
 * A-weighted, pink-referenced power gain of one output channel for stereo
 * input with inter-channel correlation `rho` (as dsp-core's
 * `analytic_offset_db` over `|H_d|² + |H_c|² + 2ρ·Re(H_d·conj H_c)`).
 */
function stereoLoudnessGain(st: XfStage, fs: number, rho: number): number {
  const fMax = Math.min(0.5 * fs, 20000);
  const points = 2048;
  const u0 = Math.log(20);
  const du = (Math.log(fMax) - u0) / points;
  let ref = 0;
  let out = 0;
  for (let i = 0; i < points; i++) {
    const f = Math.exp(u0 + (i + 0.5) * du);
    const w = aWeightPower(f);
    const [[dr, di], [cr, ci]] = stagePaths(st, f, fs);
    ref += w;
    out += w * (dr * dr + di * di + cr * cr + ci * ci + 2 * rho * (dr * cr + di * ci));
  }
  return out / ref;
}

/**
 * The constant gain the stage applies (linear): the crossfeed part's
 * loudness match (1 without crossfeed; the width is never compensated).
 * No cut for safety: the limiter and the output headroom handle the peaks.
 */
function crossfeedScale(c: CrossfeedConfig, fs: number): number {
  const unscaled = stageOf(c, fs, 1);
  if (!unscaled.crossfeed) return 1;
  return 1 / Math.sqrt(stereoLoudnessGain({ ...unscaled, g: 0 }, fs, CROSSFEED_MATCHED_CORRELATION));
}

/** The constant gain (dB) the stage applies: about 0 (its loudness match). */
export function crossfeedLevelDb(c: CrossfeedConfig, fs: number): number {
  if (c.mode === "binaural") return 0;
  return 20 * Math.log10(crossfeedScale(c, fs));
}

/** How far over the input's peak a worst-case signal can go, dB, width included. */
export function crossfeedPeakDb(c: CrossfeedConfig, fs: number): number {
  if (c.mode === "binaural") return 0;
  const st = stageOf(c, fs, crossfeedScale(c, fs));
  return 20 * Math.log10(st.g === 0 ? l1(st.direct) + l1(st.cross) : stageL1(st));
}

/** The stage's loudness change (dB) on typical stereo music (pink noise, correlation 0.5, A-weighted), width and level included. */
export function crossfeedLoudnessDb(c: CrossfeedConfig, fs: number): number {
  if (c.mode === "binaural") return 0;
  return 10 * Math.log10(stereoLoudnessGain(stageOf(c, fs, crossfeedScale(c, fs)), fs, CROSSFEED_MATCHED_CORRELATION));
}

const cxDb = ([re, im]: Cx) => 20 * Math.log10(Math.max(Math.hypot(re, im), 1e-12));

/** Direct (own ear) and cross (other ear) path levels in dB at `freqs`, the stage's level and width included. */
export function crossfeedResponse(c: CrossfeedConfig, fs: number, freqs: readonly number[]): { direct: number[]; cross: number[] } {
  if (c.mode === "binaural") {
    return { direct: freqs.map(() => 0), cross: freqs.map(() => -120) };
  }
  const st = stageOf(c, fs, crossfeedScale(c, fs));
  const paths = freqs.map((f) => stagePaths(st, f, fs));
  return { direct: paths.map((p) => cxDb(p[0])), cross: paths.map((p) => cxDb(p[1])) };
}

// ---------------------------------------------------------------- harmonics

/** Ranges of the layer parameters (docs/control-plane.md). */
export const HARMONIC_DRIVE = { min: -40, max: 24 } as const;
/** Clip curve ranges (`ClipSide`, `ClipBlocking`). */
export const CLIP_HEADROOM = { min: 0, max: 8 } as const;
export const CLIP_KNEE = { min: 1, max: 32 } as const;
/** Crossover ranges (`HarmonicsCrossover`). */
export const CROSSOVER_IDLE = { min: 0, max: 8 } as const;
export const CROSSOVER_FEEDBACK_DB = { min: 0, max: 80 } as const;
export const CROSSOVER_LOOP_HZ = { min: 1, max: 200000 } as const;
export const FLUX_CORNER = { min: 1, max: 5000 } as const;
export const FLUX_BOOST = { min: 0, max: 40 } as const;
export const FLUX_H3 = { min: -120, max: -3 } as const;
/** Level of the calibration sine, dB re full scale. */
export const FLUX_CAL_LEVEL = { min: -40, max: 30 } as const;
/** Transformer core: air gap (times the iron's reluctance), DC bias (of the knee), hysteresis scale. */
export const TRANSFORMER_GAP = { min: 0, max: 100 } as const;
export const TRANSFORMER_DC_BIAS = { min: -0.9, max: 0.9 } as const;
export const TRANSFORMER_HYSTERESIS = { min: 0, max: 4 } as const;
export const FLUX_CAL = { min: 5, max: 1000 } as const;
export const HYSTERESIS_H3 = { min: -120, max: -10 } as const;
export const HYSTERESIS_CAL = { min: 20, max: 5000 } as const;
/** Hysteresis bass EQ pair (corner Hz, boost into the core dB) and field offset (in units of the core's saturation knee). */
export const HYSTERESIS_EQ_HZ = { min: 20, max: 500 } as const;
export const HYSTERESIS_EQ_DB = { min: 0, max: 12 } as const;
export const HYSTERESIS_ASYMMETRY = { min: -1, max: 1 } as const;
/** Tape machine ranges (docs/control-plane.md, "Tape machine"). */
export const TAPE_SPEEDS_IPS = [3.75, 7.5, 15, 30] as const;
export const TAPE_SOL_GAP_DB = { min: -3, max: 16 } as const;
export const TAPE_BIAS_DB = { min: -3, max: 6 } as const;
export const TAPE_HEAD_BUMP_DB = { min: 0, max: 6 } as const;
export const TAPE_HEAD_BUMP_HZ = { min: 5, max: 300 } as const;
export const TAPE_GAP_UM = { min: 0, max: 10 } as const;
/** Tape formulations: the treble saturation output level at 10 kHz below the 1 kHz MOL, at 15 ips IEC (as the engine's `TAPE_FORMULATIONS`). */
export const TAPE_FORMULATIONS: readonly { id: string; name: string; gap: number }[] = [
  { id: "long_play", name: "Long play", gap: 1.5 },
  { id: "high_output", name: "High output", gap: 2.5 },
  { id: "mastering", name: "High output mastering", gap: 4.5 },
];
/** The most layers a stage holds. */
/** Tilt shelf ranges: corners as fundamental frequencies, Hz; rise in dB. */
export const TILT_LOW_HZ = { min: 20, max: 2000 } as const;
export const TILT_HIGH_HZ = { min: 200, max: 20000 } as const;
export const TILT_DB = { min: -24, max: 24 } as const;
/** Tilt shelf slopes on offer, dB/oct (shelf order 1–4), and each shelf's slope when `slope` is omitted. */
export const TILT_SLOPES = [6, 12, 18, 24] as const;
export const TILT_LOW_DEFAULT_SLOPE = 12;
export const TILT_HIGH_DEFAULT_SLOPE = 6;

/** `s` at slope `v` dB/oct; the default slope is stored as no `slope` at all. */
export function withShelfSlope(s: TiltShelf, v: number, defaultSlope: number): TiltShelf {
  const { slope: _old, ...rest } = s;
  return v === defaultSlope ? rest : { ...rest, slope: v };
}
/** Sag and bias ranges: sag depth in dB, bias depth as a fraction of full scale, envelope times in ms. */
export const SAG_DB = { min: 0, max: 6 } as const;
export const BIAS_DEPTH = { min: -0.25, max: 0.25 } as const;
export const ENVELOPE_MS = { min: 0.1, max: 10000 } as const;

/** Default signs for H2..H9: H3 negative (compressive), the others positive. */
export const HARMONIC_DEFAULT_SIGNS: ChebyshevLayer["signs"] = ["+", "-", "+", "+", "+", "+", "+", "+"];

/** The preset a new stage starts from (as the engine's `HarmonicsConfig::default()`). */
export const DEFAULT_HARMONICS_PRESET = "se_triode_high_mu";

export function defaultHarmonics(): HarmonicsConfig {
  const p = (presetData as unknown as HarmonicsPreset[]).find((x) => x.id === DEFAULT_HARMONICS_PRESET);
  if (!p) throw new Error(`missing harmonics preset ${DEFAULT_HARMONICS_PRESET}`);
  return configFromPath({ ...blankPath(true), devices: [{ ...newAmplifier("line"), approximation: { layers: [layerFromPreset(p)] } }] });
}

export function layerFromPreset(p: HarmonicsPreset): HarmonicsLayer {
  return { ...structuredClone(p.layer), enabled: true, preset: p.id } as HarmonicsLayer;
}

/** The listener's loads (impedance and response), one per jack level. */
export type KeptLoads = Partial<Record<string, { impedance: LoadRef; sections: LoadDevice["sections"] }>>;

/**
 * A system preset's wiring. With `keep`, the listener's load stays (their
 * speakers or headphones) unless the system carries its own: the load of
 * the system's jack level from `keep`, with the system's input nominal
 * (its calibration). A line preset keeps a line load and leaves the
 * speaker load in `keep` for the next speaker amp.
 */
export function configFromSystem(s: HarmonicsSystem, enabled = s.config.enabled, keep?: KeptLoads | null): HarmonicsConfig {
  // The engine calibrates the output for the load per system it names.
  const config = { ...structuredClone(s.config), enabled, ...(s.id ? { system: s.id } : {}) };
  return keep && !s.carries_load ? withLoads(config, keep) : config;
}

type LoadDevice = Extract<HarmonicsConfig["devices"][number], { kind: "load" }>;

function onlyLoad(c: HarmonicsConfig | null | undefined): LoadDevice | undefined {
  const loads = c?.devices.filter((d): d is LoadDevice => d.kind === "load") ?? [];
  return loads.length === 1 && loads[0].inputs.length === 1 ? loads[0] : undefined;
}

/** `loads` with `c`'s load (when it has one) at its jack level. */
export function loadsOf(c: HarmonicsConfig | null | undefined, loads: KeptLoads = {}): KeptLoads {
  const load = onlyLoad(c);
  if (!load) return loads;
  return { ...loads, [load.inputs[0].level]: { impedance: structuredClone(load.inputs[0].impedance), sections: structuredClone(load.sections) } };
}

/** `c` with the kept load of its load's jack level, if there is one. */
function withLoads(c: HarmonicsConfig, keep: KeptLoads): HarmonicsConfig {
  const load = onlyLoad(c);
  const kept = load && keep[load.inputs[0].level];
  if (!load || !kept) return c;
  const devices = c.devices.map((d) => d !== load ? d : {
    ...load,
    inputs: [{ ...load.inputs[0], impedance: structuredClone(kept.impedance) }],
    sections: structuredClone(kept.sections).map((section) => ({ ...section, input: load.inputs[0].id })),
  });
  return { ...c, devices };
}

const LOADS_KEY = "audivane.harmonics.listenerLoads";

/** The listener's loads remembered in this browser (empty when storage is unavailable). */
export function rememberedLoads(): KeptLoads {
  try {
    const v = JSON.parse(localStorage.getItem(LOADS_KEY) ?? "{}");
    return v && typeof v === "object" ? v as KeptLoads : {};
  } catch {
    return {};
  }
}

export function rememberLoads(loads: KeptLoads) {
  try {
    localStorage.setItem(LOADS_KEY, JSON.stringify(loads));
  } catch {
    // Storage unavailable: the loads last this session's switch only.
  }
}

export function stageSystem(c: HarmonicsConfig, systems: readonly HarmonicsSystem[] | null | undefined): HarmonicsSystem | undefined {
  return systems?.find((system) => !stageModified(c, system));
}

export function layerPresetId(layer: HarmonicsLayer): string | undefined {
  return "preset" in layer ? layer.preset : undefined;
}

export function layerDiffers(l: HarmonicsLayer, base: HarmonicsLayer): boolean {
  return !sameJson(layerParams(l), layerParams(base));
}

export function stageModified(c: HarmonicsConfig, system: HarmonicsSystem): boolean {
  // The load in use is not part of a system that does not carry one.
  // Which system a config was loaded from is not part of its wiring.
  const { enabled: _enabled, system: _system, ...wiring } = system.carries_load ? c : withLoads(c, loadsOf(system.config));
  const { enabled: _baselineEnabled, system: _baselineSystem, ...baseline } = configFromSystem(system);
  return !sameJson(wiring, baseline);
}

export function systemChain(s: HarmonicsSystem, presets: readonly HarmonicsPreset[]): string {
  return (pathFromConfig(s.config)?.devices ?? []).map((device) => harmonicsDeviceName(device, presets)).join(" → ");
}

/** A flat tilt (both shelves at 0 dB, low corner 100 Hz, high corner 2 kHz), as the engine's default. */
export function defaultTilt(): HarmonicsTilt {
  return { low: { hz: 100, db: 0 }, high: { hz: 2000, db: 0 } };
}

/** The shelves order `k` (2..9) gets: its override, else the layer's (low shelf on odd orders unless `low_even`). */
export function orderShelves(t: HarmonicsTilt, k: number): OrderTilt {
  const o = t.orders?.[k - 2];
  if (o) return o;
  return { low: { ...t.low, db: k % 2 === 1 || t.low_even ? t.low.db : 0 }, high: t.high };
}

/** Whether every order's shelves are at 0 dB (sounds as no tilt). */
export function tiltFlat(t: HarmonicsTilt | null | undefined): boolean {
  if (!t) return true;
  for (let k = 2; k <= 9; k++) {
    const o = orderShelves(t, k);
    if (o.low.db !== 0 || o.high.db !== 0) return false;
  }
  return true;
}

/** Sag at depth 0 with the engine's default times: what a layer without sag shows. */
export function defaultSag(): HarmonicsSag {
  return { depth_db: 0, attack_ms: 20, release_ms: 200 };
}

/** Bias at depth 0 with the engine's default times. */
export function defaultBias(): HarmonicsBias {
  return { depth: 0, attack_ms: 300, release_ms: 2000 };
}

/** Typical rail drop (dB) and time constants (ms) of each supply under a class AB stage (the engine's `HarmonicsSupply::typical`). */
export const SUPPLY_TYPICAL: Record<HarmonicsSupply, { depth_db: number; attack_ms: number; release_ms: number; label: string; title: string }> = {
  solid_state: { depth_db: 0.6, attack_ms: 20, release_ms: 100, label: "Solid-state, capacitor input", title: "About 7 % at full output (winding resistance and the reservoir's peak charging); falls in about 20 ms, recovers in about 100 ms." },
  solid_state_choke: { depth_db: 0.25, attack_ms: 40, release_ms: 80, label: "Solid-state, choke input", title: "About 3 %: the choke holds the current steady, so only the DC resistances drop; the LC filter answers in tens of ms." },
  tube_rectifier: { depth_db: 1.4, attack_ms: 30, release_ms: 250, label: "Tube rectifier, capacitor input", title: "About 15 %: the rectifier's own plate resistance and drop; a slower recovery, the swell such amps are known for." },
  tube_rectifier_choke: { depth_db: 0.7, attack_ms: 40, release_ms: 200, label: "Tube rectifier, choke input", title: "About 8 %: the rectifier's drop, steadied by the choke." },
  regulated: { depth_db: 0, attack_ms: 20, release_ms: 100, label: "Regulated", title: "A regulated rail holds its voltage: no sag (a class A stage's constant current draws none either)." },
};

/** A pentode screen supply's default: about 1 kOhm on 47 uF, 7 % at full power. */
export function defaultScreen(): HarmonicsScreen {
  return { depth_db: 0.6, attack_ms: 47, release_ms: 47 };
}

/** The rail and screen drops a sag applies (0 when regulated), dB. */
export const sagRailDb = (s: HarmonicsSag): number => (s.supply === "regulated" ? 0 : s.depth_db);
export const sagScreenDb = (s: HarmonicsSag): number => (s.supply === "regulated" ? 0 : (s.screen?.depth_db ?? 0));

export const sagOn = (s: HarmonicsSag | null | undefined): boolean => !!s && (sagRailDb(s) > 0 || sagScreenDb(s) > 0);
export const biasOn = (b: HarmonicsBias | null | undefined): boolean => !!b && b.depth !== 0;

/** Maximum applied sag in dB, with the receiver's own screen drop. */
export function layerSagDepth(l: ChebyshevLayer, layers: readonly HarmonicsLayer[]): number {
  const donor = l.shared_supply && layers[l.shared_supply.donor_layer];
  if (donor?.kind === "chebyshev" && donor.enabled && donor.amount > 0) {
    return (donor.sag ? sagRailDb(donor.sag) * donor.amount : 0) + (l.sag?.screen?.depth_db ?? 0) * l.amount;
  }
  return l.sag ? (sagRailDb(l.sag) + sagScreenDb(l.sag)) * l.amount : 0;
}

/** Whether the layer is a Chebyshev layer with sag or bias on. */
export function layerDynamic(l: HarmonicsLayer, layers: readonly HarmonicsLayer[]): boolean {
  return l.kind === "chebyshev" && l.enabled && l.amount > 0 && (layerSagDepth(l, layers) > 0 || biasOn(l.bias));
}

/** `c` with the sag of Chebyshev layer `i` replaced by `fn` of it (depth 0 when it has none). */
export function withSag(c: LayerSettings, i: number, fn: (s: HarmonicsSag) => HarmonicsSag): LayerSettings {
  return withLayer(c, i, (l) => (l.kind === "chebyshev" ? { ...l, sag: fn(l.sag ?? defaultSag()) } : l));
}

/** Load law range, and the exponent it starts from (a triode power stage's, from the device models). */
export const LOAD_EXPONENT = { min: -1, max: 1 } as const;
export const DEFAULT_LOAD_EXPONENT = 0.5;

export interface LoadLawProfile {
  readonly id: string;
  readonly label: string;
  readonly law: HarmonicsLoadLaw;
  readonly note: string;
}

/** Typical load-law setups by output stage class and feedback amount. */
export const LOAD_LAW_PROFILES: readonly LoadLawProfile[] = [
  { id: "se_triode", label: "SE triode", law: { exponent: 0.45, low_exponent: 0.7 }, note: "Single-ended power triode into an output transformer (steeper into bass primary and speaker dips)." },
  { id: "pp_triode", label: "PP triode", law: { exponent: 0.5, low_exponent: 0.65 }, note: "Push-pull triode pair into an output transformer." },
  { id: "pp_pentode_fb", label: "PP pentode (14 dB FB)", law: { exponent: 0.35, low_exponent: 0.45 }, note: "Push-pull pentode with moderate global feedback." },
  { id: "pp_pentode_low_fb", label: "PP pentode (6 dB FB)", law: { exponent: 0.1 }, note: "Push-pull pentode with light global feedback (near load-flat)." },
  { id: "otl_cf", label: "OTL cathode follower", law: { exponent: 0.6, low_exponent: 0.45 }, note: "Output-transformerless cathode follower into headphones (flattens below R_out toward 32 ohm)." },
  { id: "class_a_mosfet", label: "Class A MOSFET", law: { exponent: 1.0 }, note: "Zero-feedback class-A MOSFET source follower." },
  { id: "low_fb_ab", label: "Low-FB solid state", law: { exponent: 0.5 }, note: "Solid-state class AB stage with light global feedback." },
];

/** Whether a load law changes the distortion (matches Rust `HarmonicsLoadLaw::is_on`). */
export function loadLawOn(law: HarmonicsLoadLaw | null | undefined): boolean {
  return !!law && (law.exponent !== 0 || (law.low_exponent ?? 0) !== 0 || (law.primary_cutoff ?? 0) > 0 || (law.supply_gain ?? 0) > 0);
}

/** The effective exponent below nominal impedance (`low_exponent`, defaulting to `exponent`). */
export function loadLawEffectiveLow(law: HarmonicsLoadLaw): number {
  return law.low_exponent ?? law.exponent;
}

/** The profile id matching `law` (within slider resolution), or "" when custom. */
export function matchLoadLawProfile(law: HarmonicsLoadLaw): string {
  const lo = loadLawEffectiveLow(law);
  const hit = LOAD_LAW_PROFILES.find((p) => Math.abs(p.law.exponent - law.exponent) < 1e-6 && Math.abs(loadLawEffectiveLow(p.law) - lo) < 1e-6);
  return hit ? hit.id : "";
}

/**
 * `c` with the load law of Chebyshev layer `i` set (`null`: off). The
 * exponents are `law`'s exactly (an absent `low_exponent` clears it); every
 * other field (primary cutoff, supply gain, oversampling)
 * carries over unless `law` sets it.
 */
export function withLoadLaw(c: LayerSettings, i: number, law: HarmonicsLoadLaw | null): LayerSettings {
  return withLayer(c, i, (l) => {
    if (l.kind !== "chebyshev") return l;
    const { load_law: previous, ...rest } = l;
    if (!law) return rest;
    const kept: Partial<HarmonicsLoadLaw> = { ...previous };
    delete kept.exponent;
    delete kept.low_exponent;
    const next = { ...kept, ...law } as HarmonicsLoadLaw;
    for (const k of Object.keys(next) as (keyof HarmonicsLoadLaw)[]) if (next[k] === undefined || next[k] === false) delete next[k];
    return { ...rest, load_law: next };
  });
}

/** `c` with the load law of layer `i` changed by `fn` (no law: unchanged). */
export function editLoadLaw(c: LayerSettings, i: number, fn: (law: HarmonicsLoadLaw) => HarmonicsLoadLaw): LayerSettings {
  const l = c.layers[i];
  if (l?.kind !== "chebyshev" || !l.load_law) return c;
  const next = fn({ ...l.load_law });
  for (const k of Object.keys(next) as (keyof HarmonicsLoadLaw)[]) if (next[k] === undefined || next[k] === false) delete next[k];
  return withLayer(c, i, (x) => (x.kind === "chebyshev" ? { ...x, load_law: next } : x));
}

const limitSide = (headroom: number, knee: number): ClipSide => ({ headroom, knee, conduct: 1, onset: 0.05, conduct_from: 0 });

/** The editor's starting clip curve for `device` (as `HarmonicsClip::for_device`; presets carry fitted ones). */
export function clipForDevice(device: ClipDevice): HarmonicsClip {
  switch (device) {
    case "triode":
      return { device, positive: { headroom: 1, knee: 2, conduct: 0.15, onset: 0.05, conduct_from: 0 }, negative: limitSide(0.4, 2.5), blocking: { charge_ms: 2, recover_ms: 50 } };
    case "pentode":
      return { device, positive: { headroom: 0.15, knee: 4, conduct: 0.15, onset: 0.05, conduct_from: 0 }, negative: limitSide(0.4, 2.5), blocking: { charge_ms: 2, recover_ms: 50 } };
    case "solid_state":
      return { device, positive: limitSide(0.1, 12), negative: limitSide(0.1, 12), recovery_ms: 0.05 };
    case "class_d":
      return { device, positive: limitSide(0.12, 32), negative: limitSide(0.12, 32) };
    default:
      return { device: "generic", positive: limitSide(0.3, 3), negative: limitSide(0.3, 3) };
  }
}

/** `c` with the clip curve of Chebyshev layer `i` replaced (`null`: the generic one). */
export function withClip(c: LayerSettings, i: number, clip: HarmonicsClip | null): LayerSettings {
  return withLayer(c, i, (l) => {
    if (l.kind !== "chebyshev") return l;
    const { clip: _, ...rest } = l;
    return clip ? { ...rest, clip } : rest;
  });
}

/** `c` with the crossover of Chebyshev layer `i` replaced (`null`: none). */
export function withCrossover(c: LayerSettings, i: number, x: HarmonicsCrossover | null): LayerSettings {
  return withLayer(c, i, (l) => {
    if (l.kind !== "chebyshev") return l;
    const { crossover: _, ...rest } = l;
    return x ? { ...rest, crossover: x } : rest;
  });
}

/** `c` with the bias of Chebyshev layer `i` replaced by `fn` of it (depth 0 when it has none). */
export function withBias(c: LayerSettings, i: number, fn: (b: HarmonicsBias) => HarmonicsBias): LayerSettings {
  return withLayer(c, i, (l) => (l.kind === "chebyshev" ? { ...l, bias: fn(l.bias ?? defaultBias()) } : l));
}

/** The tilt with defaults filled in for comparing (`null` when flat). */
function tiltParams(t: HarmonicsTilt | null | undefined): unknown {
  if (!t || tiltFlat(t)) return null;
  // A 0 dB shelf's slope changes nothing.
  const shelf = (s: TiltShelf, d: number) => ({ hz: s.hz, db: s.db, slope: s.db === 0 ? null : (s.slope ?? d) });
  const pair = (o: OrderTilt) => ({ low: shelf(o.low, TILT_LOW_DEFAULT_SLOPE), high: shelf(o.high, TILT_HIGH_DEFAULT_SLOPE) });
  return { ...pair(t), low_even: !!t.low_even, orders: Array.from({ length: 8 }, (_, i) => { const o = t.orders?.[i]; return o ? pair(o) : null; }) };
}

/** The layer's parameters only (no `enabled`, no `preset`), with defaults filled in, for comparing. */
function layerParams(l: HarmonicsLayer): unknown {
  if (l.kind === "chebyshev") {
    return {
      kind: l.kind,
      levels_db: l.levels_db.map((x) => x ?? null),
      signs: [...l.signs],
      invert_even: !!l.invert_even,
      drive_db: l.drive_db,
      amount: l.amount,
      tilt: tiltParams(l.tilt),
      // Depth 0 sounds as none.
      sag: sagOn(l.sag) || (l.shared_supply && (l.sag?.screen?.depth_db ?? 0) > 0) ? l.sag : null,
      shared_supply: l.shared_supply ? { donor_layer: l.shared_supply.donor_layer, rc_ms: l.shared_supply.rc_ms } : null,
      bias: biasOn(l.bias) ? l.bias : null,
      load_law: loadLawOn(l.load_law) ? {
        exponent: l.load_law!.exponent,
        low_exponent: loadLawEffectiveLow(l.load_law!),
        oversample: l.load_law!.oversample ?? false,
        supply_gain: l.load_law!.supply_gain ?? 0,
        primary_cutoff: l.load_law!.primary_cutoff ?? 0,
      } : null,
      clip: l.clip ?? null,
      // Class A adds no crossover.
      crossover: l.crossover && l.crossover.class !== "a" ? l.crossover : null,
    };
  }
  if (l.kind === "flux") {
    // A link that is off sounds as none.
    const link = l.follow_output?.enabled ? { power_ratio: l.follow_output.power_ratio, headroom_db: l.follow_output.headroom_db ?? 0 } : null;
    const t = l.transformer ? { material: l.transformer.material, gap: l.transformer.gap ?? 0, dc_bias: l.transformer.dc_bias ?? 0, hysteresis: l.transformer.hysteresis ?? 1 } : null;
    return {
      kind: l.kind,
      corner_hz: l.corner_hz,
      max_boost_db: l.max_boost_db,
      target_h3_db: l.target_h3_db,
      calibration_hz: l.calibration_hz,
      calibration_level_db: l.calibration_level_db ?? 0,
      calibration_thd: !!l.calibration_thd,
      transformer: t,
      follow_output: link,
    };
  }
  return {
    kind: l.kind,
    saturation: l.saturation,
    width: l.width,
    amount: l.amount,
    target_h3_db: l.target_h3_db,
    calibration_hz: l.calibration_hz,
    // Switched off, or at 0 dB / 0, sounds as none.
    bass_eq: hysteresisEqOn(l.bass_eq) ? { hz: l.bass_eq!.hz, db: l.bass_eq!.db } : null,
    asymmetry: l.asymmetry ? l.asymmetry : null,
    // Switched off sounds as none.
    machine: l.machine && l.machine.enabled !== false ? { ...tapeMachineDefaults(), ...l.machine, enabled: true } : null,
  };
}

/** A tape machine's fields with their defaults filled (the preset data leaves some out). */
export function tapeMachineDefaults(): TapeMachine {
  return { enabled: true, speed_ips: 15, eq: "iec", sol_gap_db: 2.5, bias_db: 0, head_bump_db: 0, head_bump_hz: undefined, gap_um: 0 };
}

/** The EQ standards a tape speed has curves for (AES is the 30 ips one). */
export function tapeEqsAt(speed: number): TapeEq[] {
  return speed === 30 ? ["aes"] : ["nab", "iec"];
}

/** The head bump's peak frequency when the machine leaves it to the speed, Hz. */
export function tapeHeadBumpHz(m: TapeMachine): number {
  return m.head_bump_hz ?? (10 / 3) * m.speed_ips;
}

/** Whether a hysteresis layer's bass EQ pair changes the sound. */
export function hysteresisEqOn(eq: HysteresisBassEq | null | undefined): boolean {
  // `enabled` defaults to true (the preset data leaves it out).
  return !!eq && eq.enabled !== false && eq.db !== 0;
}

/** The bass EQ a hysteresis layer starts from when switched on (as the studio tape preset's). */
export function defaultHysteresisEq(): HysteresisBassEq {
  return { enabled: true, hz: 110, db: 3.5 };
}

/**
 * Whether the layer differs from the preset it started from (`null`: it
 * names no preset, or one this engine does not list).
 */
export function layerModified(l: HarmonicsLayer, presets: readonly HarmonicsPreset[]): boolean | null {
  const id = layerPresetId(l);
  const p = id ? presets.find((x) => x.id === id) : undefined;
  if (!p) return null;
  return JSON.stringify(layerParams(l)) !== JSON.stringify(layerParams(p.layer));
}

/** The layer back at its preset's parameters (kept on or off); unchanged when it has none. */
export function resetLayer(l: HarmonicsLayer, presets: readonly HarmonicsPreset[]): HarmonicsLayer {
  const id = layerPresetId(l);
  const p = id ? presets.find((x) => x.id === id) : undefined;
  return p ? { ...layerFromPreset(p), enabled: l.enabled } : l;
}

/** Per-kind labels: the tag shown on a layer, and the name of one built by hand. */
export const LAYER_KINDS: Record<HarmonicsLayer["kind"], { tag: string; customName: string }> = {
  chebyshev: { tag: "Chebyshev", customName: "Custom Chebyshev" },
  flux: { tag: "Flux", customName: "Custom flux" },
  hysteresis: { tag: "Hysteresis", customName: "Custom hysteresis" },
};

/** The layer's display name: its preset's, else "Custom" and its kind. */
export function layerName(l: HarmonicsLayer, presets: readonly HarmonicsPreset[] = []): string {
  const id = layerPresetId(l);
  const p = id ? presets.find((x) => x.id === id) : undefined;
  if (p) return p.name;
  if (id) return id;
  return LAYER_KINDS[l.kind].customName;
}

/** `c` with layer `i` replaced by `fn` of it. */
export function withLayer(c: LayerSettings, i: number, fn: (l: HarmonicsLayer) => HarmonicsLayer): LayerSettings {
  const layers = c.layers.map((l, j) => (j === i ? fn(l) : l));
  return { ...c, layers: layers.map((l, j) => remapSupply(l, (i) => {
    const donor = layers[i];
    return i !== j && donor?.kind === "chebyshev" && !donor.shared_supply ? i : -1;
  })) };
}

function remapSupply(layer: HarmonicsLayer, index: (i: number) => number): HarmonicsLayer {
  if (layer.kind !== "chebyshev" || !layer.shared_supply) return layer;
  const donor_layer = index(layer.shared_supply.donor_layer);
  if (donor_layer === layer.shared_supply.donor_layer) return layer;
  return { ...layer, shared_supply: donor_layer < 0 ? undefined : { ...layer.shared_supply, donor_layer } };
}

/** Remove a layer, clearing its taps and keeping the other taps wired. */
export function removeLayer(c: LayerSettings, i: number): LayerSettings {
  const layers = c.layers.filter((_, j) => j !== i)
    .map((l) => remapSupply(l, (j) => j === i ? -1 : j > i ? j - 1 : j));
  return { ...c, layers };
}

/** `c` with layer `i` moved to position `to` (the others keep their order); `c` itself when either is out of range. */
export function moveLayer(c: LayerSettings, i: number, to: number): LayerSettings {
  const n = c.layers.length;
  if (i === to || i < 0 || to < 0 || i >= n || to >= n) return c;
  const layers = [...c.layers];
  const [l] = layers.splice(i, 1);
  layers.splice(to, 0, l);
  return { ...c, layers: layers.map((l) => remapSupply(l, (j) => movedIndex(j, i, to) ?? j)) };
}

/** Where the open layer card goes after layer `i` moves to `to`. */
export function movedIndex(open: number | null, i: number, to: number): number | null {
  if (open === null) return null;
  if (open === i) return to;
  if (i < open && to >= open) return open - 1;
  if (i > open && to <= open) return open + 1;
  return open;
}

/** `c` with one Chebyshev order of layer `i` set (index 0 is H2; null = off). */
export function withOrderLevel(c: LayerSettings, i: number, order: number, db: number | null): LayerSettings {
  return withLayer(c, i, (l) => {
    if (l.kind !== "chebyshev") return l;
    const levels_db = [...l.levels_db] as ChebyshevLayer["levels_db"];
    levels_db[order] = db;
    return { ...l, levels_db };
  });
}

/** `c` with one Chebyshev order's sign of layer `i` set. */
export function withOrderSign(c: LayerSettings, i: number, order: number, sign: HarmonicSign): LayerSettings {
  return withLayer(c, i, (l) => {
    if (l.kind !== "chebyshev") return l;
    const signs = [...l.signs] as ChebyshevLayer["signs"];
    signs[order] = sign;
    return { ...l, signs };
  });
}

/** `c` with the tilt of Chebyshev layer `i` replaced by `fn` of it (a flat default when it has none). */
export function withTilt(c: LayerSettings, i: number, fn: (t: HarmonicsTilt) => HarmonicsTilt): LayerSettings {
  return withLayer(c, i, (l) => (l.kind === "chebyshev" ? { ...l, tilt: fn(l.tilt ?? defaultTilt()) } : l));
}

/** `t` with order `k`'s (2..9) override set (`null`: back to the layer's shelves); `orders` dropped when none is left. */
export function withOrderTilt(t: HarmonicsTilt, k: number, o: OrderTilt | null): HarmonicsTilt {
  const orders = Array.from({ length: 8 }, (_, i) => (i === k - 2 ? o : (t.orders?.[i] ?? null))) as NonNullable<HarmonicsTilt["orders"]>;
  const { orders: _old, ...rest } = t;
  return orders.some((x) => x) ? { ...rest, orders } : rest;
}

/** Orders in a readout point, H2..H15 (the protocol's `HARMONICS_READOUT_ORDERS`). */
export const HARMONICS_READOUT_ORDERS = 14;

/** The lowest frequency of a readout's `freq_sweep` at one input level whose orders fold past Nyquist (`aliased`), if any. */
export function firstAliasedFreq(freqSweep: readonly HarmonicsReadoutPoint[] | undefined, levelDbfs: number): number | undefined {
  const f = (freqSweep ?? []).filter((p) => p.input_dbfs === levelDbfs && (p.aliased?.length ?? 0) > 0).map((p) => p.freq_hz);
  return f.length ? Math.min(...f) : undefined;
}

/**
 * THD and each order against frequency at one input level, from a readout's
 * `freq_sweep`. `above[k][i]`: order k + 2 lands above Nyquist at point i
 * (listed in its `aliased`, so not a level of that harmonic).
 */
export function freqCurves(
  freqSweep: readonly HarmonicsReadoutPoint[] | undefined,
  levelDbfs: number,
): { freqs: number[]; thd: number[]; orders: number[][]; above: boolean[][]; gain: number[] } {
  const pts = (freqSweep ?? []).filter((p) => p.input_dbfs === levelDbfs).sort((a, b) => a.freq_hz - b.freq_hz);
  return {
    freqs: pts.map((p) => p.freq_hz),
    thd: pts.map((p) => p.thd_db),
    orders: Array.from({ length: HARMONICS_READOUT_ORDERS }, (_, k) => pts.map((p) => p.harmonics_db[k])),
    above: Array.from({ length: HARMONICS_READOUT_ORDERS }, (_, k) => pts.map((p) => (p.aliased ?? []).some((a) => a.order === k + 2))),
    gain: pts.map((p) => p.gain_db),
  };
}

/** Harmonic levels against input level, per order, from a readout's `sweep` at one tone. */
export function sweepCurves(sweep: readonly HarmonicsReadoutPoint[] | undefined, freqHz: number): { levels: number[]; orders: number[][] } {
  const pts = (sweep ?? []).filter((p) => p.freq_hz === freqHz).sort((a, b) => a.input_dbfs - b.input_dbfs);
  return { levels: pts.map((p) => p.input_dbfs), orders: Array.from({ length: HARMONICS_READOUT_ORDERS }, (_, k) => pts.map((p) => p.harmonics_db[k])) };
}

/**
 * Signed amplitudes a2..a9 of the enabled Chebyshev layers, summed (signs,
 * `invert_even` and `amount`; drive taken as 0 dB). Flux layers are not
 * counted: the engine's `harmonics_readout` has the exact figures.
 */
function harmonicAmplitudes(c: LayerSettings): number[] {
  const a = [0, 0, 0, 0, 0, 0, 0, 0];
  for (const l of c.layers) {
    if (l.kind !== "chebyshev" || !l.enabled) continue;
    l.levels_db.forEach((db, i) => {
      if (db === null || db === undefined) return;
      let sign = l.signs[i] === "-" ? -1 : 1;
      if (l.invert_even && i % 2 === 0) sign = -sign;
      a[i] += sign * l.amount * Math.pow(10, db / 20);
    });
  }
  return a;
}

/**
 * Worst-case peak gain for a full-scale input, dB: how far over full scale
 * the stage can go (it is not turned down for it; the limiter and the
 * output headroom are). A grid estimate of the engine's certified bound
 * (its DC blocker's first tap taken as 1) for the Chebyshev layers.
 */
export function harmonicsPeakDb(c: LayerSettings): number {
  // a[k] for k = 2..9, signed.
  const a = [0, 0, ...harmonicAmplitudes(c)];
  let maxO = -Infinity;
  let minO = Infinity;
  let maxE = -Infinity;
  let minE = Infinity;
  let maxAll = 0;
  const N = 4096;
  for (let i = 0; i <= N; i++) {
    const x = -1 + (2 * i) / N;
    // x + Σ a_k (T_k(x) − T_k(0)), T_k by the recurrence; T_k(0) = ±1 for even k.
    let prev = 1;
    let t = x;
    let e = 0;
    let o = x;
    for (let k = 2; k <= 9; k++) {
      const next = 2 * x * t - prev;
      prev = t;
      t = next;
      if (k % 2 === 0) e += a[k] * (t - (k % 4 === 0 ? 1 : -1));
      else o += a[k] * t;
    }
    maxO = Math.max(maxO, o + e);
    minO = Math.min(minO, o + e);
    maxE = Math.max(maxE, e);
    minE = Math.min(minE, e);
    maxAll = Math.max(maxAll, Math.abs(o + e));
  }
  const bound = c.dc_block ? Math.max(maxO - minE, maxE - minO) : maxAll;
  return 20 * Math.log10(bound);
}

export function harmonicsOn(c: HarmonicsConfig | null | undefined): boolean {
  return !!c && c.enabled;
}

export const CIRCUIT_KINDS: Record<CircuitModel["kind"], string> = {
  se_triode: "SE triode amp",
  pp_triode: "PP triode amp",
  pp_pentode: "PP pentode amp",
  ss_feedback: "Class AB solid state",
  mosfet_follower: "Class A follower",
  line_stage: "Tube line stage",
};

export function harmonicsDeviceName(device: HarmonicsPath["devices"][number], presets: readonly HarmonicsPreset[] = [], circuits: readonly CircuitPreset[] = []): string {
  if (device.kind === "load_box") return "Load box";
  const preset = circuits.find((item) => item.id === device.preset);
  if (preset) return preset.name;
  const model = device.circuit?.model;
  if (model) return model.kind === "line_stage" && model.load.kind === "output_stage" ? "OTL headphone amp" : CIRCUIT_KINDS[model.kind];
  const first = device.approximation?.layers[0];
  return first ? layerName(first, presets) : device.output.level === "speaker" ? "Power amplifier" : "Line device";
}

export function harmonicsSummary(c: HarmonicsConfig | null | undefined, presets: readonly HarmonicsPreset[] = [], circuitPresets: readonly CircuitPreset[] = []): string {
  if (!c?.enabled) return "Off";
  const devices = pathFromConfig(c)?.devices ?? [];
  if (!devices.length) return "No devices";
  const names = devices.map((device) => harmonicsDeviceName(device, presets, circuitPresets));
  return names.length <= 2 ? names.join(" + ") : `${names[0]} + ${names.length - 1} more`;
}

/** Whether two JSON values are equal, whatever their objects' key order (the engine and the shipped JSON order keys differently). */
export function sameJson(a: unknown, b: unknown): boolean {
  if (a === b) return true;
  if (typeof a !== "object" || typeof b !== "object" || a === null || b === null) return false;
  if (Array.isArray(a) !== Array.isArray(b)) return false;
  const ka = Object.keys(a).filter((k) => (a as Record<string, unknown>)[k] !== undefined);
  const kb = Object.keys(b).filter((k) => (b as Record<string, unknown>)[k] !== undefined);
  return ka.length === kb.length && ka.every((k) => sameJson((a as Record<string, unknown>)[k], (b as Record<string, unknown>)[k]));
}

// ---------------------------------------------------------------- limiter

export function defaultLimiter(): LimiterConfig {
  return { mode: "auto_headroom", ceiling_dbfs: LIMITER_CEILING.def, lookahead_ms: LIMITER_LOOKAHEAD.def, release_ms: LIMITER_RELEASE.def };
}

/** The Limiter line: the ceiling and the virtual DAC headroom ("−0.5 dBTP, headroom Auto"). The limiter always runs: a missing config is the default, `off` plays as `limit`. */
export function limiterSummary(c: LimiterConfig | null | undefined): string {
  const lim = c ?? defaultLimiter();
  return `${sign(lim.ceiling_dbfs)} dBTP, headroom ${lim.mode === "auto_headroom" ? "Auto" : "Off"}`;
}

/** The look-ahead delay the engine adds at an output rate: whole frames, rounded up. */
export function limiterDelay(lookaheadMs: number, outputRate: number): { frames: number; ms: number } {
  if (!(outputRate > 0)) return { frames: 0, ms: lookaheadMs };
  const frames = Math.ceil((outputRate * lookaheadMs) / 1000 - 1e-9);
  return { frames, ms: (frames / outputRate) * 1000 };
}

/** "onsets" in limit mode, "headroom steps" in auto mode. */
export function limiterEventLabel(mode: LimiterMode): string {
  return mode === "auto_headroom" ? "headroom steps" : "onsets";
}

// ---------------------------------------------------------------- dither

export interface DitherInfo {
  kind: DitherKind;
  label: string;
  group: "dither" | "shaping";
  text: string;
  /** Lowest output rate the mode is meant for, Hz, or null for any. */
  minRate: number | null;
  /** Rate advice in words, or null. */
  rateNote: string | null;
}

export const DITHERS: DitherInfo[] = [
  { kind: "none", label: "Off", group: "dither", text: "Plain rounding: the rounding error stays tied to the signal (low-level distortion).", minRate: null, rateNote: null },
  { kind: "tpdf", label: "TPDF", group: "dither", text: "Triangular dither: flat noise that does not follow the music. The safe default.", minRate: null, rateNote: null },
  { kind: "headroom_tpdf", label: "TPDF + headroom", group: "dither", text: "Triangular dither with 1 LSB of headroom kept free, so rounding never clips.", minRate: null, rateNote: null },
  { kind: "rectangular", label: "Rectangular", group: "dither", text: "Uniform dither: simple, with a higher noise floor than TPDF.", minRate: null, rateNote: null },
  { kind: "gaussian", label: "Gaussian", group: "dither", text: "Gaussian dither: quieter in silence, but the error depends a little on the signal.", minRate: null, rateNote: null },
  {
    kind: "highpass_tpdf",
    label: "High-pass TPDF",
    group: "dither",
    text: "Triangular dither with its noise moved up in frequency (the rounding error itself is not shaped).",
    minRate: 88200,
    rateNote: "Best at 88.2 kHz or higher.",
  },
  {
    kind: "shaped",
    label: "Classic shaped",
    group: "shaping",
    text: "The original noise shaper: adapts to the rate and pushes noise where hearing is least sensitive. Plain TPDF below 44.1 kHz. Most useful at 16 bits.",
    minRate: null,
    rateNote: null,
  },
  { kind: "feedback1", label: "Gentle", group: "shaping", text: "One-tap error feedback: a gentle cut of noise in the audio band.", minRate: 88200, rateNote: "Best at 88.2 kHz or higher." },
  { kind: "feedback5", label: "Broad", group: "shaping", text: "Five-tap error feedback: a broad cut of noise in the audio band (about 9 dB at 352.8 kHz).", minRate: 88200, rateNote: "Best at 88.2 kHz or higher." },
  {
    kind: "resonant5",
    label: "Resonant 5",
    group: "shaping",
    text: "Fifth-order shaper with two resonators: a deep cut in the audio band at very high rates.",
    minRate: 352800,
    rateNote: "Needs 352.8 kHz or higher, strongest at 705.6 kHz; at lower rates it adds audible noise.",
  },
  {
    kind: "resonant9",
    label: "Resonant 9",
    group: "shaping",
    text: "Ninth-order shaper with two resonators: about 24 dB less audio-band noise at 352.8 kHz.",
    minRate: 352800,
    rateNote: "Needs 352.8 kHz or higher; at 176.4 kHz it leaves a noise peak near 18 kHz.",
  },
  {
    kind: "integrator15",
    label: "Deep 15",
    group: "shaping",
    text: "Fifteenth-order shaper: the deepest audio-band cut (about 48 dB at 705.6 kHz), 16 LSB of headroom.",
    minRate: 352800,
    rateNote: "Needs 352.8 kHz or higher, preferably 705.6 kHz; below that it raises audible noise.",
  },
];

export function ditherInfo(kind: DitherKind): DitherInfo | undefined {
  return DITHERS.find((d) => d.kind === kind);
}

/** Advice when the output runs below the rate a mode is made for, or null. */
export function ditherRateWarning(kind: DitherKind, outputRate: number | null | undefined): string | null {
  const d = ditherInfo(kind);
  if (!d?.minRate || !outputRate || outputRate >= d.minRate) return null;
  return `${d.rateNote} The output runs at ${fmtRate(outputRate)} now.`;
}

// ---------------------------------------------------------------- the chain

/** Whether each new stage is doing anything (for the sidebar power buttons). */
export function stagesOn(chain: ChainConfig) {
  return {
    dc_block: dcBlockOn(chain.dc_block),
    // The power button shows `enabled`: on at 0 cents is on, as a no-op.
    pitch: !!chain.pitch?.enabled,
    crossfeed: crossfeedOn(chain.crossfeed),
    harmonics: harmonicsOn(chain.harmonics),
    limiter: !!chain.limiter && chain.limiter.mode !== "off",
  };
}

// ---------------------------------------------------------------- telemetry

/**
 * State text for the Limiter view's gain-reduction meter.
 *
 * The engine's `MeterBank` retains `limiter.active` from the last processed
 * block after playback stops, so pair it with `status.state === "playing"`
 * (when status is known) to distinguish audio flowing through the limiter
 * from stopped/idle states.
 */
export function limiterMeterState(
  lim: LimiterStatus | undefined,
  engineState: EngineState | undefined,
): { inPath: boolean; text: string } {
  if (!lim) return { inPath: false, text: "No reading yet" };
  const playing = engineState === undefined ? true : engineState === "playing";
  if (!lim.active || !playing) {
    return { inPath: false, text: "Not in the path (Direct, bypass or nothing playing)" };
  }
  const gr = Math.max(0, lim.gain_reduction_db);
  return {
    inPath: true,
    text: gr > 0.05 ? "Reducing" : "Playing, below the ceiling: no reduction",
  };
}

/** The largest value pushed within the last `windowMs` (a real rolling maximum). */
export class RollingMax {
  private items: { t: number; v: number }[] = [];
  constructor(private windowMs: number) {}
  push(t: number, v: number) {
    // Older values no larger than this one can never be the maximum again.
    while (this.items.length && this.items[this.items.length - 1].v <= v) this.items.pop();
    this.items.push({ t, v });
  }
  max(now: number): number {
    while (this.items.length && now - this.items[0].t > this.windowMs) this.items.shift();
    return this.items.length ? this.items[0].v : 0;
  }
}
