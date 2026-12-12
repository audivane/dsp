// Crossfeed and stereo width defaults, summaries, and response previews.

import type { CrossfeedConfig, CrossfeedMode, StereoWidthShape } from "../api/types";
import { fmtSignedFixed, fmtTrimmedFixed } from "./format";

export const BINAURAL_TRIM = { min: -12, max: 12 } as const;
export const CROSSFEED_CUTOFF = { min: 300, max: 2000 } as const;
export const CROSSFEED_FEED = { min: 1, max: 15 } as const;
/** Stereo width: the side gain `k` (1 = unchanged). */
export const STEREO_WIDTH = { min: 0, max: 2 } as const;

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
  return k <= 0 ? "−∞ dB" : `${fmtSignedFixed(20 * Math.log10(k), 1)} dB`;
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
  const xf = `${crossfeedLabel(c!.mode)} · ${Math.round(cutoffHz)} Hz, ${fmtTrimmedFixed(feedDb)} dB`;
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
