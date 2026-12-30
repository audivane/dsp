import { expect, it } from "vitest";
import type { HarmonicsReadoutPoint } from "../../api/types";
import { gmAt } from "../../lib/harmonics/harmonicsLive";
import { pointsSummary } from "./HarmonicsFormat";
import { baselineGains, baselineReading } from "./analysisBaseline";

const tone: HarmonicsReadoutPoint = {
  freq_hz: 1000, input_dbfs: 0, thd_db: -200, gain_db: 0, gedlee_gm: 0,
  harmonics_db: [-200, -200, -200, -200, -200, -200, -200, -200, -200, -200, -200, -200, -200, -200],
};
const failed = { ...tone, failure: "No fundamental" };

it("distinguishes a failed sine from a valid silent distortion reading", () => {
  for (const unit of ["db", "pct"] as const) {
    const summary = pointsSummary([failed, { ...tone, freq_hz: 40 }], unit);
    expect(summary).toContain("unavailable / none");
  }
});

it("excludes failed readings from live interpolation and baseline overlays", () => {
  const sweep = [{ ...tone, input_dbfs: -2, gedlee_gm: 0.6 }, failed];
  expect(gmAt(sweep, -2)).toBe(0.6);
  expect(gmAt(sweep, -1)).toBeNull();
  expect(gmAt(sweep, 0)).toBeNull();
  const other = { ...tone, freq_hz: 20 };
  const reading = baselineReading({ rate_hz: 96000, points: [failed], freq_sweep: [other, failed] }, true);
  expect(reading?.tone).toBeUndefined();
  expect(reading?.sweep).toBeUndefined();
  expect(baselineGains([other, tone], [other, failed])).toBeUndefined();
  expect(baselineGains([other, failed], [other, tone])).toBeUndefined();
});
