import { describe, expect, it } from "vitest";
import { exportIssue, exportOptions, type ExportSettings, filePathIssue, planFor, recipeFor, restoreRecipe, type Track, type Side } from "./api";
import type { ChainConfig, EngineConfig } from "../../api/types";

const track: Track = {
  digest: "source",
  name: "Private name.wav",
  peaks: [],
  frames: 44100 * 60,
  rate: 44100,
  codecs: ["opus", "mp3"],
  rendered: false,
};
const snapshot = { quantum: 512, drive: -20, chain: { convolution: [{ ir_path: "/private/room.wav" }] } as ChainConfig };
const a: Side = { mode: "original", stages: [] };
const b: Side = {
  mode: "studio",
  stages: [
    { codec: "opus", kbps: 64 },
    { codec: "mp3", kbps: 128 },
  ],
};
const pair = planFor(track, [45, 60], a, b);

describe("file settings", () => {
  const physical = { enabled: true, path: "tower.json", drive_db: -12, trim_db: -8, compensated: false };
  const options: ExportSettings = { physical, format: "wav32", trim_db: 0, tail: true, dither: false, mode: "studio" };

  it("matches physical exports by default and only uses manual trim when unmatched", () => {
    expect(exportOptions(options)).toMatchObject({ match_level: true, physical: { trim_db: -24 } });
    expect(exportOptions({ ...options, match_level: false })).toMatchObject({ match_level: false, physical });
    expect(exportOptions({ ...options, physical: undefined, match_level: true })).not.toHaveProperty("match_level");
    expect(exportOptions({ ...options, stages: b.stages, mode: "original", match_level: true })).toEqual({
      format: "wav32", trim_db: 0, tail: false, dither: false, mode: "original",
    });
  });

  it("blocks missing physical designs and unsupported whole-track codecs", () => {
    const cfg = { chain: {} } as EngineConfig;
    const source = { ...track, rate: 48000 };
    expect(exportIssue(cfg, source, options)).toMatch(/physical/);
    expect(exportIssue(cfg, source, options, [])).toMatch(/physical/);
    expect(exportIssue(cfg, source, options, [physical.path])).toBeUndefined();
    const encoded = { ...options, physical: undefined, stages: b.stages };
    expect(exportIssue(cfg, source, encoded)).toBeUndefined();
    expect(exportIssue(cfg, { ...source, codecs: ["opus"] }, encoded)).toMatch(/codec/);
    expect(exportIssue(cfg, source, { ...encoded, stages: [{ codec: "opus", kbps: 3 }] })).toMatch(/codec/);
  });

  it("allows offline stages on Original and prevents stacking them with the live codec on DSP paths", () => {
    const cfg = { chain: { codec: { enabled: true } } } as EngineConfig;
    expect(filePathIssue(cfg, 44100, "original", b.stages)).toBeUndefined();
    expect(filePathIssue(cfg, 48000, "studio")).toBeUndefined();
    for (const mode of ["studio", "destination", "room", "headphones"] as const)
      expect(filePathIssue(cfg, 48000, mode, b.stages)).toMatch(/the live codec/);
    expect(filePathIssue(cfg, 48000, "original", [...b.stages, ...b.stages])).toMatch(/two/);
  });

  it("keeps the speaker destination explicit and leaves original files alone", () => {
    const cfg = { chain: { speaker: { enabled: true, compensated: true }, convolution: [] } } as unknown as EngineConfig;
    expect(filePathIssue(cfg, 44100, "original")).toBeUndefined();
    expect(filePathIssue(cfg, 44100, "destination")).toMatch(/48 kHz/);
    expect(filePathIssue(cfg, 48000, "studio")).toMatch(/destination/);
    expect(filePathIssue(cfg, 48000, "room")).toBeUndefined();
    expect(filePathIssue(cfg, 48000, "destination")).toBeUndefined();
    cfg.chain.convolution.push({ enabled: true, calibration: true } as ChainConfig["convolution"][number]);
    expect(filePathIssue(cfg, 48000, "destination")).toMatch(/already includes/);
  });
  it("stores an ordered pathless recipe tied to the source and DSP drive", async () => {
    const recipe = await recipeFor(track, pair, snapshot);
    expect(JSON.stringify(recipe).toLowerCase()).not.toContain("private");
    expect(recipe.start).toBe(45 * 48000);
    expect(recipe.frames).toBe(15 * 48000);
    expect(recipe.drive_db).toBe(-20);
    expect(await restoreRecipe(recipe, track, snapshot)).toEqual(pair);
    await expect(restoreRecipe(recipe, track, { ...snapshot, drive: -21 })).rejects.toThrow(/settings/);
    await expect(restoreRecipe(recipe, { ...track, digest: "other" }, snapshot)).rejects.toThrow(/track/);
  });
  it("rejects invalid selections and unprobed stages", async () => {
    expect(() => planFor(track, [1, 1.2], a, b)).toThrow();
    expect(planFor(track, [0, 60], a, b).frames).toBe(30 * 48000);
    const recipe = await recipeFor(track, pair, snapshot);
    for (const change of [
      { frames: Infinity },
      { start: -1 },
      { a: { mode: "__proto__", stages: [] } },
      { a: { ...a, stages: [{ codec: "mp3", kbps: 55 }] } },
    ]) {
      await expect(restoreRecipe({ ...recipe, ...change }, track, snapshot)).rejects.toThrow();
    }
    await expect(restoreRecipe(recipe, { ...track, codecs: ["mp3"] }, snapshot)).rejects.toThrow();
  });
});
