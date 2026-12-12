import { describe, expect, it } from "vitest";
import { mockHarmonicsLive } from "../../api/mock/mockHarmonicsLive";
import { defaultHarmonics, layerFromPreset } from "../effects";
import { MOCK_HARMONICS_PRESETS } from "../../api/mock/mockHarmonics";
import { bucketHistory, pointOf } from "./harmonicsLive";

const config = { ...defaultHarmonics(), enabled: true, layers: [layerFromPreset(MOCK_HARMONICS_PRESETS[0])] };
const playing = { ...mockHarmonicsLive(config, 96_000, true, 2000, 1), added_db: -20, music_level_dbfs: -32 };

describe("live nonlinear residual history", () => {

  it("power-averages measured residuals and breaks the trace at reference gaps", () => {
    const points = [
      pointOf({ ...playing, nonlinear_db: -120 }, 100),
      pointOf({ ...playing, nonlinear_db: -130 }, 250),
      pointOf(playing, 550),
      pointOf({ ...playing, nonlinear_db: -80 }, 750),
      pointOf({ ...playing, nonlinear_db: -160 }, 1100),
    ];
    expect(points[1]).toMatchObject({ residual: -130, music: -32 });
    expect(points[2]).toMatchObject({ residual: null, music: -32 });
    const buckets = bucketHistory(points, 1500, 1500, 3);
    expect(buckets[0].residual).toBeCloseTo(-122.596, 3);
    expect(buckets[1]).toMatchObject({ residual: null, music: -32 });
    expect(buckets[2].residual).toBe(-160);
  });
});
