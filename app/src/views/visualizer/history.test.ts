import { expect, it, vi } from "vitest";
import { SPEC_PEAK_HOLD_MS } from "../../lib/plot/spectrum";
import { COLUMNS, EXPIRE_MS, ROWS_PER_SECOND, SpectrumHistory } from "./history";
import { createPlots } from "./plots";
import { defaults } from "./preferences";

vi.mock("../../theme", () => ({ cssVar: () => "#000" }));
vi.mock("../../lib/plot/canvasScale", () => ({ canvasScale: () => 1 }));

function frame(at: number, db: number) {
  const bins = Array(240).fill(db);
  return { at, spectrum: { rate: 48000, f_min_hz: 20, bins_per_octave: 24, pre: bins, post: bins } };
}

it("preserves the painted curve and held maximum across range changes", () => {
  const history = new SpectrumHistory();
  history.push(frame(0, -5));
  history.advance(0, defaults, false);
  history.push(frame(50, -100));
  history.advance(50, defaults, false);
  const painted = history.post.bins[0];
  history.advance(100, { ...defaults, range: 120 }, true);
  expect(history.post.bins[0]).toBe(painted);
  expect(history.post.peaks[0]).toBeCloseTo(-5);
  history.push(frame(150, -100), { ...defaults, range: 60 });
  expect(history.post.peaks[0]).toBeCloseTo(-5);
});

it("glides after hold expiry without spending the same time on report arrival", () => {
  const history = new SpectrumHistory();
  history.push(frame(0, -10));
  for (let at = 100; at <= SPEC_PEAK_HOLD_MS; at += 100) {
    history.push(frame(at, -80));
    history.advance(at, defaults, false);
  }
  expect(history.post.peaks[0]).toBeCloseTo(-10);
  history.advance(SPEC_PEAK_HOLD_MS + 40, defaults, false);
  expect(history.post.peaks[0]).toBeCloseTo(-10.4);
  history.push(frame(SPEC_PEAK_HOLD_MS + 100, -80));
  history.advance(SPEC_PEAK_HOLD_MS + 100, defaults, false);
  expect(history.post.peaks[0]).toBeCloseTo(-11);
});

it("fades a stale trace before expiry even with a one-second release", () => {
  const history = new SpectrumHistory();
  const prefs = { ...defaults, release: 1000 };
  history.push(frame(0, 0), prefs);
  for (let at = 0; at < EXPIRE_MS; at += 20) history.advance(at, prefs, false);
  expect(history.post.bins[0]).toBeLessThan(-118);
  expect(history.peakAlpha).toBeLessThan(0.05);
});

it("skips both histories while off and resumes without bridging the gap", () => {
  const history = new SpectrumHistory();
  history.push(frame(0, 0));
  const record = [vi.spyOn(history.pre, "record"), vi.spyOn(history.post, "record")];
  history.push(frame(100, -10), { ...defaults, seconds: 0 });
  for (const spy of record) expect(spy).not.toHaveBeenCalled();
  history.push(frame(200, -105));
  expect(history.post.pixels[0]).toBeGreaterThan(0);
  expect(history.post.pixels[COLUMNS]).toBe(0);
});

it("remaps a frozen waterfall and uploads only visible rows when the cache changes", () => {
  const uploads: number[][] = [];
  const ctx = new Proxy({
    createImageData: (w: number, h: number) => ({ data: new Uint8ClampedArray(w * h * 4) }),
    getImageData: () => ({ data: Uint32Array.from({ length: 256 }, (_, i) => i) }),
    createLinearGradient: () => ({ addColorStop() {} }),
    putImageData(image: ImageData, ...rect: number[]) {
      uploads.push([new Uint32Array(image.data.buffer)[0], ...rect]);
    },
  }, { get: (target, key) => Reflect.get(target, key) ?? (() => {}) });
  const canvas = () => ({ clientWidth: 600, clientHeight: 400, getContext: () => ctx }) as unknown as HTMLCanvasElement;
  vi.stubGlobal("document", { createElement: canvas });
  try {
    const plots = createPlots(canvas(), canvas());
    const history = new SpectrumHistory();
    history.push(frame(0, -105));
    const draw = (range: number, seconds = 3) => plots.spectrum(history, { ...defaults, range, seconds });
    draw(90);
    draw(90);
    draw(120);
    draw(120, 6);
    draw(120, 6);
    expect(uploads).toEqual([
      [0, 0, 0, 0, 0, COLUMNS, 3 * ROWS_PER_SECOND],
      [history.post.pixels[0], 0, 0, 0, 0, COLUMNS, 3 * ROWS_PER_SECOND],
      [history.post.pixels[0], 0, 0, 0, 0, COLUMNS, 6 * ROWS_PER_SECOND],
    ]);
  } finally {
    vi.unstubAllGlobals();
  }
});
