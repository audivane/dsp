import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { expect, it, vi } from "vitest";
import { MockDaemon, MockTransport } from "../../api/mock/mock";
import {
  crossfeedResponse, crossfeedSummary, defaultCrossfeed, IMAGE_PRESETS, imagePreset, stereoWidthLabel,
} from "../../lib/crossfeedEffects";
import { initStore } from "../../store/store";
import { CrossfeedPlot, transferPath } from "./CrossfeedPlot";
import { CrossfeedView } from "./CrossfeedView";

vi.mock("../../store/store", async (importOriginal) => {
  const real = await importOriginal<typeof import("../../store/store")>();
  return { ...real, useApp: (select: Parameters<typeof real.useApp>[0]) => select(real.store().getState()) };
});

const base = { ...defaultCrossfeed(), mode: "none" as const };

it.each([44100, 48000, 96000])("keeps Linkwitz mid flat and includes both side filters at %i Hz", (rate) => {
  const c = { ...base, mode: "linkwitz" as const };
  const freqs = [100, 796.4, 5000];
  const plain = crossfeedResponse(c, rate, freqs);
  expect(plain.cross![1].phase).toBeCloseTo(-45, 7);
  expect(plain.direct![1].phase).toBeGreaterThan(0);
  const shaped = crossfeedResponse({ ...c, width: 0, width_shape: "above_bass", width_corner_hz: 796.4, mono_bass: true }, rate, freqs);
  for (const mid of shaped.mid!) {
    expect(mid.db).toBeCloseTo(plain.mid![0].db, 8);
    expect(mid.phase).toBeCloseTo(0, 8);
  }
  const filter = crossfeedResponse({ ...base, width: 0, width_shape: "above_bass", width_corner_hz: 796.4 }, rate, freqs);
  expect(filter.side[1].phase).toBeCloseTo(-45, 7);
  expect(filter.side[1].db).toBeCloseTo(-3.0103, 4);
  expect(shaped.side[0].phase).toBeCloseTo(plain.side[0].phase! + filter.side[0].phase! + 90, 6);
  expect(shaped.side[0].db).toBeCloseTo(plain.side[0].db + filter.side[0].db - 3.0103, 4);
});

it("uses the digital bs2b pole and preserves the selected feed at DC", () => {
  const c = { ...base, mode: "bs2b_custom" as const, cutoff_hz: 1200, feed_db: 8 };
  const r = crossfeedResponse(c, 48000, [0, 1200]);
  expect(r.direct![0].db - r.cross![0].db).toBeCloseTo(8, 8);
  const omega = 2 * Math.PI * 1200 / 48000;
  const lag = Math.atan2(Math.sin(omega), Math.exp(omega) - Math.cos(omega));
  expect(r.cross![1].phase).toBeCloseTo(-lag * 180 / Math.PI, 8);
});

it("distinguishes cancellation from inversion and breaks phase wraps", () => {
  const absent = { db: -Infinity, phase: null };
  expect(crossfeedResponse(base, 48000, [500]).cross).toEqual([absent]);
  expect(crossfeedResponse(imagePreset(defaultCrossfeed(), "Mono"), 48000, [500]).side).toEqual([absent]);
  expect(Math.abs(crossfeedResponse({ ...base, width: 2 }, 48000, [500]).cross![0].phase!)).toBe(180);
  const points = [170, 179, -179, null, -160].map((phase) => ({ db: 0, phase }));
  expect(transferPath(points, "phase", Number, Number).match(/[ML]/g)).toEqual(["M", "L", "M", "M"]);
});

it("shows only processing on measured side and keeps setup across all presets", () => {
  const setup = {
    mode: "binaural" as const, enabled: false, binaural_path: "room.sofa",
    speaker_azimuth_deg: 42, speaker_elevation_deg: 10, binaural_left_trim_db: 2, binaural_right_trim_db: -3,
  };
  const c = { ...base, ...setup, mono_bass: true };
  for (const preset of Object.keys(IMAGE_PRESETS) as (keyof typeof IMAGE_PRESETS)[]) {
    expect(imagePreset(c, preset)).toMatchObject(setup);
  }
  expect(imagePreset(c, "Reset")).toEqual({ ...base, ...setup });
  const r = crossfeedResponse(c, 48000, [100]);
  expect(Object.keys(r)).toEqual(["side"]);
  expect(r.side[0].phase).toBeCloseTo(90, 7);
  expect(r.side[0].db).toBeCloseTo(-3.0103, 4);
  const html = renderToStaticMarkup(createElement(CrossfeedPlot, { config: c, rate: 48000, on: false }));
  expect(html).toContain("Side processing only");
  expect(html).not.toMatch(/Direct|Cross|Mid|NaN|Infinity/);
});

it("offers the adjustable corner only above bass and reserves Mono for flat zero", async () => {
  const daemon = new MockDaemon();
  const c = { ...base, width: 0, width_shape: "above_bass" as const, width_corner_hz: 1200 };
  daemon.config.chain.crossfeed = c;
  const st = initStore(new MockTransport(daemon, { request: 0 }));
  await st.refreshConfig();
  const html = renderToStaticMarkup(createElement(CrossfeedView));
  expect(html).toContain("Width corner");
  expect(html).toContain("1200 Hz");
  expect(html).toContain("Mid / Side");
  expect(html).toContain("Magnitude and phase");
  expect(stereoWidthLabel(0, c.width_shape)).not.toBe("Mono");
  expect(crossfeedSummary(c)).not.toContain("Mono");
  daemon.config.chain.crossfeed = imagePreset(c, "Mono");
  await st.refreshConfig();
  expect(renderToStaticMarkup(createElement(CrossfeedView))).not.toContain("Width corner");
  expect(crossfeedSummary(daemon.config.chain.crossfeed)).toBe("Mono");
});
