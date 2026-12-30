import { describe, expect, it } from "vitest";
import fixture from "../../../test-support/fixtures/physical.json";
import { inspectSpeaker } from "./physicalDesign";
import { exportIssue, exportOptions, type ExportSettings, type Track } from "../views/files/api";
import type { EngineConfig } from "../api/types";

describe("physical design inspection", () => {
  it("extracts imported values without exposing the source room or driver for editing", () => {
    const scales = [0.125, 1, 1.5, 0.3, 2];
    const source = inspectSpeaker({ ...fixture, destination: "neutral-roomcal", amp: "set_tube", shared: true, factor: 8,
      primary_h: 17.25, crossover_hz: 1750.5, tweeter: "physical", scales })!;
    expect(source).toEqual({
      compensated: true, vented: true,
      design: { amp: "set_tube", shared: true, factor: 8, primary_h: 17.25, crossover_hz: 1750.5, tweeter: "physical", scales },
    });
    source.design.scales[0] = 2;
    expect(scales[0]).toBe(0.125);
    expect(inspectSpeaker({ version: "coupled-fit-1" })).toBeUndefined();
  });

  it("rejects malformed controls instead of substituting defaults", () => {
    for (const patch of [{ amp: "constructor" }, { shared: true }, { scales: [0, 1] }, { factor: 16 }, { primary_h: 0 },
      { crossover_hz: 0, tweeter: "physical" }, { destination: null }, { scales: [1, 1, 1, 1, Infinity] }]) {
      expect(() => inspectSpeaker({ ...fixture, ...patch })).toThrow();
    }
  });

  it("freezes edited settings, preserves compensation and omits the editor for Original", () => {
    const imported = { ...inspectSpeaker({ ...fixture, destination: "neutral-roomcal" })!, digest: "selected" };
    const physical = { enabled: true, path: "speaker.json", drive_db: -12, trim_db: -10, compensated: imported.compensated };
    const design = structuredClone(imported.design);
    const options: ExportSettings = { mode: "studio", format: "wav32", trim_db: 0, tail: true, dither: false,
      match_level: false, imported, physical, physical_design: { design, digest: imported.digest } };
    const cfg = { chain: { convolution: [] } } as unknown as EngineConfig;
    expect(exportIssue(cfg, { rate: 48000 } as Track, options, [physical.path])).toMatch(/destination/);
    design.scales[0] = 0.25;
    const job = exportOptions(options);
    design.scales[0] = 2;
    physical.drive_db = -24;
    expect(job).not.toHaveProperty("imported");
    expect(job.physical_design?.design.scales[0]).toBe(0.25);
    expect(job.physical).toMatchObject({ drive_db: -12, trim_db: -10, compensated: true });
    expect(imported.design.scales[0]).toBe(1);
    expect(exportOptions({ ...options, mode: "original" })).toEqual({
      mode: "original", format: "wav32", trim_db: 0, tail: false, dither: false,
    });
    expect(exportOptions({ ...options, physical: undefined })).not.toHaveProperty("physical_design");
  });
});
