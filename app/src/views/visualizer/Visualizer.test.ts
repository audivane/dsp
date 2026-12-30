import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { afterEach, expect, it, vi } from "vitest";
import { MockDaemon, MockTransport } from "../../api/mock/mock";
import type { Spectrum } from "../../api/types";
import { knownView, startView } from "../../store/mainView";
import { spectrumStore } from "../../store/spectrum";
import { meterStore } from "../../store/meters";
import { defaults, loadVisualizerPrefs, saveVisualizerPrefs } from "./preferences";
import { watchVisualizer } from "./live";
import { initStore } from "../../store/store";
import type { BlindRun } from "../../store/types";
import { COLUMNS, EXPIRE_MS, ROWS, SpectrumHistory, fractionAt } from "./history";
import { Visualizer } from "./Visualizer";

vi.mock("../../store/store", async (importOriginal) => {
  const real = await importOriginal<typeof import("../../store/store")>();
  return { ...real, useApp: (select: Parameters<typeof real.useApp>[0]) => select(real.store().getState()) };
});

afterEach(() => spectrumStore.clear());

function setup() {
  const daemon = new MockDaemon();
  const transport = new MockTransport(daemon);
  const st = initStore(transport);
  st.set({ conn: "up", view: "visualizer" });
  st.applyStatus(daemon.status());
  return { st, daemon, transport };
}

it("restores the visualizer on desktop and in the in-page engine", () => {
  expect(knownView("visualizer")).toBe("visualizer");
  for (const transport of ["tauri", "engine"] as const) {
    expect(startView({ transport, layout: "wide", editor: "visualizer", session: null })).toBe("visualizer");
  }
});

it("shares one subscription with EQ and never changes its preference", () => {
  const { st, transport } = setup();
  const calls = vi.spyOn(transport, "setSpectrumEnabled");
  st.setSpectrumPrefs({ enabled: true });
  st.setView("eq");
  st.setView("visualizer");
  st.setSpectrumPrefs({ enabled: false });
  expect(calls).not.toHaveBeenCalled();
  st.setView("eq");
  st.setView("visualizer");
  st.setView("remote");
  expect(calls.mock.calls).toEqual([[false], [true], [false]]);
  expect(st.state.spectrum.enabled).toBe(false);
});

it("masks every analysis during local and remote blind runs and rejects late frames", () => {
  const { st, daemon } = setup();
  const render = () => renderToStaticMarkup(createElement(Visualizer));
  const event = { event: "spectrum", data: daemon.spectrum() } as const;
  st.onEvent(event);
  expect(spectrumStore.latest).not.toBeNull();
  const status = daemon.status();
  st.applyStatus({ ...status, ab: { ...daemon.abStatus(), blind: true, current: null } });
  expect(daemon.spectrumEnabled).toBe(false);
  st.onEvent(event);
  expect(spectrumStore.latest).toBeNull();
  expect(render()).toContain("hidden during a blind test");
  expect(render()).not.toMatch(/canvas|Circuit Lab|Output levels/);
  st.applyStatus(status);
  expect(daemon.spectrumEnabled).toBe(true);
  st.set({ blindRun: { phase: "running" } as BlindRun });
  expect(daemon.spectrumEnabled).toBe(false);
  expect(render()).not.toMatch(/canvas|Circuit Lab|Output levels/);
});

it("drops data on a rate change, idle or disconnect", () => {
  const { st, daemon } = setup();
  const push = () => st.onEvent({ event: "spectrum", data: daemon.spectrum() });
  const status = daemon.status();
  push();
  st.applyStatus({ ...status, output_rate: status.output_rate === 48000 ? 44100 : 48000 });
  expect(spectrumStore.latest).toBeNull();
  push();
  st.applyStatus({ ...status, state: "idle" });
  expect(spectrumStore.latest).toBeNull();
  push();
  st.onConnection("down");
  expect(daemon.spectrumEnabled).toBe(false);
  expect(spectrumStore.latest).toBeNull();
  expect(renderToStaticMarkup(createElement(Visualizer))).not.toContain("canvas");
});

