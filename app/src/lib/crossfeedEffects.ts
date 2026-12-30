// Crossfeed and stereo width defaults, summaries, and response previews.

import type { CrossfeedConfig, CrossfeedMode, StereoWidthShape } from "../api/types";
import { fmtSignedFixed, fmtTrimmedFixed } from "./format";

export const BINAURAL_TRIM = { min: -12, max: 12 } as const;
export const CROSSFEED_CUTOFF = { min: 300, max: 2000 } as const;
export const CROSSFEED_FEED = { min: 1, max: 15 } as const;
/** Stereo width: the side gain `k` (1 = unchanged). */
export const STEREO_WIDTH = { min: 0, max: 2 } as const;
/** Mono bass corner, Hz (`MONO_BASS_MIN_HZ`..`MONO_BASS_MAX_HZ`). */
export const MONO_BASS_HZ = { min: 40, max: 300 } as const;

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
    mono_bass: false,
    mono_bass_hz: 100,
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
  { shape: "above_bass", label: "Above bass", title: "Change width above the selected corner while retaining bass width." },
];

/** Side gain `k` of a config (an engine before the width has none: 1). */
export function stereoWidth(c: CrossfeedConfig): number {
  return c.width ?? 1;
}

/** The detent's name for `k` ("+1", "Mono"), else the number. */
export function stereoWidthLabel(k: number, shape: StereoWidthShape = "flat"): string {
  if (k === 0 && shape === "above_bass") return "Min";
  return STEREO_WIDTH_DETENTS.find((d) => Math.abs(d.value - k) < 1e-9)?.label ?? k.toFixed(2);
}

/** The side gain in dB ("+1.9 dB"; "−∞ dB" for mono). */
export function stereoWidthSideDb(k: number): string {
  return k <= 0 ? "−∞ dB" : `${fmtSignedFixed(20 * Math.log10(k), 1)} dB`;
}

/** True when the stage changes the signal (as `CrossfeedConfig::is_active`). */
export function crossfeedActive(c: CrossfeedConfig | null | undefined): boolean {
  return !!c && c.enabled && (c.mode !== "none" || stereoWidth(c) !== 1 || !!c.mono_bass);
}

/** Mono bass corner of a config (an engine before mono bass has none: 100). */
export function monoBassHz(c: CrossfeedConfig): number {
  return c.mono_bass_hz ?? 100;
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
  const mono = k === 0 && c!.width_shape !== "above_bass";
  const width = k === 1 ? "" : mono ? "Mono" : `Width ${stereoWidthLabel(k, c!.width_shape)}`;
  const widthPart = width && c!.width_shape === "above_bass" ? `${width} above bass` : width;
  const bass = c!.mono_bass ? `Mono bass < ${Math.round(monoBassHz(c!))} Hz` : "";
  const shaped = [widthPart, bass].filter(Boolean).join(" / ");
  if (c!.mode === "none") return shaped ? shaped : "Unchanged";
  if (c!.mode === "binaural") {
    const path = c!.binaural_path ?? "";
    const file = path.split(/[\\/]/).pop() || "no file";
    const az = c!.speaker_azimuth_deg ?? 30;
    const xf = `Binaural / ${file} / ±${Math.round(az)}°`;
    return shaped ? `${xf} / ${shaped}` : xf;
  }
  const { cutoffHz, feedDb } = crossfeedParams(c!);
  const xf = `${crossfeedLabel(c!.mode)} / ${Math.round(cutoffHz)} Hz, ${fmtTrimmedFixed(feedDb)} dB`;
  return shaped ? `${xf} / ${shaped}` : xf;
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

interface Biquad {
  b0: number;
  b1: number;
  b2: number;
  a1: number;
  a2: number;
}

/** Complex response of a biquad at `f`: `[re, im]`. */
function biquadResponse(c: Biquad, f: number, fs: number): [number, number] {
  const w = (2 * Math.PI * f) / fs;
  const c1 = Math.cos(w);
  const s1 = Math.sin(w);
  const c2 = Math.cos(2 * w);
  const s2 = Math.sin(2 * w);
  const nr = c.b0 + c.b1 * c1 + c.b2 * c2;
  const ni = -c.b1 * s1 - c.b2 * s2;
  const dr = 1 + c.a1 * c1 + c.a2 * c2;
  const di = -c.a1 * s1 - c.a2 * s2;
  const den = dr * dr + di * di;
  return [(nr * dr + ni * di) / den, (ni * dr - nr * di) / den];
}

/** Second-order Butterworth high-pass (as dsp-core's `butterworth_high_pass`). */
function butterworthHighPass(fc: number, fs: number): Biquad {
  const k = Math.tan((Math.PI * Math.min(fc, 0.49 * fs)) / fs);
  const k2 = k * k;
  const q = Math.SQRT2;
  const norm = 1 / (1 + q * k + k2);
  return { b0: norm, b1: -2 * norm, b2: norm, a1: 2 * (k2 - 1) * norm, a2: (1 - q * k + k2) * norm };
}

/** Slowest pole radius of a stable biquad. */
function biquadRadius(c: Biquad): number {
  const disc = c.a1 * c.a1 - 4 * c.a2;
  return disc < 0 ? Math.sqrt(Math.abs(c.a2)) : (Math.abs(c.a1) + Math.sqrt(disc)) / 2;
}

/**
 * The whole stage as dsp-core builds it (`Kernel`): the crossfeed paths
 * scaled by `scale`, then the width `u = g·d` (or `g·HP₁(d)`), `L′ = L + u`;
 * with mono bass `u = (HP₂(s) − d)/2`, `s = d + 2·g·H(d)` (`SideStep`).
 */
interface XfStage {
  direct: OnePole;
  cross: OnePole;
  crossfeed: boolean;
  scale: number;
  g: number;
  hp: OnePole | null;
  mb: Biquad | null;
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
    mb: c.mono_bass ? butterworthHighPass(monoBassHz(c), fs) : null,
  };
}

