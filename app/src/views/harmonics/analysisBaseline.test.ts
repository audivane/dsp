import { expect, it } from "vitest";
import { baselineGains, baselineReading, retainedBaseline } from "./analysisBaseline";

const readout = { rate_hz: 48000, solver_rate_hz: 192000, points: [] };
const base = { ...baselineReading(readout, true)!, key: "stage" };

it("keeps the baseline through a pending edit without exposing stale results", () => {
  expect(baselineReading(readout, false)).toBeNull();
  expect(baselineReading({ ...readout, stale: true }, true)).toBeNull();
  expect(retainedBaseline(base, "stage", null)).toBe(base);
  expect(retainedBaseline(base, "stage", baselineReading(readout, true))).toBe(base);
});

it("drops a reference when hidden, the path changes or the solver lands at another rate", () => {
  expect(retainedBaseline(base, undefined, null)).toBeNull();
  expect(retainedBaseline(base, "other", null)).toBeNull();
  expect(retainedBaseline(base, "stage", baselineReading({ ...readout, solver_rate_hz: 384000 }, true))).toBeNull();
});

it("aligns the gain overlay by frequency and requires the same input level", () => {
  const a = { freq_hz: 20, input_dbfs: -10, gain_db: -2 };
  const b = { ...a, freq_hz: 1000, gain_db: 3 };
  expect(baselineGains([a, b], [b, a])).toEqual([-2, 3]);
  expect(baselineGains([a, b], [a])).toBeUndefined();
  expect(baselineGains([a, b], [a, { ...b, input_dbfs: 0 }])).toBeUndefined();
});