function frame(at: number, db: number, epoch = 1) {
  const spectrum: Spectrum = {
    rate: 48000, f_min_hz: 10, bins_per_octave: 24, pre: [], post: Array(270).fill(db),
    stereo: { epoch, side_fraction: null, correlation: null, density: Array(1024).fill(0) },
  };
  return { at, spectrum };
}

it("keeps a bounded history in real time and uses output power at the plotted frequency", () => {
  const history = new SpectrumHistory();
  const first = frame(0, -120);
  first.spectrum.post[24] = 0;
  history.push(first);
  expect(fractionAt(20)).toBe(0);
  expect(fractionAt(20000)).toBe(1);
  expect(history.post.pixels[0]).toBe(255);
  expect(history.post.pixels[1]).toBe(0);
  history.push(frame(100, -120));
  expect(history.post.pixels[0]).toBe(0);
  expect(history.post.pixels[2 * COLUMNS]).toBe(255);
  // A single hot bin contributes half the 1/12-octave window's power.
  expect(history.post.peaks[24]).toBeCloseTo(-3.0103);
  const pixels = history.post.pixels;
  for (let i = 3; i <= ROWS + 3; i++) history.push(frame(i * 50, -120));
  expect(history.post.pixels).toBe(pixels);
  expect(pixels.length).toBe(COLUMNS * ROWS);
  expect(pixels.some(Boolean)).toBe(false);
});

it("clears held peaks and waterfall on gaps, rate or epoch changes and loss of stereo data", () => {
  const rateChange = frame(80, -120);
  rateChange.spectrum.rate = 44100;
  const legacy = frame(80, -120);
  delete legacy.spectrum.stereo;
  for (const next of [frame(EXPIRE_MS, -120), frame(80, -120, 2), rateChange, legacy]) {
    const history = new SpectrumHistory();
    history.push(frame(0, 0));
    history.push(next);
    expect(history.post.peaks[0]).toBe(-120);
    expect(history.post.pixels.some(Boolean)).toBe(false);
    history.clear();
    expect(history.frame).toBeNull();
  }
});

it("coalesces reports, freezes the painted frame, expires gaps and sleeps after unmount", () => {
  const daemon = new MockDaemon();
  const meters = daemon.meters();
  vi.useFakeTimers();
  vi.stubGlobal("document", new EventTarget());
  vi.stubGlobal("window", globalThis);
  vi.stubGlobal("requestAnimationFrame", (cb: FrameRequestCallback) => setTimeout(() => cb(performance.now()), 16));
  vi.stubGlobal("cancelAnimationFrame", clearTimeout);
  const controls = { ...defaults, frozen: false, peakHold: true };
  const plots: (number | undefined)[] = [];
  const levels: (number | undefined)[] = [];
  const live = watchVisualizer(controls,
    history => plots.push(history.frame?.spectrum.post[0]),
    frame => levels.push(frame?.meters.peak_db[0]),
  );
  const push = (db: number) => {
    const now = performance.now();
    spectrumStore.push(frame(now, db).spectrum, now);
    meterStore.push({ ...meters, peak_db: [db, db] }, now);
  };
  try {
    push(-40);
    push(-30);
    vi.advanceTimersByTime(48);
    expect(plots).toEqual([-30, -30]);
    expect(levels).toEqual([-30]);
    push(-10);
    live.update({ ...controls, frozen: true });
    vi.advanceTimersByTime(48);
    expect(plots.at(-1)).toBe(-30);
    expect(levels.at(-1)).toBe(-30);
    live.update(controls);
    push(-20);
    vi.advanceTimersByTime(48);
    expect(plots.at(-1)).toBe(-20);
    expect(levels.at(-1)).toBe(-20);
    vi.advanceTimersByTime(EXPIRE_MS);
    expect(plots.at(-1)).toBeUndefined();
    expect(levels.at(-1)).toBeUndefined();
    expect(vi.getTimerCount()).toBe(0);
    push(-8);
  } finally {
    live.dispose();
    push(-6);
    expect(vi.getTimerCount()).toBe(0);
    meterStore.clear();
    vi.unstubAllGlobals();
    vi.useRealTimers();
  }
});

