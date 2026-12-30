import { expect, it, vi } from "vitest";
import { loadSaved, SAVED_KEY, selIsEmpty } from "../../lib/ab/abCustom";
import { defaultHarmonics } from "../../lib/effects";
import { applyPreset, presetMatches } from "../../lib/presetParts";
import { defaultChain, normalizeAbWithChainA } from "./model";
import { MockDaemon } from "./mock";

it("ignores the retired chain stage in old presets and preserves Circuit Lab settings", () => {
  const base = defaultChain(null);
  const chain = { ...base, dc_block: { enabled: true }, harmonics: { ...defaultHarmonics(), dc_block: false } };
  const preset = { version: 1, name: "Legacy", chain };
  const loaded = applyPreset(base, preset);
  expect(loaded).not.toHaveProperty("dc_block");
  expect(loaded.harmonics?.dc_block).toBe(false);
  expect(presetMatches(preset, loaded)).toBe(true);
});

it("strips only top-level dc_block on config writes and both forms of side B", () => {
  const daemon = new MockDaemon();
  const chain = { ...daemon.config.chain, dc_block: { cutoff_hz: 999 }, harmonics: { ...defaultHarmonics(), dc_block: true } };
  daemon.handle({ method: "set_config", params: { ...daemon.config, chain, ab: null } });
  expect(daemon.config.chain).not.toHaveProperty("dc_block");
  expect(daemon.config.chain.harmonics?.dc_block).toBe(true);
  for (const b of [{ chain }, { patch: { dc_block: null, harmonics: { dc_block: true } } }]) {
    const { ab } = normalizeAbWithChainA({ b }, daemon.config.chain);
    expect("chain" in ab.b ? ab.b.chain : ab.b.patch).not.toHaveProperty("dc_block");
    expect(ab.chain_b).not.toHaveProperty("dc_block");
    expect(ab.chain_b?.harmonics?.dc_block).toBe(true);
  }
});

it("removes stale DC choices from saved custom comparisons", () => {
  const saved = [{ name: "Old", sel: { stages: { dc: "on" } } }, { name: "Mixed", sel: { stages: { dc: "off", eq: "on" } } }];
  vi.stubGlobal("localStorage", { getItem: (key: string) => key === SAVED_KEY ? JSON.stringify(saved) : null });
  try {
    const [old, mixed] = loadSaved();
    expect(selIsEmpty(old.sel)).toBe(true);
    expect(mixed.sel.stages).toEqual({ eq: "on" });
  } finally {
    vi.unstubAllGlobals();
  }
});
