import { expect, it, vi } from "vitest";
import { MockDaemon } from "../api/mock/mock";
import { mockImportStems, mockRemoveStems, mockSetStems, mockStemsModels, mockStemsStatus } from "../api/mock/stems";
import { bundledTier, defaultModel, modelPatch, remedy } from "./stems";

function fail(message: string): never {
  throw new Error(message);
}

it("defaults to Small and switches native tiers without changing either mix", () => {
  const daemon = new MockDaemon({ stemsDemo: true });
  const models = mockStemsModels(daemon);
  const [small, medium, quality] = models;
  expect(defaultModel([...models].reverse())).toEqual(small);
  expect(daemon.config.stems).toMatchObject({ model: "bundled-stems", layout: "six" });
  expect(models.filter((m) => m.bundled).map((m) => [m.id, bundledTier(models, m), m.stage1, m.layouts])).toEqual([
    ["bundled-stems", "Small", "r48", ["four", "six"]],
    ["bundled-stems-medium", "Medium", "r48", ["four", "six"]],
    ["bundled-stems-quality", "Quality", "r48", ["four", "six"]],
  ]);
  expect(quality.alignment).toBe(1024);
  const before = daemon.config.stems;
  for (const layout of ["four", "six"] as const) {
    mockSetStems(daemon.config, { layout, precision: "efficient" }, fail);
    for (const { id } of [medium, quality, small]) {
      const patch = modelPatch(models, id, layout);
      expect(patch).toEqual({ model: id });
      mockSetStems(daemon.config, patch, fail);
      expect(daemon.config.stems).toEqual({ ...before, layout, model: id, precision: "efficient" });
      expect(mockStemsStatus(daemon, daemon.config, true)).toMatchObject({
        state: "active", model: id, layout, engine: { kind: "native", precision: "full", threads: 1 },
      });
      expect(() => mockRemoveStems(daemon, daemon.config, id, fail)).toThrow(/bundled/);
    }
  }
  mockSetStems(daemon.config, modelPatch(models, "", "six"), fail);
  expect(daemon.config.stems).toMatchObject({ enabled: false, model: null });
});

it("keeps the healthy sibling usable and reports damage only for the selected model", () => {
  const daemon = new MockDaemon({ stemsDemo: true });
  const models = mockStemsModels(daemon);
  const status = mockStemsStatus(daemon, daemon.config, true);
  for (const damaged of [0, 1]) {
    const pair = models.slice(0, 2).map((m, i) => i === damaged ? { ...m, error: "missing weights", layouts: [] } : m);
    const healthy = pair[1 - damaged];
    expect(defaultModel([...models.slice(3), ...pair])).toEqual(healthy);
    expect(bundledTier(pair, healthy)).toBe(damaged === 0 ? "Medium" : "Small");
    expect(remedy({ ...status, model: healthy.id }, pair)).toBeNull();
    expect(remedy({ ...status, model: pair[damaged].id }, pair)).toContain("missing weights");
  }
});

it("keeps flat bundles and imports distinct from the native pair", () => {
  const owner = {};
  const [small, , , split, combined] = mockStemsModels(owner);
  const flat = { ...small, name: "Audivane Stems", stage1: "split" };
  expect(bundledTier([flat, split], flat)).toBeNull();
  expect(defaultModel([flat, split])).toBe(flat);
  expect(defaultModel([split, combined])).toBe(split);
  expect(defaultModel([])).toBeUndefined();
  expect(modelPatch([combined], combined.id, "six")).toEqual({ model: combined.id, layout: "four" });
  vi.useFakeTimers();
  try {
    mockImportStems(owner, "/models/custom", fail);
    vi.runAllTimers();
    const models = mockStemsModels(owner);
    const imported = models.at(-1)!;
    expect(imported).toMatchObject({ name: "custom", bundled: false, layouts: ["four"], stage1: "combined" });
    expect(bundledTier(models, imported)).toBeNull();
  } finally {
    vi.useRealTimers();
  }
});
