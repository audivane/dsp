import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { afterEach, expect, it, vi } from "vitest";
import { MockDaemon, MockTransport } from "../../api/mock/mock";
import { TauriTransport } from "../../api/tauri";
import { defaultCrossfeed } from "../../lib/effects";
import { fixedSpeakerRate, speakerConflicts } from "../../lib/speaker";
import { initStore, store } from "../../store/store";
import { SpeakerLab } from "./SpeakerLab";
import { open } from "@tauri-apps/plugin-dialog";

// Static rendering needs a snapshot without a browser subscription.
vi.mock("../../store/store", async (importOriginal) => {
  const real = await importOriginal<typeof import("../../store/store")>();
  return { ...real, useApp: (select: Parameters<typeof real.useApp>[0]) => select(real.store().getState()) };
});
vi.mock("@tauri-apps/plugin-dialog", () => ({ open: vi.fn() }));

async function setup() {
  const daemon = new MockDaemon();
  daemon.config.ab = null;
  daemon.config.rate.follow_source = false;
  const transport = new MockTransport(daemon, { request: 0 });
  const st = initStore(transport);
  await st.refreshConfig();
  return { st, daemon, transport };
}

const render = () => renderToStaticMarkup(createElement(SpeakerLab));
afterEach(() => vi.restoreAllMocks());

it("uses a native single JSON picker and handles cancellation", async () => {
  vi.mocked(open).mockResolvedValueOnce(null);
  expect(await new TauriTransport().pickSpeaker()).toBeNull();
  expect(open).toHaveBeenCalledWith(expect.objectContaining({ multiple: false, directory: false, filters: [expect.objectContaining({ extensions: ["json", "JSON"] })] }));
});

it("sends conservative defaults, reads back compensation and preserves queued edits", async () => {
  const { st, daemon, transport } = await setup();
  const calls = vi.spyOn(transport, "call");
  expect(await st.loadSpeaker()).toBe(true);
  const path = "/examples/speaker/neutral.json";
  expect(calls).toHaveBeenCalledWith("set_speaker", { enabled: true, path, drive_db: -6, trim_db: -24, compensated: false });
  expect(render()).toContain("Neutral Roomcal baked in");
  await Promise.all([st.editSpeaker(path, { drive_db: -36 }), st.editSpeaker(path, { trim_db: -60 }), st.editSpeaker(path, { enabled: false })]);
  expect(daemon.config.chain.speaker).toEqual({ path, enabled: false, compensated: true, drive_db: -36, trim_db: -60 });
  expect(await st.editSpeaker(path, { enabled: true })).toBe(true);
  expect(await st.editSpeaker(path, null)).toBe(true);
  expect(calls).toHaveBeenCalledWith("set_speaker", null);
  expect(daemon.config.chain.speaker).toBeUndefined();
});

it("keeps the last profile on cancellation, picker failure, invalid levels or stale edits", async () => {
  const { st, daemon, transport } = await setup();
  await st.loadSpeaker();
  const previous = daemon.config.chain.speaker!;
  vi.spyOn(transport, "pickSpeaker").mockResolvedValueOnce(null).mockRejectedValueOnce(new Error("Dialog failed"));
  expect(await st.loadSpeaker()).toBe(false);
  expect(await st.loadSpeaker()).toBe(false);
  expect(st.getState().toast?.text).toContain("Dialog failed");
  expect(await st.editSpeaker(previous.path, { drive_db: 1 })).toBe(false);
  expect(await st.editSpeaker(previous.path, { trim_db: -61 })).toBe(false);
  expect(daemon.config.chain.speaker).toEqual(previous);
  await st.loadSpeaker();
  expect(await st.editSpeaker(previous.path, null)).toBe(false);
  expect(render()).toContain("Uncompensated");
  await st.loadCalibration();
  expect(render()).toContain("Room calibration downstream");
  expect(await st.loadSpeaker()).toBe(false);
  expect(st.getState().toast?.text).toContain("Turn off room calibration");
});

it("blocks enabling a compensated model with Roomcal but permits an uncompensated replacement", async () => {
  const { st, daemon } = await setup();
  await st.loadSpeaker();
  await st.editSpeaker(daemon.config.chain.speaker!.path, { enabled: false });
  await st.loadCalibration();
  expect(render()).toContain("Turn off room calibration before enabling this model");
  expect(render()).toMatch(/class="pwr stage-pwr" disabled=""[^>]*aria-label="Virtual speaker on"/);
  expect(await st.loadSpeaker("/library/speaker/Studio.json")).toBe(true);
  expect(render()).toContain('aria-label="Virtual speaker on"');
  expect(render()).toContain("Room calibration downstream");
});

it("requires fixed 48 kHz stereo and excludes followers and binaural", async () => {
  const { st, daemon } = await setup();
  const cfg = daemon.config;
  cfg.rate.follow_source = true;
  expect(await st.loadSpeaker()).toBe(true);
  expect(daemon.config.chain.speaker?.enabled).toBe(false);
  expect(daemon.config.rate.follow_source).toBe(true);
  expect(render()).toContain("Set fixed 48 kHz");
  expect(fixedSpeakerRate({ ...cfg.rate, allowed_rates: [48000] })).toBe(true);
  expect(fixedSpeakerRate({ ...cfg.rate, default_rate: 44100, follow_source: false })).toBe(false);
  const other = new MockDaemon({ followers: ["USB", "SPK"] });
  expect(Object.values(speakerConflicts(other.config)).join(" ")).toMatch(/followers/);
  cfg.chain.crossfeed = { ...defaultCrossfeed(), enabled: true, mode: "binaural" };
  expect(speakerConflicts(cfg).binaural).toContain("binaural");
});

it("shows live faults only on desktop and mock", async () => {
  const { daemon } = await setup();
  store().set({ status: { ...daemon.status(), speaker_fault: "Renderer stopped" } });
  expect(render()).toContain("Renderer stopped");
  store().set({ transport: "tauri" });
  expect(render()).toContain("Renderer stopped");
  for (const transport of ["engine", "web"] as const) {
    store().set({ transport });
    expect(render()).toBe("");
  }
});

it("applies library files through the normal config edits without a picker or changes to other filters", async () => {
  const { st, daemon, transport } = await setup();
  const speakerPicker = vi.spyOn(transport, "pickSpeaker");
  const irPicker = vi.spyOn(transport, "pickImpulseResponse");
  const speaker = "/library/speaker/Studio.json";
  const headphones = "/library/headphone/Reference.wav";
  expect(await st.loadSpeaker(speaker)).toBe(true);
  expect(daemon.config.chain.speaker).toMatchObject({ path: speaker, enabled: true, drive_db: -6, trim_db: -24 });
  expect(await st.loadSpeaker("/library/speaker/broken.wav")).toBe(false);
  expect(daemon.config.chain.speaker?.path).toBe(speaker);
  const existing = st.convolution().map((c) => ({ ...c, enabled: false }));
  await st.editConvolution(() => existing);
  expect(await st.addImpulseResponse(headphones)).toBe(true);
  expect(st.convolution()).toEqual([...existing, { ir_path: headphones, enabled: !existing.length, gain_db: 0, name: null }]);
  expect(speakerPicker).not.toHaveBeenCalled();
  expect(irPicker).not.toHaveBeenCalled();
});
