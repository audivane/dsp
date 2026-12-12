import { describe, expect, it } from "vitest";
import type { EqProfile } from "../../api/types";
import { channelsMatch, compareFMax, compareFreqs, dbRange, eqCurve, freqAt, readoutAt, roundHz, stepFreq } from "./eqCompare";

const peak = (freq_hz: number, gain_db: number) => ({ kind: "peaking" as const, freq_hz, q: 1, gain_db, enabled: true });
const eqA: EqProfile = { name: "A", version: 2, preamp_db: -2, linked_enabled: true, bands: [peak(1000, 6)] };

describe("A/B EQ comparison", () => {
  it("reads both sides and B minus A at the cursor, at the reported rate", () => {
    for (const fs of [44100, 48000, 96000]) {
      const r = readoutAt(eqA, null, 0, fs, 1000);
      expect(r.a).toBeCloseTo(4, 1);
      expect(r.b).toBe(0);
      expect(r.diff).toBeCloseTo(-4, 1);
    }
    expect(readoutAt(eqA, false, 0, 48000, 1000).diff).toBeNull();
  });

  it("follows the chosen channel's section", () => {
    const split: EqProfile = { ...eqA, left: { enabled: true, preamp_db: 0, bands: [peak(100, -6)] } };
    expect(channelsMatch(eqA)).toBe(true);
    expect(channelsMatch(split)).toBe(false);
    const [l] = eqCurve(split, 0, 48000, [100]);
    const [r] = eqCurve(split, 1, 48000, [100]);
    expect(r - l).toBeCloseTo(6, 0);
  });

  it("stops the plot below Nyquist and steps the cursor in twelfths of an octave", () => {
    expect(compareFMax(44100)).toBe(20000);
    expect(compareFMax(48000)).toBe(20000);
    const f = compareFreqs(48000);
    expect(f[0]).toBeCloseTo(20);
    expect(f[f.length - 1]).toBeCloseTo(20000);
    expect(stepFreq(1000, "ArrowRight", 20000)).toBeCloseTo(1059.46, 1);
    expect(stepFreq(1000, "PageDown", 20000)).toBe(500);
    expect(stepFreq(15000, "PageUp", 20000)).toBe(20000);
    expect(stepFreq(30, "PageDown", 20000)).toBe(20);
    expect([stepFreq(500, "Home", 20000), stepFreq(500, "End", 20000), stepFreq(500, "x", 20000)]).toEqual([20, 20000, null]);
    expect(freqAt(0, 20000)).toBe(20);
    expect(freqAt(1, 20000)).toBeCloseTo(20000);
    expect(roundHz(1059.46)).toBe(1060);
  });

  it("sizes the dB range to the curves in 6 dB steps", () => {
    expect(dbRange([[0, 1, -1]])).toEqual({ yMin: -6, yMax: 6, yStep: 6 });
    expect(dbRange([[4], [-13]])).toEqual({ yMin: -18, yMax: 6, yStep: 6 });
    expect(dbRange([[-80]]).yMin).toBe(-36);
  });
});