/** The side step's `G` at `f` (`u = G·d`): `g·H`, or `(HP₂·(1 + 2g·H) − 1)/2` with mono bass. */
function sideGain(st: XfStage, f: number, fs: number): Cx {
  const [hr, hi] = st.hp ? onePoleResponse(st.hp, f, fs) : [1, 0];
  const w: Cx = [st.g * hr, st.g * hi];
  if (!st.mb) return w;
  const [br, bi] = biquadResponse(st.mb, f, fs);
  const tr = 1 + 2 * w[0];
  const ti = 2 * w[1];
  return [(br * tr - bi * ti - 1) / 2, (br * ti + bi * tr) / 2];
}

/** Direct and cross responses of the stage at `f`: `D′ = d + w`, `C′ = c − w`, `w = G·(d − c)`. */
function stagePaths(st: XfStage, f: number, fs: number): [Cx, Cx] {
  const d: Cx = st.crossfeed ? onePoleResponse(st.direct, f, fs) : [st.scale, 0];
  const c: Cx = st.crossfeed ? onePoleResponse(st.cross, f, fs) : [0, 0];
  if (st.g === 0 && !st.mb) return [d, c];
  const [gr, gi] = sideGain(st, f, fs);
  const er = d[0] - c[0];
  const ei = d[1] - c[1];
  const wr = gr * er - gi * ei;
  const wi = gr * ei + gi * er;
  return [
    [d[0] + wr, d[1] + wi],
    [c[0] - wr, c[1] - wi],
  ];
}

/** The stage sample by sample, from rest: `(L, R) → [L′, R′]` (the pair is reused between calls). */
function stageRunner(st: XfStage): (xl: number, xr: number) => Cx {
  const out: Cx = [0, 0];
  const z = [0, 0, 0, 0, 0];
  const zb = [0, 0];
  const bq = (c: Biquad, x: number) => {
    const y = c.b0 * x + zb[0];
    zb[0] = c.b1 * x - c.a1 * y + zb[1];
    zb[1] = c.b2 * x - c.a2 * y;
    return y;
  };
  const step = (c: OnePole, i: number, x: number) => {
    const y = c.b0 * x + z[i];
    z[i] = c.b1 * x - c.a1 * y;
    return y;
  };
  return (xl, xr) => {
    let yl = xl * st.scale;
    let yr = xr * st.scale;
    if (st.crossfeed) {
      yl = step(st.direct, 0, xl) + step(st.cross, 1, xr);
      yr = step(st.direct, 2, xr) + step(st.cross, 3, xl);
    }
    if (st.mb) {
      const d = yl - yr;
      const s = st.g === 0 ? d : d + 2 * st.g * (st.hp ? step(st.hp, 4, d) : d);
      const u = 0.5 * (bq(st.mb, s) - d);
      yl += u;
      yr -= u;
    } else if (st.g !== 0) {
      const d = st.hp ? step(st.hp, 4, yl - yr) : yl - yr;
      yl += st.g * d;
      yr -= st.g * d;
    }
    out[0] = yl;
    out[1] = yr;
    return out;
  };
}

