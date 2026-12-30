import { expect, it } from "vitest";
import type { SpeakerResponse } from "../../api/transport";
import { fitCurves } from "./FitResponse";

it("wraps relative phase and preserves gaps at nulls", () => {
  const fit: SpeakerResponse = {
    db: [[0, -120, -9], [-3, 0, -6]], phase: [[170, null, -170], [-170, 5, 170]],
    hz: [10, 100, 1000], frames: 65536, two_way: false, room_taps: [0, 0], compensated: false,
  };
  expect(fitCurves(fit, "difference")[0].db).toEqual([-20, NaN, 20]);
  expect(fitCurves(fit, "phase")[0].db).toEqual([170, NaN, -170]);
  expect(fitCurves(fit, "level")[1].db).toEqual(fit.db[1]);
});
