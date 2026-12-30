import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { expect, it, vi } from "vitest";
import type { HarmonicsSpectrum } from "../../api/types";
import { ToneAnalysis, ToneReadout } from "./ToneAnalysis";

const state = vi.hoisted(() => ({
  conn: "up", statusEpoch: 1, configEpoch: 1, connEpoch: 1,
  config: { dsp_enabled: true, chain: { harmonics: { enabled: true, devices: [{}] } } },
  stageCaps: {}, blindRun: { phase: "running" }, status: { ab: { blind: false }, active_sink: "dsp" },
}));
vi.mock("../../store/store", () => ({ store: () => ({}), useApp: (select: (s: typeof state) => unknown) => select(state) }));

function spectrum(): HarmonicsSpectrum {
  return {
    rate_hz: 48000, freq_hz: 5000, level_dbfs: -18, word: { bits: 24, dither: "tpdf" }, bin_hz: 1, freqs_hz: [],
    lines: [{
      trace: { kind: "stage" }, gain_db: 0, thd_db: -40, thd_n_db: -20, floor_db: -120,
      levels_db: [], levels_lo_db: [], wave: [],
      peaks: [
        { order: 2, freq_hz: 10000, level_db: -60, aliased: false },
        { order: 5, freq_hz: 23000, level_db: -15, aliased: true },
      ],
    }],
  };
}

const render = (result: HarmonicsSpectrum | string) => renderToStaticMarkup(createElement(ToneReadout, { result, onRetry: () => {} }));

it("uses the measured totals independently of the displayed peaks and excludes aliases", () => {
  const html = render(spectrum());
  expect(html).toContain("1.00 % / −40.0 dB");
  expect(html).toContain("10.00 % / −20.0 dB");
  expect(html).toContain("−60.0 dB");
  expect(html).toContain("H4");
  expect(html).not.toContain("H5");
});

it("never presents a failed measurement's numerical placeholders", () => {
  const data = spectrum();
  data.lines[0].failure = "Circuit fault";
  expect(render(data)).toContain("Circuit fault");
  expect(render(data)).not.toContain("%");
  expect(render("Offline")).toContain("Retry");
  data.lines = [];
  expect(render(data)).toContain("Measurement unavailable");
});

it("hides the entire panel in local and remote blind trials", () => {
  expect(renderToStaticMarkup(createElement(ToneAnalysis))).toBe("");
  state.blindRun.phase = "done";
  state.status.ab.blind = true;
  expect(renderToStaticMarkup(createElement(ToneAnalysis))).toBe("");
  state.status.ab.blind = false;
  expect(renderToStaticMarkup(createElement(ToneAnalysis))).toContain("simulated THD");
});

it("does not run a shadow circuit when the stage or DSP is bypassed", () => {
  const renderPanel = () => renderToStaticMarkup(createElement(ToneAnalysis));
  state.blindRun.phase = "done";
  state.config.chain.harmonics.enabled = false;
  expect(renderPanel()).toBe("");
  state.config.chain.harmonics.enabled = true;
  state.status.active_sink = "direct";
  expect(renderPanel()).toBe("");
  state.status.active_sink = "dsp";
  state.config.dsp_enabled = false;
  expect(renderPanel()).toBe("");
  state.config.dsp_enabled = true;
});

it("keeps valid THD when the noise estimate is unavailable and no orders fit", () => {
  const data = spectrum();
  data.freq_hz = 16000;
  data.lines[0].thd_n_db = Number.NaN;
  data.lines[0].thd_db = -200;
  const html = render(data);
  expect(html).toContain("none");
  expect(html).not.toContain("THD+N");
  expect(html).toContain("No harmonics below half the output rate");
});
