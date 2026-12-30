import { fmtDb } from "../../lib/format";
import { canvasScale } from "../../lib/plot/canvasScale";
import { spectrumCurvePoints, spectrumDbToY, traceMonotone } from "../../lib/plot/spectrum";
import { cssVar } from "../../theme";
import { COLUMNS, fractionAt, HISTORY_RANGE, ROWS_PER_SECOND, ROWS, type SpectrumHistory } from "./history";
import type { VisualizerPrefs } from "./preferences";

// Read layout only on resize or a scale change, never between FFT reports.
function measure(canvas: HTMLCanvasElement) {
  const w = canvas.clientWidth;
  const h = canvas.clientHeight;
  if (w <= 0 || h <= 0) return null;
  const scale = canvasScale();
  const width = Math.round(w * scale);
  const height = Math.round(h * scale);
  if (canvas.width !== width) canvas.width = width;
  if (canvas.height !== height) canvas.height = height;
  const ctx = canvas.getContext("2d")!;
  return { ctx, w, h, scale };
}

function prepare(screen: ReturnType<typeof measure>) {
  if (!screen) return null;
  const { ctx, w, h, scale } = screen;
  ctx.setTransform(scale, 0, 0, scale, 0, 0);
  ctx.clearRect(0, 0, w, h);
  ctx.font = "11px " + cssVar("--mono");
  ctx.fillStyle = cssVar("--muted");
  ctx.textBaseline = "middle";
  return screen;
}

/** Reuse the small raster and its backing pixels, even on a Retina display. */
function raster(w: number, h: number) {
  const canvas = document.createElement("canvas");
  canvas.width = w;
  canvas.height = h;
  const ctx = canvas.getContext("2d")!;
  const image = ctx.createImageData(w, h);
  const colors = new Uint32Array(image.data.buffer);
  let lastValues: ArrayLike<number> | undefined;
  let lastSource: object | undefined;
  let lastPalette: Uint32Array | undefined;
  let lastRows = 0;
  return (values: ArrayLike<number>, palette: Uint32Array, source: object = values, rows = h) => {
    // Resize, freeze and overlay changes can redraw the same report.
    if (values === lastValues && source === lastSource && palette === lastPalette && rows === lastRows) return canvas;
    lastValues = values;
    lastSource = source;
    lastPalette = palette;
    lastRows = rows;
    for (let i = 0; i < w * rows; i++) colors[i] = palette[values[i]];
    ctx.putImageData(image, 0, 0, 0, 0, w, rows);
    return canvas;
  };
}

function colorScale() {
  const canvas = document.createElement("canvas");
  canvas.width = 256;
  canvas.height = 1;
  const ctx = canvas.getContext("2d")!;
  const gradient = ctx.createLinearGradient(0, 0, 256, 0);
  gradient.addColorStop(0, cssVar("--graph-bg"));
  gradient.addColorStop(0.6, cssVar("--accent"));
  gradient.addColorStop(0.85, cssVar("--ch-r"));
  gradient.addColorStop(1, cssVar("--warn"));
  ctx.fillStyle = gradient;
  ctx.fillRect(0, 0, 256, 1);
  const palette = new Uint32Array(ctx.getImageData(0, 0, 256, 1).data.buffer);
  palette[0] = 0;
  return palette;
}

