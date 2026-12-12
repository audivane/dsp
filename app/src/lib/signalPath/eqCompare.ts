// A and B's calculated EQ for one channel, from the EQ math the EQ page
// draws with (`profileChannelResponseDb`: bands, preamps, L/R sections,
// tone and tilt), at the processing rate the engine reports. Calculated
// EQ only: no convolution, Harmonics or level matching.

import type { EqProfile } from "../../api/types";
import { logSpace, profileChannelResponseDb } from "../eq/eqmath";

export type EqChannel = 0 | 1;

export const COMPARE_F_MIN = 20;

/** The top of the plot: 20 kHz, or just under Nyquist at a lower rate. */
export function compareFMax(fs: number): number {
  return Math.min(20000, 0.49 * fs);
}

export function compareFreqs(fs: number, n = 240): number[] {
  return logSpace(COMPARE_F_MIN, compareFMax(fs), n);
}

/** One side's response in dB at `freqs` (0 dB everywhere without an EQ). */
export function eqCurve(eq: EqProfile | null | undefined, ch: EqChannel, fs: number, freqs: readonly number[]): number[] {
  if (!eq) return freqs.map(() => 0);
  return profileChannelResponseDb(eq, ch, fs, freqs);
}

export interface EqReadout {
  hz: number;
  a: number;
  b: number | null;
  /** B minus A, dB (null without B). */
  diff: number | null;
}

export function readoutAt(a: EqProfile | null | undefined, b: EqProfile | null | undefined | false, ch: EqChannel, fs: number, hz: number): EqReadout {
  const va = eqCurve(a, ch, fs, [hz])[0];
  if (b === false) return { hz, a: va, b: null, diff: null };
  const vb = eqCurve(b, ch, fs, [hz])[0];
  return { hz, a: va, b: vb, diff: vb - va };
}

/** Whether a profile plays the same on both channels (no enabled L/R section). */
export function channelsMatch(eq: EqProfile | null | undefined): boolean {
  return !eq || (!eq.left?.enabled && !eq.right?.enabled);
}

/**
 * The frequency a key moves the cursor to: a twelfth of an octave per
 * arrow, an octave with Page Up/Down, the ends with Home/End. Null for
 * other keys.
 */
export function stepFreq(hz: number, key: string, fMax: number): number | null {
  const clampF = (f: number) => Math.min(fMax, Math.max(COMPARE_F_MIN, f));
  switch (key) {
    case "ArrowRight":
    case "ArrowUp":
      return clampF(hz * Math.pow(2, 1 / 12));
    case "ArrowLeft":
    case "ArrowDown":
      return clampF(hz / Math.pow(2, 1 / 12));
    case "PageUp":
      return clampF(hz * 2);
    case "PageDown":
      return clampF(hz / 2);
    case "Home":
      return COMPARE_F_MIN;
    case "End":
      return fMax;
    default:
      return null;
  }
}

/** The frequency at a fraction (0..1) across the log axis. */
export function freqAt(frac: number, fMax: number): number {
  const t = Math.min(1, Math.max(0, frac));
  return COMPARE_F_MIN * Math.pow(fMax / COMPARE_F_MIN, t);
}

/** A cursor frequency rounded for reading: three significant digits. */
export function roundHz(hz: number): number {
  if (!(hz > 0)) return hz;
  const p = Math.pow(10, Math.floor(Math.log10(hz)) - 2);
  return Math.round(hz / p) * p;
}

/**
 * The plot's dB range: the curves with a margin, in 6 dB steps, at least
 * ±6 dB and at most ±36 dB around 0.
 */
export function dbRange(curves: readonly (readonly number[])[]): { yMin: number; yMax: number; yStep: number } {
  let lo = 0;
  let hi = 0;
  for (const c of curves) for (const v of c) if (Number.isFinite(v)) {
    lo = Math.min(lo, v);
    hi = Math.max(hi, v);
  }
  const yMax = Math.min(36, Math.max(6, Math.ceil((hi + 1) / 6) * 6));
  const yMin = Math.max(-36, Math.min(-6, Math.floor((lo - 1) / 6) * 6));
  const span = yMax - yMin;
  return { yMin, yMax, yStep: span > 36 ? 12 : 6 };
}
