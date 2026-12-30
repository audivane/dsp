// The Harmonics page's live analysis data: the engine's `harmonics_live`
// frames kept as a bounded history (a few points per second, the newest ten
// minutes), bucketed for the history chart, plus helpers for the spectrum
// (peak hold, dBr) and the "you are here" markers.
//
// The history lives in the app: the engine only analyses while someone
// watches, so there is nothing to keep while the page is closed. One buffer
// per session (module level), so leaving the page and coming back keeps what
// was seen.

import type { HarmonicsLive } from "../../api/types";

/** One history point. A missing measurement leaves a gap in its own trace. */
export interface LivePoint {
  /** Wall clock, ms. */
  t: number;
  /** The nonlinear residual, dB relative to the quiet linear prediction. */
  residual: number | null;
  /** The deepest rail sag now, dB (≥ 0; 0 without sag). */
  sag: number | null;
  /** The music's level, dBFS (sine-equivalent). */
  music: number | null;
}

/** History length: ten minutes. */
export const HISTORY_MS = 10 * 60 * 1000;
/** At most this many points (10 min at 5 frames/s, with room). */
export const HISTORY_CAP = 3600;

/** Time ranges of the history chart, ms. */
export const HISTORY_RANGES = [30_000, 120_000, 600_000] as const;
export type HistoryRange = (typeof HISTORY_RANGES)[number];

/** A frame as a history point (a gap unless it is music). */
function pointOf(f: HarmonicsLive, t: number): LivePoint {
  if (f.state !== "playing") return { t, residual: null, sag: null, music: null };
  return {
    t,
    residual: f.nonlinear_db != null && Number.isFinite(f.nonlinear_db) ? f.nonlinear_db : null,
    sag: f.layers.reduce((m, l) => Math.max(m, l.sag_db), 0),
    music: f.music_level_dbfs,
  };
}

/** A bounded history of frames: one point per new frame (by `seq`), the oldest dropped past ten minutes or the cap. */
export class LiveHistory {
  points: LivePoint[] = [];
  private lastSeq = -1;
  private lastGapAt = -Infinity;

  /** Add `f` seen at `t` (ms); false when it was not new. A non-music frame adds at most one gap point per second. */
  push(f: HarmonicsLive, t: number): boolean {
    if (f.state === "playing") {
      if (f.seq === this.lastSeq) return false;
      this.lastSeq = f.seq;
    } else {
      if (t - this.lastGapAt < 1000) return false;
      this.lastGapAt = t;
    }
    this.points.push(pointOf(f, t));
    const cut = t - HISTORY_MS;
    let drop = 0;
    while (drop < this.points.length && (this.points[drop].t < cut || this.points.length - drop > HISTORY_CAP)) drop++;
    if (drop) this.points.splice(0, drop);
    return true;
  }

  clear(): void {
    this.points = [];
    this.lastSeq = -1;
    this.lastGapAt = -Infinity;
  }
}

/** The session's history (survives leaving the page). */
export const liveHistory = new LiveHistory();

/** One bucket of the history chart, with measurements independent of one another. */
export interface LiveBucket {
  t0: number;
  t1: number;
  residual: number | null;
  sag: number | null;
  music: number | null;
  /** Playing frames inside it. */
  n: number;
}

const toPow = (db: number) => Math.pow(10, db / 10);
const toDb = (p: number) => (p > 0 ? 10 * Math.log10(p) : -160);

/**
 * Bucket the residual and music independently in power, and retain the deepest
 * sag. A bucket with a missing residual breaks the line even if music continues.
 */
export function bucketHistory(points: readonly LivePoint[], t1: number, span: number, n: number): LiveBucket[] {
  const t0 = t1 - span;
  const w = span / n;
  const acc = Array.from({ length: n }, (_, i) => ({
    t0: t0 + i * w,
    t1: t0 + (i + 1) * w,
    residualPower: 0,
    residualGap: false,
    musicPower: 0,
    sag: null as number | null,
    n: 0,
  }));
  for (const p of points) {
    if (p.t < t0 || p.t > t1) continue;
    const i = Math.min(n - 1, Math.floor((p.t - t0) / w));
    const b = acc[i];
    if (p.residual === null) b.residualGap = true;
    if (p.music === null) continue;
    if (p.residual !== null) b.residualPower += toPow(p.residual);
    if (p.sag !== null) b.sag = Math.max(b.sag ?? 0, p.sag);
    b.musicPower += toPow(p.music);
    b.n++;
  }
  return acc.map((b) => ({
    t0: b.t0,
    t1: b.t1,
    residual: b.n && !b.residualGap ? toDb(b.residualPower / b.n) : null,
    sag: b.sag,
    music: b.n ? toDb(b.musicPower / b.n) : null,
    n: b.n,
  }));
}

/** A peak-hold spectrum: the larger of `held` and `next` per bin (a fresh copy of `next` when the grids differ). */
export function holdSpectrum(held: readonly number[] | null, next: readonly number[]): number[] {
  if (!held || held.length !== next.length) return [...next];
  return next.map((v, i) => Math.max(v, held[i]));
}

/** The log bin centres of a frame, Hz. */
export function liveFreqs(f: Pick<HarmonicsLive, "f_min_hz" | "bins_per_octave">, count: number): number[] {
  return Array.from({ length: count }, (_, k) => f.f_min_hz * Math.pow(2, k / f.bins_per_octave));
}

/** Where the music's energy is, 20 Hz–20 kHz: per bin a weight in [0, 1] (0 dB down from its loudest bin → 1, `range` dB down → 0). */
export function musicWeights(music: readonly number[], freqs: readonly number[], range = 30): number[] {
  let top = -Infinity;
  music.forEach((v, i) => {
    if (freqs[i] >= 20 && freqs[i] <= 20000) top = Math.max(top, v);
  });
  return music.map((v, i) => (freqs[i] < 20 || freqs[i] > 20000 || !Number.isFinite(top) ? 0 : Math.max(0, Math.min(1, 1 - (top - v) / range))));
}

/**
 * GedLee Gm at `levelDbfs` from a level sweep's points (sines every 2 dB,
 * −40..0 dBFS), interpolated linearly and clamped to the sweep's range;
 * null without a sweep or across a gap in the readings.
 * Gm weighs the curve over the swing the signal
 * uses, so for music the level to read it at is the music's peak.
 */
export function gmAt(points: readonly { input_dbfs: number; gedlee_gm: number | null; failure?: string }[], levelDbfs: number): number | null {
  if (points.length === 0 || !Number.isFinite(levelDbfs)) return null;
  const pts = [...points].sort((a, b) => a.input_dbfs - b.input_dbfs);
  const measured = (p: typeof pts[number]) => !p.failure && Number.isFinite(p.gedlee_gm) ? p.gedlee_gm : null;
  if (levelDbfs <= pts[0].input_dbfs) return measured(pts[0]);
  for (let i = 1; i < pts.length; i++) {
    const a = pts[i - 1];
    const b = pts[i];
    if (levelDbfs === b.input_dbfs) return measured(b);
    if (levelDbfs < b.input_dbfs) {
      const lo = measured(a), hi = measured(b);
      if (lo === null || hi === null) return null;
      const t = (levelDbfs - a.input_dbfs) / (b.input_dbfs - a.input_dbfs);
      return lo + t * (hi - lo);
    }
  }
  return measured(pts[pts.length - 1]);
}