it("keeps a pushed blind mask when an earlier initial status finishes late", async () => {
  const { st, daemon } = setup();
  const snapshot = daemon.status();
  const call = st.call.bind(st);
  let finish!: () => void;
  const pending = new Promise<void>(resolve => { finish = resolve; });
  vi.spyOn(st, "call").mockImplementation(async (method, params) => {
    if (method === "status") return snapshot;
    if (method === "list_streams") { await pending; return []; }
    return call(method, params);
  });
  const loading = st.loadAll();
  st.onEvent({ event: "status", data: { ...snapshot, ab: { ...daemon.abStatus(), blind: true, current: null } } });
  finish();
  await loading;
  expect(st.state.status?.ab?.blind).toBe(true);
  expect(daemon.spectrumEnabled).toBe(false);
  expect(renderToStaticMarkup(createElement(Visualizer))).not.toContain("canvas");
});

it("persists validated Visualizer settings separately from PEQ and keeps freeze transient", () => {
  const { st } = setup();
  const eq = st.state.spectrum;
  const storage = new Map<string, string>();
  vi.stubGlobal("localStorage", { getItem: (k: string) => storage.get(k), setItem: (k: string, v: string) => storage.set(k, v) });
  try {
    const prefs = { ...defaults, tap: "pre", smoothing: 6, attack: 10, release: 750, seconds: 0, range: 120, peakHold: true } as const;
    saveVisualizerPrefs(prefs);
    expect(loadVisualizerPrefs()).toEqual(prefs);
    expect([...storage.keys()]).toEqual(["avdsp-visualizer"]);
    const markup = renderToStaticMarkup(createElement(Visualizer));
    expect(markup).toContain("Input FFT spectrum");
    expect(markup).toContain('aria-label="Spectrum smoothing"');
    expect(markup).not.toContain('class="viz-key"');
    expect(st.state.spectrum).toEqual(eq);
    storage.set("avdsp-visualizer", JSON.stringify({ tap: "both", smoothing: 99, attack: -1, seconds: 99, frozen: true }));
    expect(loadVisualizerPrefs()).toEqual({ ...defaults, tap: "both" });
    storage.set("avdsp-visualizer", "{");
    expect(loadVisualizerPrefs()).toEqual(defaults);
  } finally {
    vi.unstubAllGlobals();
  }
});

it("matches PEQ attack and release between reports, preserving the last painted snapshot while frozen", () => {
  const history = new SpectrumHistory();
  const first = frame(0, -10);
  first.spectrum.pre = Array(200).fill(-30);
  history.push(first);
  history.advance(0, defaults, false);
  expect(history.post.bins[0]).toBeCloseTo(-10 - 80 * Math.exp(-1 / 60 / 0.025));
  history.advance(100, defaults, false);
  const painted = history.post.bins[0];
  expect(painted).toBeGreaterThan(-11);
  expect(history.pre.bins).toHaveLength(200);
  expect(history.pre.peaks[0]).toBeCloseTo(-30);
  expect(history.pre.pixels[0]).toBeLessThan(history.post.pixels[0]);
  history.advance(140, defaults, true);
  expect(history.post.bins[0]).toBe(painted);
  const second = frame(150, -70);
  second.spectrum.pre = first.spectrum.pre;
  history.push(second);
  history.advance(150, defaults, false);
  const released = -70 + (painted + 70) * Math.exp(-0.05 / 0.3);
  expect(history.post.bins[0]).toBeCloseTo(released);
  history.advance(200, { ...defaults, release: 100 }, false);
  expect(history.post.bins[0]).toBeCloseTo(-70 + (released + 70) * Math.exp(-0.05 / 0.1));
  history.advance(800, defaults, false);
  expect(history.peakAlpha).toBeCloseTo(0.5);
  expect(history.post.bins[0]).toBeLessThan(-50);
});

