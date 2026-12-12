import { describe, expect, it } from "vitest";
import type { HarmonicsConfig } from "../../api/types";
import { layerPlotKey, readoutVolumeKey } from "./harmonicsDrive";

import { defaultHarmonics } from "../effects";

const stage = (): HarmonicsConfig => defaultHarmonics();

describe("harmonics readouts and the volume", () => {
  it("asks for readouts again per dB of volume", () => {
    expect(readoutVolumeKey(stage(), -12.4)).toBe(-12);
    expect(readoutVolumeKey(stage(), undefined)).toBeNull();
    expect(readoutVolumeKey(stage(), Number.NaN)).toBeNull();
  });

  it("refreshes a layer's plot on a volume change", () => {
    const base = layerPlotKey(stage(), 1000, -20);
    expect(layerPlotKey(stage(), 1000, -32)).not.toBe(base);
    expect(layerPlotKey(stage(), 1000, -20)).toBe(base);
    // Where the volume sits matters too.
    const placed: HarmonicsConfig = { ...stage(), volume_position: { kind: "pot" } };
    expect(layerPlotKey(placed, 1000, -20)).not.toBe(base);
    expect(layerPlotKey(stage(), 1000, -20, 96_000)).not.toBe(layerPlotKey(stage(), 1000, -20, 48_000));
  });
});