/** Exact worst-case peak gain of the stage, summed from its impulse response (as `Kernel::l1_bound`). */
function stageL1(st: XfStage): number {
  let p = 0;
  if (st.crossfeed) p = Math.max(Math.abs(st.direct.a1), Math.abs(st.cross.a1));
  if (st.hp && st.g !== 0) p = Math.max(p, Math.abs(st.hp.a1));
  if (st.mb) p = Math.max(p, biquadRadius(st.mb));
  const n = p > 0 ? Math.min(1e7, Math.max(1, Math.ceil(Math.log(1e-20) / Math.log(p)))) : 1;
  const run = stageRunner(st);
  let sum = 0;
  for (let i = 0; i <= n; i++) {
    const [yl, yr] = run(i === 0 ? 1 : 0, 0);
    sum += Math.abs(yl) + Math.abs(yr);
  }
  return sum;
}

/** A seeded white noise source, unit variance (mulberry32 and Box-Muller). */
function gaussian(seed: number): () => number {
  let a = seed >>> 0;
  const uniform = () => {
    a = (a + 0x6d2b79f5) >>> 0;
    let t = a;
    t = Math.imul(t ^ (t >>> 15), t | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return (((t ^ (t >>> 14)) >>> 0) + 0.5) / 4294967296;
  };
  let spare: number | null = null;
  return () => {
    if (spare !== null) {
      const v = spare;
      spare = null;
      return v;
    }
    const r = Math.sqrt(-2 * Math.log(uniform()));
    const th = 2 * Math.PI * uniform();
    spare = r * Math.sin(th);
    return r * Math.cos(th);
  };
}

/**
 * Seeded pink noise at `fs`: Paul Kellet's refined filter, its poles moved to
 * keep their frequencies at other rates (the top-octave correction kept only
 * near 44.1 kHz, where it was designed).
 */
function pinkNoise(fs: number, seed: number): () => number {
  const white = gaussian(seed);
  const poles = [
    [0.99886, 0.0555179],
    [0.99332, 0.0750759],
    [0.969, 0.153852],
    [0.8665, 0.3104856],
    [0.55, 0.5329522],
  ].map(([p, g]) => {
    const q = Math.pow(p, 44100 / fs);
    return [q, (g * (1 - q)) / (1 - p)];
  });
  const top = fs < 50000;
  const z = [0, 0, 0, 0, 0, 0, 0];
  return () => {
    const w = white();
    let sum = 0;
    for (let i = 0; i < poles.length; i++) {
      z[i] = poles[i][0] * z[i] + w * poles[i][1];
      sum += z[i];
    }
    if (top) {
      z[5] = -0.7616 * z[5] - w * 0.016898;
      sum += z[5];
    }
    sum += z[6] + w * 0.5362;
    z[6] = w * 0.115926;
    return sum;
  };
}

/** The typical-peak render: up to one second (at most 2^17 samples), after the filters settle, in 20 ms windows. */
const TYPICAL_SECONDS = 1;
const TYPICAL_MAX_SAMPLES = 1 << 17;
const TYPICAL_SETTLE_SECONDS = 0.1;
const TYPICAL_WINDOW_SECONDS = 0.02;
const TYPICAL_SEED = 0x5eed;
const typicalCache = new Map<string, number>();

/**
 * The stage's peak gain on a fixed reference: seeded stereo pink noise at
 * the matched correlation, peak out over peak in. The peaks are averaged over
 * 20 ms windows: one peak of a one-second render swings by about half a dB
 * with the noise, the window average by about a tenth.
 */
function typicalPeakGain(st: XfStage, fs: number): number {
  const rate = Math.round(fs);
  const settle = Math.round(TYPICAL_SETTLE_SECONDS * rate);
  const window = Math.max(1, Math.round(TYPICAL_WINDOW_SECONDS * rate));
  const n = Math.max(window, Math.min(Math.round(TYPICAL_SECONDS * rate), TYPICAL_MAX_SAMPLES) - settle);
  // L = a·m + b·s, R = a·m − b·s with a² − b² = ρ, a² + b² = 1: correlation ρ at every frequency.
  const a = Math.sqrt((1 + CROSSFEED_MATCHED_CORRELATION) / 2);
  const b = Math.sqrt((1 - CROSSFEED_MATCHED_CORRELATION) / 2);
  const mid = pinkNoise(rate, TYPICAL_SEED);
  const side = pinkNoise(rate, TYPICAL_SEED + 1);
  const run = stageRunner(st);
  let sumIn = 0;
  let sumOut = 0;
  let peakIn = 0;
  let peakOut = 0;
  for (let i = 0; i < settle + n; i++) {
    const m = a * mid();
    const sd = b * side();
    const xl = m + sd;
    const xr = m - sd;
    const [yl, yr] = run(xl, xr);
    if (i < settle) continue;
    peakIn = Math.max(peakIn, Math.abs(xl), Math.abs(xr));
    peakOut = Math.max(peakOut, Math.abs(yl), Math.abs(yr));
    if ((i - settle + 1) % window === 0) {
      sumIn += peakIn;
      sumOut += peakOut;
      peakIn = 0;
      peakOut = 0;
    }
  }
  return sumOut / sumIn;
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
  return 1 / Math.sqrt(stereoLoudnessGain({ ...unscaled, g: 0, mb: null }, fs, CROSSFEED_MATCHED_CORRELATION));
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
  return 20 * Math.log10(st.g === 0 && !st.mb ? l1(st.direct) + l1(st.cross) : stageL1(st));
}

/**
 * How far the peaks of typical stereo music move through the stage, dB:
 * seeded pink noise at the matched correlation (`MATCHED_CORRELATION`),
 * width, mono bass and level included, peak out over peak in. A short fixed
 * render, cached per config and rate. Null for binaural (not modelled here).
 */
export function crossfeedTypicalPeakDb(c: CrossfeedConfig, fs: number): number | null {
  if (c.mode === "binaural") return null;
  const key = JSON.stringify([c, fs]);
  let db = typicalCache.get(key);
  if (db === undefined) {
    db = 20 * Math.log10(typicalPeakGain(stageOf(c, fs, crossfeedScale(c, fs)), fs));
    if (typicalCache.size >= 64) typicalCache.delete(typicalCache.keys().next().value!);
    typicalCache.set(key, db);
  }
  return db;
}

/** The stage's loudness change (dB) on typical stereo music (pink noise, correlation 0.5, A-weighted), width and level included. */
export function crossfeedLoudnessDb(c: CrossfeedConfig, fs: number): number {
  if (c.mode === "binaural") return 0;
  return 10 * Math.log10(stereoLoudnessGain(stageOf(c, fs, crossfeedScale(c, fs)), fs, CROSSFEED_MATCHED_CORRELATION));
}

export const WIDTH_CORNER_HZ = { min: 200, max: 2000 } as const;

export const IMAGE_PRESETS = {
  Mono: { width: 0, width_shape: "flat", mono_bass: false },
  Narrow: { width: 0.75, width_shape: "flat", mono_bass: false },
  Wide: { width: 1.25, width_shape: "above_bass", mono_bass: false },
  "Wide + mono bass": { width: 1.25, width_shape: "flat", mono_bass: true },
  Reset: { width: 1, width_shape: "flat", mono_bass: false },
} as const;

export function imagePreset(c: CrossfeedConfig, preset: keyof typeof IMAGE_PRESETS): CrossfeedConfig {
  return { ...c, width_corner_hz: 700, mono_bass_hz: 100, ...IMAGE_PRESETS[preset] };
}

export interface TransferPoint {
  db: number;
  phase: number | null;
}

function polar([re, im]: Cx): TransferPoint {
  const magnitude = Math.hypot(re, im);
  // Cancellation can leave roundoff with arbitrary phase.
  if (magnitude < 1e-12) return { db: -Infinity, phase: null };
  return { db: 20 * Math.log10(magnitude), phase: Math.atan2(im, re) * 180 / Math.PI };
}

/** Complex matrix after level matching and side processing. Measured IRs
 * are unavailable here, so expose only the side filter before ear trims. */
export function crossfeedResponse(c: CrossfeedConfig, fs: number, freqs: readonly number[]) {
  if (c.mode === "binaural") {
    const st = stageOf({ ...c, mode: "none" }, fs, 1);
    return { side: freqs.map((f) => {
      const [r, i] = sideGain(st, f, fs);
      return polar([1 + 2 * r, 2 * i]);
    }) };
  }
  const st = stageOf(c, fs, crossfeedScale(c, fs));
  const paths = freqs.map((f) => stagePaths(st, f, fs));
  return {
    direct: paths.map(([d]) => polar(d)),
    cross: paths.map(([, x]) => polar(x)),
    mid: paths.map(([d, x]) => polar([d[0] + x[0], d[1] + x[1]])),
    side: paths.map(([d, x]) => polar([d[0] - x[0], d[1] - x[1]])),
  };
}