export function createPlots(graph: HTMLCanvasElement, scope: HTMLCanvasElement) {
  const waterfall = raster(COLUMNS, ROWS);
  const density = raster(32, 32);
  let palette = colorScale();
  const ranges = new Map<number, Uint32Array>();
  function waterfallPalette(range: number) {
    let colors = ranges.get(range);
    if (!colors) {
      colors = palette.map((_, i) => palette[Math.max(0, Math.round(255 - (255 - i) * HISTORY_RANGE / range))]);
      ranges.set(range, colors);
    }
    return colors;
  }

  let graphBox = measure(graph);
  let scopeBox = measure(scope);
  function resize() {
    graphBox = measure(graph);
    scopeBox = measure(scope);
  }

  function spectrum(history: SpectrumHistory, { tap, peakHold, range, seconds }: VisualizerPrefs) {
    const screen = prepare(graphBox);
    if (!screen || screen.w <= 58 || screen.h < 112) return;
    const { ctx, w, h } = screen;
    const s = history.frame?.spectrum;
    const left = 39;
    const right = w - 19;
    const top = 14;
    const bottom = seconds ? Math.round(h * 0.65) : h - 28;
    const now = bottom + 32;
    const x = (hz: number) => left + fractionAt(hz) * (right - left);
    const y = (db: number) => spectrumDbToY(db, top, bottom - top, -range);
    ctx.strokeStyle = cssVar("--grid");
    ctx.textAlign = "right";
    ctx.beginPath();
    for (let db = 0; db >= -range; db -= range / 6) {
      ctx.fillText(fmtDb(db, 0), left - 7, y(db));
      ctx.moveTo(left, y(db));
      ctx.lineTo(right, y(db));
    }
    if (seconds) {
      ctx.fillText("Now", left - 7, now + 6);
      ctx.fillText(`−${seconds}s`, left - 7, h - 12);
    }
    ctx.textAlign = "center";
    const ticks = w < 440 ? [20, 100, 500, 2000, 20000] : [20, 50, 100, 200, 500, 1000, 2000, 5000, 10000, 20000];
    for (const hz of [20, 30, 50, 70, 100, 200, 300, 500, 700, 1000, 2000, 3000, 5000, 7000, 10000, 20000]) {
      if (ticks.includes(hz)) ctx.fillText(hz === 20 ? "20 Hz" : hz >= 1000 ? hz / 1000 + "k" : String(hz), x(hz), bottom + 15);
      ctx.moveTo(x(hz), top);
      ctx.lineTo(x(hz), bottom);
    }
    ctx.stroke();
    if (!s) {
      ctx.fillText("Waiting for audio", (left + right) / 2, (top + bottom) / 2);
      return;
    }
    const primary = tap === "pre" ? history.pre : history.post;
    if (seconds) {
      const rows = seconds * ROWS_PER_SECOND;
      ctx.drawImage(waterfall(primary.pixels, waterfallPalette(range), history.frame!, rows), 0, 0, COLUMNS, rows,
        left, now, right - left, h - now - 6);
    }
    ctx.save();
    ctx.globalAlpha = history.peakAlpha;
    ctx.beginPath();
    ctx.rect(left, top, right - left, bottom - top);
    ctx.clip();
    const trace = (bins: ArrayLike<number>, color: string, fill = false) => {
      const { xs, ys } = spectrumCurvePoints(bins, s.f_min_hz, s.bins_per_octave, x, y, right);
      if (xs.length < 2) return;
      ctx.beginPath();
      traceMonotone(ctx, xs, ys);
      ctx.strokeStyle = color;
      ctx.lineWidth = fill ? 2 : 1.3;
      ctx.stroke();
      if (!fill) return;
      ctx.lineTo(xs[xs.length - 1], bottom);
      ctx.lineTo(xs[0], bottom);
      const gradient = ctx.createLinearGradient(0, top, 0, bottom);
      gradient.addColorStop(0, color);
      gradient.addColorStop(1, cssVar("--accent-soft"));
      ctx.fillStyle = gradient;
      ctx.globalAlpha = 0.52 * history.peakAlpha;
      ctx.fill();
      ctx.globalAlpha = history.peakAlpha;
    };
    trace(primary.bins, cssVar(tap === "pre" ? "--ch-r" : "--accent"), true);
    if (tap === "both") trace(history.pre.bins, cssVar("--ch-r"));
    if (peakHold) {
      ctx.setLineDash([4, 4]);
      trace(primary.peaks, cssVar("--muted"));
    }
    ctx.restore();
  }

  function stereo(history: SpectrumHistory) {
    const screen = prepare(scopeBox);
    if (!screen) return;
    const { ctx, w, h } = screen;
    const size = Math.min(w, h);
    const r = size / 2;
    const data = history.frame?.spectrum.stereo?.density;
    ctx.save();
    ctx.translate(w / 2, h / 2);
    ctx.strokeStyle = cssVar("--grid-strong");
    ctx.beginPath();
    for (const radius of [r * 0.46, r * 0.92]) {
      ctx.moveTo(radius, 0);
      ctx.arc(0, 0, radius, 0, Math.PI * 2);
    }
    for (let i = 0; i < 4; i++) {
      ctx.moveTo(-r * 0.92, 0);
      ctx.lineTo(r * 0.92, 0);
      ctx.rotate(Math.PI / 4);
    }
    ctx.stroke();
    ctx.restore();
    if (data?.length === 1024) ctx.drawImage(density(data, palette), (w - size) / 2, (h - size) / 2, size, size);
    ctx.textAlign = "center";
    ctx.fillText("L", w / 2 - 0.78 * r, h / 2 - 0.78 * r);
    ctx.fillText("R", w / 2 + 0.78 * r, h / 2 - 0.78 * r);
  }
  return { spectrum, stereo, resize, recolor: () => { palette = colorScale(); ranges.clear(); } };
}
