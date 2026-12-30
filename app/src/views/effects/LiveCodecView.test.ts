import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { expect, it, vi } from "vitest";
import { Sidebar } from "../../components/Sidebar";
import { MockDaemon, MockTransport } from "../../api/mock/mock";
import { engineCallClass } from "../../api/engine/calls";
import { visibleView } from "../../store/mainView";
import { initStore } from "../../store/store";
import { LiveCodecView } from "./LiveCodecView";

vi.mock("../../store/store", async (importOriginal) => {
  const real = await importOriginal<typeof import("../../store/store")>();
  return { ...real, useApp: (select: Parameters<typeof real.useApp>[0]) => select(real.store().getState()) };
});

async function setup() {
  const d = new MockDaemon();
  d.config.ab = null;
  d.config.rate = { ...d.config.rate, default_rate: 48000, allowed_rates: [44100, 48000], follow_source: false };
  const st = initStore(new MockTransport(d, { request: 0 }));
  await st.refreshConfig();
  return { d, st };
}

it("requires explicit desktop rate setup and retains bitrate through queued power edits", async () => {
  const { d, st } = await setup();
  d.config.rate.follow_source = true;
  await st.refreshConfig();
  expect(renderToStaticMarkup(createElement(LiveCodecView))).toContain("Set fixed 48 kHz");
  expect(() => d.handle({ method: "set_codec", params: { enabled: true, kbps: 128 } })).toThrow(/fixed 48/);
  await st.editRate((rate) => ({ ...rate, follow_source: false }));
  st.setStageEnabled("opus", true);
  st.editStage("opus", (c) => ({ enabled: !!c?.enabled, kbps: 96 }));
  await st.queue.drained();
  expect(d.config.chain.codec).toEqual({ enabled: true, kbps: 96 });
  expect(renderToStaticMarkup(createElement(LiveCodecView))).toContain("96 kbps");
  st.setStageEnabled("opus", false);
  await st.queue.drained();
  expect(d.config.chain.codec).toEqual({ enabled: false, kbps: 96 });
});

it("allows Player at 48 kHz independently of the desktop file comparison", async () => {
  const { d, st } = await setup();
  expect(engineCallClass("set_codec")).toBe("real");
  expect(visibleView("opus", false, "engine")).toBe("opus");
  expect(visibleView("codec", false, "engine")).toBe("eq");
  d.config.rate.follow_source = true;
  await st.refreshConfig();
  st.set({ transport: "engine" });
  const page = renderToStaticMarkup(createElement(LiveCodecView));
  expect(page).toContain("Codec on");
  expect(page).not.toContain("File preprocessing");
  expect(page).toContain("48 kHz stereo");
  expect(page).not.toContain("Set fixed");
  d.config.rate.allowed_rates = [44100];
  await st.refreshConfig();
  expect(renderToStaticMarkup(createElement(LiveCodecView))).toContain("Allow 48 kHz");
});

it("validates bitrate, A/B and rate changes atomically and restores output presets", async () => {
  const { d } = await setup();
  const set = (kbps: number) => d.handle({ method: "set_codec", params: { enabled: true, kbps } });
  set(32);
  d.handle({ method: "save_preset", params: { name: "Live", part: "output", overwrite: false } });
  set(256);
  for (const kbps of [31, 32.5, 257]) expect(() => set(kbps)).toThrow(/bitrate/);
  expect(() => d.handle({ method: "set_rate", params: { ...d.config.rate, follow_source: true } })).toThrow(/48 kHz/);
  expect(() => d.handle({ method: "set_ab", params: { b: { patch: {} }, level: { mode: "off" }, headroom: { mode: "auto" } } })).not.toThrow();
  expect(d.config.chain.codec?.kbps).toBe(256);
  d.handle({ method: "set_codec", params: null });
  expect(d.config.chain.codec).toBeUndefined();
  d.handle({ method: "load_preset", params: { name: "Live", part: "output" } });
  expect(d.config.chain.codec?.kbps).toBe(32);
});

it("blocks followers in either edit order and allows parked outputs", async () => {
  const { d } = await setup();
  const follower = { device: "hw:CARD=SPK,DEV=0", enabled: true, trim_ms: 0, volume_db: 0, follow_volume: true };
  const enable = () => d.handle({ method: "set_codec", params: { enabled: true, kbps: 96 } });
  d.config.outputs.followers = [follower];
  d.config.outputs.max_followers = 1;
  expect(enable).toThrow(/followers/);
  d.config.outputs.max_followers = 0;
  enable();
  expect(() => d.handle({ method: "set_config", params: {
    ...d.config, outputs: { ...d.config.outputs, max_followers: 1 },
  } })).toThrow(/followers/);
  expect(d.config.outputs.max_followers).toBe(0);
});

it("keeps file Codec separate and puts Codec immediately before Pitch on both transports", async () => {
  const { st } = await setup();
  for (const transport of ["tauri", "engine"] as const) {
    st.set({ transport });
    const sidebar = renderToStaticMarkup(createElement(Sidebar));
    const names = Array.from(sidebar.matchAll(/class="nav-name">([^<]+)/g), (m) => m[1]);
    expect(names).not.toContain("Codec ABX");
    expect(names.slice(names.indexOf("Codec"), names.indexOf("Pitch") + 1)).toEqual(["Codec", "Pitch"]);
  }
});

it.each([
  { kind: "lc3", kbps: 320, delay: "12.5 ms delay" },
  { kind: "pcm16", kbps: 1536, delay: "0 ms delay" },
] as const)("keeps $kind through power edits and rejects unsupported bitrates", async ({ kind, kbps, delay }) => {
  const { d, st } = await setup();
  st.editStage("opus", () => ({ enabled: false, kind, kbps }));
  st.setStageEnabled("opus", true);
  await st.queue.drained();
  expect(d.config.chain.codec).toEqual({ enabled: true, kind, kbps });
  const page = renderToStaticMarkup(createElement(LiveCodecView));
  expect(page).toContain(delay);
  expect(page).toContain(`${kbps} kbps`);
  expect(() => d.handle({ method: "set_codec", params: { enabled: true, kind, kbps: 100 } })).toThrow(/bitrate/);
  expect(d.config.chain.codec).toEqual({ enabled: true, kind, kbps });
});

it.each([
  ["aac", 128, 256, 80],
  ["aac", 128, 512, 85.33],
  ["aac", 128, 1024, 106.67],
  ["mp2", 192, 2048, 122.67],
  ["mp2", 192, 256, 53.33],
  ["ogg_vorbis", 160, 256, 96],
  ["mp3", 64, 256, 186.67],
  ["mp3", 96, 128, 160],
  ["mp3", 96, 256, 165.33],
  ["mp3", 128, 256, 138.67],
  ["mp3", 160, 256, 138.67],
  ["mp3", 192, 256, 117.33],
  ["mp3", 320, 256, 117.33],
] as const)("estimates %s at %i kbps with a %i-frame buffer", async (kind, kbps, quantum, ms) => {
  const { d, st } = await setup();
  d.config.quantum = quantum;
  d.config.chain.codec = { enabled: true, kind, kbps };
  await st.refreshConfig();
  const page = renderToStaticMarkup(createElement(LiveCodecView));
  expect(page).toContain(`${ms} ms estimated delay`);
  expect(page).toContain("The actual device period can vary.");
});
