import { expect, it } from "vitest";
import { gmAt } from "../../lib/harmonics/harmonicsLive";
import { fmtGm } from "./HarmonicsFormat";

it("keeps unavailable sine measurements distinct from a measured zero", () => {
  for (const value of [null, undefined, NaN, Infinity]) expect(fmtGm(value)).toBe("unavailable");
  expect(fmtGm(0)).toBe("0.000");
  expect(fmtGm(1.2346)).toBe("1.235");
});

it("does not interpolate through missing GedLee measurements or hide adjacent samples", () => {
  const points = [
    { input_dbfs: -8, gedlee_gm: 0 },
    { input_dbfs: -6, gedlee_gm: null },
    { input_dbfs: -4, gedlee_gm: 1 },
    { input_dbfs: -2, gedlee_gm: 2 },
    { input_dbfs: 0, gedlee_gm: NaN },
  ];
  for (const level of [-7, -6, -5, -1, 0, 1]) expect(gmAt(points, level)).toBeNull();
  expect(gmAt(points, -10)).toBe(0);
  expect(gmAt(points, -4)).toBe(1);
  expect(gmAt(points, -3)).toBe(1.5);
});