it("paints reports and controls promptly, caps animation, and sleeps while hidden or frozen", () => {
  const meters = new MockDaemon().meters();
  const doc = Object.assign(new EventTarget(), { hidden: false });
  vi.useFakeTimers();
  vi.stubGlobal("document", doc);
  vi.stubGlobal("window", globalThis);
  vi.stubGlobal("requestAnimationFrame", (cb: FrameRequestCallback) => setTimeout(() => cb(performance.now()), 8));
  vi.stubGlobal("cancelAnimationFrame", clearTimeout);
  const controls = { ...defaults, frozen: false };
  const draws: (number | undefined)[] = [];
  const stereo: (number | undefined)[] = [];
  const levels = vi.fn();
  const thaw = vi.fn();
  const push = vi.spyOn(SpectrumHistory.prototype, "push");
  const live = watchVisualizer(controls, (history, _, redrawStereo) => {
    draws.push(history.post.bins[0]);
    if (redrawStereo) stereo.push(history.frame?.spectrum.post[0]);
  }, levels, thaw);
  const report = (db: number) => spectrumStore.push(frame(performance.now(), db).spectrum, performance.now());
  try {
    meterStore.push(meters, performance.now());
    vi.advanceTimersByTime(8);
    report(-20);
    meterStore.push({ ...meters, peak_db: [-10, -10] }, performance.now());
    vi.advanceTimersByTime(8);
    expect(stereo).toEqual([undefined, -20]);
    expect(levels).toHaveBeenCalledTimes(1);
    live.update({ ...controls, peakHold: true });
    vi.advanceTimersByTime(8);
    expect(draws).toHaveLength(3);
    vi.advanceTimersByTime(24);
    expect(draws).toHaveLength(3);
    expect(levels).toHaveBeenCalledTimes(2);
    vi.advanceTimersByTime(8);
    expect(draws).toHaveLength(4);
    expect(draws[3]).toBeGreaterThan(draws[2]!);
    expect(stereo).toHaveLength(2);
    expect(push).toHaveBeenCalledTimes(1);
    report(-4);
    live.update({ ...controls, frozen: true });
    vi.advanceTimersByTime(80);
    expect(draws).toHaveLength(5);
    expect(draws[4]).toBe(draws[3]);
    expect(push).toHaveBeenCalledTimes(1);
    vi.advanceTimersByTime(EXPIRE_MS);
    expect(draws.at(-1)).toBeUndefined();
    expect(vi.getTimerCount()).toBe(0);
    expect(thaw).toHaveBeenCalledOnce();
    report(-3);
    vi.advanceTimersByTime(8);
    expect(stereo.at(-1)).toBe(-3);
    const painted = draws.length;
    report(-5);
    vi.advanceTimersByTime(16);
    expect(draws).toHaveLength(painted);
    live.setVisible(false);
    report(-12);
    expect(vi.getTimerCount()).toBe(0);
    live.setVisible(true);
    vi.advanceTimersByTime(8);
    expect(stereo.at(-1)).toBe(-12);
    doc.hidden = true;
    doc.dispatchEvent(new Event("visibilitychange"));
    report(-5);
    expect(vi.getTimerCount()).toBe(0);
    doc.hidden = false;
    doc.dispatchEvent(new Event("visibilitychange"));
    vi.advanceTimersByTime(16);
    expect(draws.at(-1)).toBeUndefined();
    expect(vi.getTimerCount()).toBe(0);
  } finally {
    live.dispose();
    push.mockRestore();
    meterStore.clear();
    vi.unstubAllGlobals();
    vi.useRealTimers();
  }
});
