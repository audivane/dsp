import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { expect, it, vi } from "vitest";
import { MockDaemon, MockTransport } from "../../api/mock/mock";
import { buildCustom, playingSel, withSaved } from "../../lib/ab/abCustom";
import { liveRouteIssue, trialIssue } from "../../lib/ab/liveStages";
import { initStore } from "../../store/store";
import { AbCustomBuilder } from "./AbCustomBuilder";

vi.mock("../../store/store", async (importOriginal) => {
  const real = await importOriginal<typeof import("../../store/store")>();
  return { ...real, useApp: (select: Parameters<typeof real.useApp>[0]) => select(real.store().getState()) };
});

const speaker = { path: "/examples/speaker/neutral.json", drive_db: -8, trim_db: -16 };
const sel = { stages: {}, codec: { kind: "opus" as const, kbps: 128 }, speaker };
const plan = { mode: "abx", feedback: "end", trials: 4 } as const;

async function setup() {
  const d = new MockDaemon();
  d.config.ab = null;
  d.config.rate = { ...d.config.rate, follow_source: false, default_rate: 48000, allowed_rates: [44100, 48000] };
  const st = initStore(new MockTransport(d, { request: 0 }));
  await st.refreshConfig();
  return { d, st };
}

it("offers simultaneous B editors on desktop and keeps the fitted model out of Player", async () => {
  const { st } = await setup();
  st.setAbCustomSel(sel);
  const render = () => renderToStaticMarkup(createElement(AbCustomBuilder));
  const desktop = render();
  for (const text of ["Follow A", "B Opus bitrate", "B speaker drive", "B speaker trim", "neutral.json", "Browse for B"]) expect(desktop).toContain(text);
  st.set({ transport: "engine" });
  expect(render()).toContain("B Opus bitrate");
  expect(render()).not.toContain("B speaker drive");
  expect(render()).toContain("require the desktop app");
});

it("round trips pinned choices, including off and settings that now equal A", async () => {
  const { d, st } = await setup();
  for (const choice of [sel, { stages: {}, codec: null, speaker: null }]) {
    const built = buildCustom(d.config.chain, choice);
    expect(await st.setAbCustom(built.patch!, built.label)).toBeNull();
    const b = d.config.ab!.chain_b!;
    expect(b.speaker?.compensated).toBe(choice.speaker ? true : undefined);
    if (choice.speaker) {
      d.handle({ method: "set_codec", params: { enabled: true, kbps: 128 } });
      d.handle({ method: "set_speaker", params: { enabled: true, compensated: false, ...speaker } });
    } else {
      d.handle({ method: "set_codec", params: null });
      d.handle({ method: "set_speaker", params: null });
    }
    const restored = playingSel(d.config.chain, d.config.ab, [], {});
    expect(restored).toEqual(choice);
    expect(buildCustom(d.config.chain, withSaved([], { name: "Test", sel: restored })[0].sel).patch).toEqual(built.patch);
  }
});

it("checks B-only routes before applying and on later rate and output edits", async () => {
  const { d, st } = await setup();
  const cfg = d.config;
  for (const choice of [{ ...sel, speaker: undefined }, { ...sel, codec: undefined }]) {
    const built = buildCustom(cfg.chain, choice);
    expect(await st.setAbCustom(built.patch!, built.label)).toBeNull();
    const rate = { ...cfg.rate, follow_source: true };
    expect(() => d.handle({ method: "set_rate", params: rate })).toThrow(/48 kHz/);
    expect(cfg.rate.follow_source).toBe(false);
    const outputs = new MockDaemon({ followers: ["USB", "SPK"] }).config.outputs;
    expect(() => d.handle({ method: "set_config", params: { ...cfg, outputs } })).toThrow(/followers/);
    expect(liveRouteIssue({ ...cfg, rate }, "engine")).toBe(choice.codec ? null : "Fitted virtual speakers require the desktop app.");
    expect(trialIssue(cfg, { ...d.status(), graph_rate: 44100 })).toMatch(/48 kHz/);
  }
  for (const codec of [31, 32.5, 257]) expect(buildCustom(cfg.chain, { stages: {}, codec }).errors).toHaveLength(1);
});

it.each(["speaker_fault", "codec_fault"] as const)("blocks and abandons unscored trials on %s", async (key) => {
  const { d, st } = await setup();
  const built = buildCustom(d.config.chain, sel);
  expect(await st.setAbCustom(built.patch!, built.label)).toBeNull();
  const status = d.status();
  st.set({ conn: "up", status: { ...status, [key]: "Renderer failed" } });
  expect(await st.blindStart(plan, "A", "B")).toBe("Renderer failed");
  st.set({ status });
  expect(await st.blindStart(plan, "A", "B")).toBeNull();
  expect(st.getState().blindRun?.phase).toBe("running");
  st.blindWatchStatus({ ...d.status(), [key]: "Renderer failed" });
  expect(st.blindExport()).toMatchObject({ outcome: "abandoned", result: null, abandoned_reason: "Renderer failed" });
});

it("pins legacy numeric B to Opus when A uses LC3 at the same bitrate", async () => {
  const { d, st } = await setup();
  d.handle({ method: "set_codec", params: { enabled: true, kind: "lc3", kbps: 128 } });
  const legacy = buildCustom(d.config.chain, { stages: {}, codec: 128 });
  expect(legacy.patch).toEqual({ codec: { enabled: true, kind: "opus", kbps: 128 } });
  expect(await st.setAbCustom(legacy.patch!, legacy.label)).toBeNull();
  expect(playingSel(d.config.chain, d.config.ab, [], {}).codec).toEqual(sel.codec);
});

it.each([{ kind: "lc3", kbps: 320 }, { kind: "pcm16", kbps: 1536 }] as const)("saves and validates $kind in B", async (codec) => {
  const { d, st } = await setup();
  const saved = withSaved([], { name: "Test", sel: { stages: {}, codec } })[0];
  const built = buildCustom(d.config.chain, saved.sel);
  expect(await st.setAbCustom(built.patch!, built.label)).toBeNull();
  expect(playingSel(d.config.chain, d.config.ab, [], {}).codec).toEqual(codec);
  expect(buildCustom(d.config.chain, { stages: {}, codec: { ...codec, kbps: 100 } }).errors).toHaveLength(1);
  expect(liveRouteIssue({ ...d.config, rate: { ...d.config.rate, allowed_rates: [44100] } }, "engine")).toMatch(/48 kHz/);
});
