// A response plot with box zoom, wheel zoom, pan, double-click reset and a
// crosshair readout. The view range is controlled by the parent so other
// controls (the crossings list) can zoom it and so it can fetch denser data.
// Over an axis gutter the wheel zooms that axis alone and a drag pans it;
// clicking an axis end (its top/bottom or left/right limit) types a limit.
//
// Touch in the compact and medium layouts follows lib/touch/plotPointer.ts:
// the page scrolls over the plot, a tap or a held press shows the readout,
// and zoom in, zoom out and reset buttons replace the drags. They sit in the
// plot's corner, or in a `ZoomToolsSlot` (lib/touch/zoomTools.ts) the caller
// provides. Mouse, pen, wheel and keyboard keep the behaviour above at every
// width.

import { useContext, useEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";
import {
  axisFrac,
  axisValue,
  boxZoom,
  clampView,
  decimalsFor,
  fmtDbPrecise,
  fmtHzPrecise,
  interpAt,
  linearTicks,
  logTicks,
  panBy,
  sameView,
  zoomAt,
  type ViewLimits,
  type ViewRange,
  type XScale,
} from "../../lib/plot/plotView";
import { cssVar, useSkin } from "../../theme";
import { canvasScale, onCanvasScaleChange } from "../../lib/plot/canvasScale";
import { liveFrameDue } from "../../lib/plot/frameCap";
import { useLayoutClass } from "../../lib/layoutClass";
import { usesTouchRules } from "../../lib/touch/sliderPointer";
import { useCoarsePointer, ZoomToolsSlot } from "../../lib/touch/zoomTools";
import { PLOT_HOLD_MS, PlotTouch, canZoomStep, tapReadout, zoomStep, type StepDir } from "../../lib/touch/plotPointer";

export type DragMode = "box" | "pan";
export type BoxAxis = "x" | "xy";

export interface PlotGeom {
  left: number;
  top: number;
  w: number;
  h: number;
  view: ViewRange;
  xOf: (f: number) => number;
  yOf: (db: number) => number;
}

export interface ZoomPlotProps {
  ariaLabel: string;
  className?: string;
  scale: XScale;
  view: ViewRange;
  home: ViewRange;
  limits: ViewLimits;
  onView: (v: ViewRange) => void;
  freqs: readonly number[];
  mags: readonly number[];
  mode: DragMode;
  boxAxis: BoxAxis;
  /** Extra drawing under the curve (markers, bands), clipped to the plot. */
  decorate?: (ctx: CanvasRenderingContext2D, g: PlotGeom) => void;
  /** Extra drawing over the curve, not clipped (labels, chips). */
  annotate?: (ctx: CanvasRenderingContext2D, g: PlotGeom) => void;
  /** Replaces the default line through (freqs, mags), e.g. a min/max trace. */
  drawCurve?: (ctx: CanvasRenderingContext2D, g: PlotGeom) => void;
  /** Hover readout at data x: the point to mark and its label (default: Hz and dB). */
  readout?: (x: number, g: PlotGeom) => { x: number; y: number | null; text: string };
  /** Asked after each draw: true draws again on the next animation frame (an animated trace). */
  animating?: () => boolean;
  /** X tick label for `v` with ticks `step` apart (default: Hz). */
  xTick?: (v: number, step: number) => string;
  /** Y ticks for the view (default: linear, about one per 38 px). */
  yTicks?: (y0: number, y1: number, target: number) => { ticks: number[]; step: number };
  /** Y tick label for `v` with ticks `step` apart (default: the value). */
  yTick?: (v: number, step: number) => string;
  /** A y limit as typed text (default: dB), and its parser (default: `parseLimit`), e.g. for a % axis. */
  yLimitText?: (v: number) => string;
  parseY?: (text: string) => number | null;
  /** Smallest gap between x ticks (linear scale), e.g. 1 for whole samples. */
  xMinStep?: number;
  lineWidth?: number;
  pad?: { l: number; r: number; t: number; b: number };
  style?: React.CSSProperties;
  /** Overlays inside the plot's box (e.g. a stats inset), positioned by the caller. */
  children?: React.ReactNode;
}

type End = "x0" | "x1" | "y0" | "y1";
type Zone = "plot" | "x" | "y" | null;

/** A typed axis limit: "−160", "20k", "1.5 kHz" (unicode minus and a k suffix allowed). */
export function parseLimit(text: string): number | null {
  const m = text
    .trim()
    .replace(/[−–]/g, "-")
    .replace(/\s*(hz|db|dbr|dbfs)$/i, "")
    .match(/^([-+]?\d*\.?\d+(?:e[-+]?\d+)?)\s*(k)?$/i);
  if (!m) return null;
  const v = Number(m[1]) * (m[2] ? 1000 : 1);
  return Number.isFinite(v) ? v : null;
}

/** The view with one end set to `v` (null: not a valid range). */
export function withLimit(view: ViewRange, end: End, v: number, scale: XScale): ViewRange | null {
  const next = { ...view, [end]: v };
  if (next.x1 <= next.x0 || next.y1 <= next.y0) return null;
  if (scale === "log" && next.x0 <= 0) return null;
  return next;
}

interface Drag {
  kind: DragMode;
  axis: BoxAxis;
  x0: number;
  y0: number;
  x1: number;
  y1: number;
  start: ViewRange;
  pointer: number;
  /** A gutter drag pans this axis only. */
  lock?: "x" | "y";
  zone: Zone;
}

const DEFAULT_PAD = { l: 64, r: 14, t: 22, b: 26 };

export function ZoomPlot(props: ZoomPlotProps) {
  const canvasRef = useRef<HTMLCanvasElement>(null);
  const propsRef = useRef(props);
  propsRef.current = props;
  const hover = useRef<{ x: number; y: number } | null>(null);
  const drag = useRef<Drag | null>(null);
  const size = useRef({ w: 0, h: 0 });
  const raf = useRef(0);
  const skin = useSkin();
  const layout = useLayoutClass();
  const layoutRef = useRef(layout);
  layoutRef.current = layout;
  // Zoom buttons for a touch screen in the compact and medium layouts.
  const coarse = useCoarsePointer();
  const touchTools = layout !== "wide" && coarse;
  const toolsSlot = useContext(ZoomToolsSlot);
  const touch = useRef(new PlotTouch());
  const holdTimer = useRef(0);
  // The last press was a touch under the touch rules (its dblclick does not reset).
  const lastTouch = useRef(false);
  const [editing, setEditing] = useState<{ end: End; text: string; x: number; y: number } | null>(null);
  // The edit still open (the blur after Enter or Escape unmounts the input must not apply it again).
  const editingRef = useRef(editing);
  editingRef.current = editing;

  const geom = (): PlotGeom => {
    const p = propsRef.current;
    const pad = p.pad ?? DEFAULT_PAD;
    const w = Math.max(0, size.current.w - pad.l - pad.r);
    const h = Math.max(0, size.current.h - pad.t - pad.b);
    const v = p.view;
    return {
      left: pad.l,
      top: pad.t,
      w,
      h,
      view: v,
      xOf: (f) => pad.l + axisFrac(f, v.x0, v.x1, p.scale) * w,
      yOf: (db) => pad.t + (1 - (db - v.y0) / Math.max(1e-300, v.y1 - v.y0)) * h,
    };
  };

  /** Where a point is: the plot, an axis gutter, or neither. */
  const zoneOf = (pt: { x: number; y: number }): Zone => {
    const g = geom();
    const inX = pt.x >= g.left - 6 && pt.x <= g.left + g.w + 6;
    const inY = pt.y >= g.top - 8 && pt.y <= g.top + g.h + 8;
    if (pt.x >= g.left && pt.x <= g.left + g.w && pt.y >= g.top && pt.y <= g.top + g.h) return "plot";
    if (pt.x < g.left && inY) return "y";
    if (pt.y > g.top + g.h && inX) return "x";
    return null;
  };
  /** The axis end a gutter point is on (its limit's label), if any. */
  const endOf = (pt: { x: number; y: number }, zone: Zone): End | null => {
    const g = geom();
    if (zone === "y") return pt.y <= g.top + 12 ? "y1" : pt.y >= g.top + g.h - 12 ? "y0" : null;
    if (zone === "x") return pt.x <= g.left + 36 ? "x0" : pt.x >= g.left + g.w - 36 ? "x1" : null;
    return null;
  };
  const endText = (end: End): string => {
    const p = propsRef.current;
    const v = p.view[end];
    if (end === "x0" || end === "x1") return p.xTick ? p.xTick(v, Math.abs(p.view.x1 - p.view.x0) / 5) : fmtHzPrecise(v, Math.abs(p.view.x1 - p.view.x0));
    return p.yLimitText ? p.yLimitText(v) : fmtDbPrecise(v, p.view.y1 - p.view.y0);
  };
  /** Where an end's chip sits (its anchor), in canvas pixels. */
  const endAt = (end: End): { x: number; y: number } => {
    const g = geom();
    if (end === "y1") return { x: g.left - 6, y: g.top };
    if (end === "y0") return { x: g.left - 6, y: g.top + g.h };
    if (end === "x0") return { x: g.left, y: g.top + g.h + 13 };
    return { x: g.left + g.w, y: g.top + g.h + 13 };
  };

  const render = () => {
    const cv = canvasRef.current;
    const ctx = cv?.getContext("2d");
    if (!cv || !ctx) return;
    const p = propsRef.current;
    const { w: W, h: H } = size.current;
    ctx.clearRect(0, 0, W, H);
    const g = geom();
    if (g.w <= 0 || g.h <= 0) return;
    const v = p.view;
    const mono = cssVar("--mono");
    const muted = cssVar("--muted");
    const grid = cssVar("--grid");
    const gridS = cssVar("--grid-strong");
    const accent = cssVar("--accent");
    const fg = cssVar("--fg");
    const gbg = cssVar("--graph-bg");
    ctx.font = "11px " + mono;
    ctx.textBaseline = "middle";
    ctx.lineWidth = 1;

    // Y grid + labels.
    const yTarget = Math.max(3, Math.round(g.h / 38));
    const yt = p.yTicks ? p.yTicks(v.y0, v.y1, yTarget) : linearTicks(v.y0, v.y1, yTarget);
    const yd = decimalsFor(yt.step);
    for (const d of yt.ticks) {
      const y = Math.round(g.yOf(d)) + 0.5;
      ctx.strokeStyle = Math.abs(d) < yt.step * 1e-6 ? gridS : grid;
      ctx.beginPath();
      ctx.moveTo(g.left, y);
      ctx.lineTo(g.left + g.w, y);
      ctx.stroke();
      ctx.fillStyle = muted;
      ctx.textAlign = "right";
      ctx.fillText(p.yTick ? p.yTick(d, yt.step) : fmtTick(d, yd), g.left - 6, y);
    }

    // X grid + labels.
    const spanX = v.x1 - v.x0;
    const xTarget = Math.max(3, Math.round(g.w / 90));
    const xs =
      p.scale === "log"
        ? logTicks(v.x0, v.x1)
        : linearTicks(v.x0, v.x1, p.xMinStep ? Math.max(1, Math.min(xTarget, Math.floor(spanX / p.xMinStep))) : xTarget).ticks;
    const xStep = xs.length > 1 ? xs[1] - xs[0] : spanX;
    let lastLabelX = -Infinity;
    for (const f of xs) {
      const x = Math.round(g.xOf(f)) + 0.5;
      if (x < g.left - 0.5 || x > g.left + g.w + 0.5) continue;
      ctx.strokeStyle = grid;
      ctx.beginPath();
      ctx.moveTo(x, g.top);
      ctx.lineTo(x, g.top + g.h);
      ctx.stroke();
      const label = p.xTick
        ? p.xTick(f, xStep)
        : p.scale === "log" && spanX > 4 * v.x0
          ? fmtLogTick(f)
          : fmtHzPrecise(f, xStep * 200 >= 2000 ? spanX : xStep * 200);
      const tw = ctx.measureText(label).width;
      if (x - tw / 2 - lastLabelX >= 8 && x + tw / 2 <= size.current.w - 2) {
        ctx.fillStyle = muted;
        ctx.textAlign = "center";
        ctx.fillText(label, x, g.top + g.h + 13);
        lastLabelX = x + tw / 2;
      }
    }

    ctx.save();
    ctx.beginPath();
    ctx.rect(g.left, g.top, g.w, g.h);
    ctx.clip();
    p.decorate?.(ctx, g);

    // Curve.
    const n = Math.min(p.freqs.length, p.mags.length);
    if (p.drawCurve) {
      ctx.strokeStyle = accent;
      ctx.fillStyle = accent;
      ctx.lineWidth = p.lineWidth ?? 2;
      ctx.lineJoin = "round";
      p.drawCurve(ctx, g);
    } else if (n >= 2) {
      ctx.strokeStyle = accent;
      ctx.lineWidth = p.lineWidth ?? 2;
      ctx.lineJoin = "round";
      ctx.beginPath();
      let started = false;
      for (let i = 0; i < n; i++) {
        const f = p.freqs[i];
        if (p.scale === "log" && f <= 0) continue;
        // Skip points far outside the view (keep one neighbour each side).
        const next = p.freqs[i + 1];
        const prev = p.freqs[i - 1];
        if (next !== undefined && next < v.x0) continue;
        if (prev !== undefined && prev > v.x1) break;
        const x = g.xOf(f);
        const y = Math.max(g.top - 2000, Math.min(g.top + g.h + 2000, g.yOf(p.mags[i])));
        if (!started) {
          ctx.moveTo(x, y);
          started = true;
        } else {
          ctx.lineTo(x, y);
        }
      }
      if (started) ctx.stroke();
    }

    // Box being dragged.
    const d = drag.current;
    if (d && d.kind === "box") {
      const bx0 = Math.min(d.x0, d.x1);
      const bx1 = Math.max(d.x0, d.x1);
      const by0 = d.axis === "xy" ? Math.min(d.y0, d.y1) : g.top;
      const by1 = d.axis === "xy" ? Math.max(d.y0, d.y1) : g.top + g.h;
      ctx.fillStyle = cssVar("--accent-soft");
      ctx.fillRect(bx0, by0, bx1 - bx0, by1 - by0);
      ctx.strokeStyle = accent;
      ctx.lineWidth = 1;
      ctx.setLineDash([4, 3]);
      ctx.strokeRect(bx0 + 0.5, by0 + 0.5, bx1 - bx0 - 1, by1 - by0 - 1);
      ctx.setLineDash([]);
    }
    ctx.restore();

    p.annotate?.(ctx, g);

    // Crosshair readout at the curve value under the cursor.
    const hv = hover.current;
    if (hv && !d && hv.x >= g.left && hv.x <= g.left + g.w && hv.y >= g.top && hv.y <= g.top + g.h) {
      const f = axisValue((hv.x - g.left) / g.w, v.x0, v.x1, p.scale);
      let db: number | null;
      let text: string;
      let mx = hv.x;
      if (p.readout) {
        const ro = p.readout(f, g);
        db = ro.y;
        text = ro.text;
        mx = g.xOf(ro.x);
      } else {
        db = interpAt(p.freqs, p.mags, f);
        const spanHz = p.scale === "log" ? Math.max(1e-9, f * (Math.pow(v.x1 / v.x0, 1 / 200) - 1) * 200) : spanX;
        text = `${fmtHzPrecise(f, spanHz)} Hz   ${db === null ? "-" : fmtDbPrecise(db, v.y1 - v.y0) + " dB"}`;
      }
      ctx.save();
      ctx.strokeStyle = fg;
      ctx.globalAlpha = 0.35;
      ctx.lineWidth = 1;
      ctx.beginPath();
      ctx.moveTo(Math.round(mx) + 0.5, g.top);
      ctx.lineTo(Math.round(mx) + 0.5, g.top + g.h);
      if (db !== null) {
        const y = Math.round(g.yOf(db)) + 0.5;
        if (y >= g.top && y <= g.top + g.h) {
          ctx.moveTo(g.left, y);
          ctx.lineTo(g.left + g.w, y);
        }
      }
      ctx.stroke();
      ctx.globalAlpha = 1;
      if (db !== null) {
        const y = g.yOf(db);
        if (y >= g.top && y <= g.top + g.h) {
          ctx.fillStyle = accent;
          ctx.beginPath();
          ctx.arc(mx, y, 3, 0, Math.PI * 2);
          ctx.fill();
        }
      }
      ctx.font = "500 11.5px " + mono;
      const tw = ctx.measureText(text).width;
      const bx0 = Math.min(g.left + g.w - tw - 12, Math.max(g.left + 4, hv.x + 10));
      // Narrow: a readout wider than the plot starts at the canvas's left edge.
      const bx = layoutRef.current === "wide" ? bx0 : Math.max(2, bx0);
      const by = Math.max(g.top + 4, Math.min(g.top + g.h - 22, hv.y - 26));
      ctx.fillStyle = gbg;
      ctx.globalAlpha = 0.92;
      ctx.fillRect(bx, by, tw + 10, 19);
      ctx.globalAlpha = 1;
      ctx.strokeStyle = cssVar("--line");
      ctx.strokeRect(bx + 0.5, by + 0.5, tw + 9, 18);
      ctx.fillStyle = fg;
      ctx.textAlign = "left";
      ctx.textBaseline = "middle";
      ctx.fillText(text, bx + 5, by + 10);
      ctx.restore();
    }

    // Over an axis end: its limit, to click and type.
    if (hv && !d) {
      const end = endOf(hv, zoneOf(hv));
      if (end) {
        const at = endAt(end);
        const text = endText(end);
        ctx.save();
        ctx.font = "500 11px " + mono;
        const tw = ctx.measureText(text).width;
        const bw = tw + 10;
        const bx = end === "x0" ? at.x - 4 : end === "x1" ? at.x - bw + 4 : Math.max(1, at.x - bw);
        const by = Math.max(1, Math.min(H - 19, at.y - 9));
        ctx.fillStyle = gbg;
        ctx.fillRect(bx, by, bw, 18);
        ctx.strokeStyle = accent;
        ctx.strokeRect(bx + 0.5, by + 0.5, bw - 1, 17);
        ctx.fillStyle = fg;
        ctx.textAlign = "left";
        ctx.textBaseline = "middle";
        ctx.fillText(text, bx + 5, by + 9.5);
        ctx.restore();
      }
    }
  };

  // A prop change or input paints on the next frame; the plot's own
  // animation (`animating`) runs at the live rate.
  const frameState = useRef({ paintedAt: -Infinity, changed: false });
  const schedule = (changed = true) => {
    if (changed) frameState.current.changed = true;
    if (raf.current) return;
    const frame = (now: number) => {
      const fs = frameState.current;
      if (!fs.changed && !liveFrameDue(now, fs.paintedAt)) {
        raf.current = requestAnimationFrame(frame);
        return;
      }
      raf.current = 0;
      fs.changed = false;
      fs.paintedAt = now;
      render();
      if (propsRef.current.animating?.()) schedule(false);
    };
    raf.current = requestAnimationFrame(frame);
  };

  // Redraw on every prop change.
  useEffect(() => {
    schedule();
  });

  useEffect(() => {
    const cv = canvasRef.current;
    if (!cv) return;
    const ctx = cv.getContext("2d");
    if (!ctx) return;
    const resize = () => {
      const r = cv.getBoundingClientRect();
      const d = canvasScale();
      size.current = { w: r.width, h: r.height };
      cv.width = Math.max(1, Math.round(r.width * d));
      cv.height = Math.max(1, Math.round(r.height * d));
      ctx.setTransform(d, 0, 0, d, 0, 0);
      render();
    };
    const ro = new ResizeObserver(resize);
    ro.observe(cv);
    const offScale = onCanvasScaleChange(resize);
    resize();

    const local = (e: { clientX: number; clientY: number }) => {
      const r = cv.getBoundingClientRect();
      return { x: e.clientX - r.left, y: e.clientY - r.top };
    };
    const fracs = (pt: { x: number; y: number }) => {
      const g = geom();
      return { fx: (pt.x - g.left) / Math.max(1, g.w), fy: 1 - (pt.y - g.top) / Math.max(1, g.h) };
    };
    const onWheel = (e: WheelEvent) => {
      const p = propsRef.current;
      e.preventDefault();
      const delta = e.deltaY !== 0 ? e.deltaY : e.deltaX;
      if (delta === 0) return;
      // Proportional to the delta, so a trackpad's many small deltas zoom
      // as finely as they come and a wheel notch (about 100) by about 14 %.
      const unit = e.deltaMode === 1 ? 33 : e.deltaMode === 2 ? 300 : 1;
      const factor = Math.exp(Math.max(-1, Math.min(1, delta * unit * 0.0015)));
      const pt = local(e);
      const zone = zoneOf(pt);
      const { fx, fy } = fracs(pt);
      const axis = zone === "y" ? "y" : zone === "x" ? "x" : e.shiftKey ? "y" : "x";
      p.onView(zoomAt(p.view, factor, clamp01(fx), clamp01(fy), axis, p.limits, p.scale));
    };
    const touchRules = (e: PointerEvent) => usesTouchRules(e.pointerType, layoutRef.current);
    const stopHold = () => {
      window.clearTimeout(holdTimer.current);
      holdTimer.current = 0;
    };
    const onDown = (e: PointerEvent) => {
      const p = propsRef.current;
      lastTouch.current = touchRules(e);
      if (lastTouch.current) {
        // No capture and no preventDefault: the page may scroll.
        if (!touch.current.press(e.pointerId, local(e))) return;
        stopHold();
        const id = e.pointerId;
        holdTimer.current = window.setTimeout(() => {
          holdTimer.current = 0;
          const at = touch.current.hold(id);
          if (at && zoneOf(at) === "plot") {
            hover.current = at;
            schedule();
          }
        }, PLOT_HOLD_MS);
        return;
      }
      if (e.button !== 0 && e.button !== 1) return;
      const pt = local(e);
      const zone = zoneOf(pt);
      if (!zone) return;
      e.preventDefault();
      if (zone !== "plot") {
        // An axis gutter: pan that axis (a click on its end types a limit).
        drag.current = { kind: "pan", axis: "x", x0: pt.x, y0: pt.y, x1: pt.x, y1: pt.y, start: p.view, pointer: e.pointerId, lock: zone, zone };
        cv.setPointerCapture(e.pointerId);
        cv.style.cursor = "grabbing";
        return;
      }
      const pan = e.button === 1 || e.ctrlKey || e.metaKey || e.altKey ? p.mode !== "pan" : p.mode === "pan";
      const axis: BoxAxis = e.shiftKey ? (p.boxAxis === "x" ? "xy" : "x") : p.boxAxis;
      drag.current = { kind: pan ? "pan" : "box", axis, x0: pt.x, y0: pt.y, x1: pt.x, y1: pt.y, start: p.view, pointer: e.pointerId, zone };
      cv.setPointerCapture(e.pointerId);
      cv.style.cursor = pan ? "grabbing" : "crosshair";
    };
    const onMove = (e: PointerEvent) => {
      const pt = local(e);
      if (touchRules(e)) {
        const at = touch.current.move(e.pointerId, pt);
        if (at) {
          hover.current = at;
          schedule();
        }
        return;
      }
      hover.current = pt;
      const d = drag.current;
      if (d && d.pointer === e.pointerId) {
        d.x1 = pt.x;
        d.y1 = pt.y;
        if (d.kind === "pan") {
          const p = propsRef.current;
          const g = geom();
          const dx = d.lock === "y" ? 0 : (pt.x - d.x0) / Math.max(1, g.w);
          const dy = d.lock === "x" ? 0 : -(pt.y - d.y0) / Math.max(1, g.h);
          p.onView(panBy(d.start, dx, dy, p.limits, p.scale));
        }
      } else {
        const z = zoneOf(pt);
        cv.style.cursor = endOf(pt, z) ? "text" : z === "y" ? "ns-resize" : z === "x" ? "ew-resize" : "";
      }
      schedule();
    };
    const onUp = (e: PointerEvent) => {
      if (touchRules(e)) {
        stopHold();
        const end = touch.current.release(e.pointerId);
        if (end?.kind === "tap") {
          const zone = zoneOf(end.at);
          const limit = endOf(end.at, zone);
          if (zone === "plot") {
            hover.current = tapReadout(hover.current, end.at);
          } else if (limit) {
            const at = endAt(limit);
            setEditing({ end: limit, text: endText(limit).replace(/[−–]/g, "-"), x: at.x, y: at.y });
          } else {
            hover.current = null;
          }
          schedule();
        }
        return;
      }
      const d = drag.current;
      if (!d || d.pointer !== e.pointerId) return;
      drag.current = null;
      cv.style.cursor = "";
      if (cv.hasPointerCapture(e.pointerId)) cv.releasePointerCapture(e.pointerId);
      if (d.lock && Math.abs(d.x1 - d.x0) < 3 && Math.abs(d.y1 - d.y0) < 3) {
        const end = endOf({ x: d.x0, y: d.y0 }, d.zone);
        if (end) {
          const at = endAt(end);
          setEditing({ end, text: endText(end).replace(/[−–]/g, "-"), x: at.x, y: at.y });
        }
        schedule();
        return;
      }
      if (d.kind === "box" && Math.abs(d.x1 - d.x0) >= 4 && (d.axis === "x" || Math.abs(d.y1 - d.y0) >= 4)) {
        const p = propsRef.current;
        const g = geom();
        const v = p.view;
        const fOf = (x: number) => axisValue(clamp01((x - g.left) / Math.max(1, g.w)), v.x0, v.x1, p.scale);
        const dbOf = (y: number) => v.y0 + clamp01(1 - (y - g.top) / Math.max(1, g.h)) * (v.y1 - v.y0);
        p.onView(boxZoom(v, { x0: fOf(d.x0), x1: fOf(d.x1), y0: dbOf(d.y0), y1: dbOf(d.y1) }, d.axis, p.limits, p.scale));
      }
      schedule();
    };
    const onCancel = (e: PointerEvent) => {
      if (!touchRules(e)) return onUp(e);
      // A scroll took the touch: a held readout stays where it was.
      stopHold();
      touch.current.cancel(e.pointerId);
    };
    const onLeave = (e: PointerEvent) => {
      // A touch's readout stays after the finger lifts.
      if (touchRules(e)) return;
      hover.current = null;
      schedule();
    };
    const onDbl = (e: MouseEvent) => {
      e.preventDefault();
      // A double tap is two readout taps, not a reset (the Reset button is).
      if (lastTouch.current) return;
      const p = propsRef.current;
      p.onView(p.home);
    };
    cv.addEventListener("wheel", onWheel, { passive: false });
    cv.addEventListener("pointerdown", onDown);
    cv.addEventListener("pointermove", onMove);
    cv.addEventListener("pointerup", onUp);
    cv.addEventListener("pointercancel", onCancel);
    cv.addEventListener("pointerleave", onLeave);
    cv.addEventListener("dblclick", onDbl);
    return () => {
      ro.disconnect();
      offScale();
      cancelAnimationFrame(raf.current);
      raf.current = 0;
      stopHold();
      cv.removeEventListener("wheel", onWheel);
      cv.removeEventListener("pointerdown", onDown);
      cv.removeEventListener("pointermove", onMove);
      cv.removeEventListener("pointerup", onUp);
      cv.removeEventListener("pointercancel", onCancel);
      cv.removeEventListener("pointerleave", onLeave);
      cv.removeEventListener("dblclick", onDbl);
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [skin]);

  const commit = (ed: NonNullable<typeof editing>) => {
    if (editingRef.current !== ed) return;
    editingRef.current = null;
    setEditing(null);
    const p = propsRef.current;
    const v = (ed.end === "y0" || ed.end === "y1") && p.parseY ? p.parseY(ed.text) : parseLimit(ed.text);
    if (v === null) return;
    const next = withLimit(p.view, ed.end, v, p.scale);
    if (next) p.onView(clampView(next, p.limits, p.scale));
  };
  const endLabel: Record<End, string> = { x0: "Left limit", x1: "Right limit", y0: "Bottom limit", y1: "Top limit" };

  const stepAxis = props.boxAxis;
  const step = (dir: StepDir) => {
    const p = propsRef.current;
    const g = geom();
    // Around a shown readout, else the middle of the view.
    const hv = hover.current;
    const fx = hv && g.w > 0 ? (hv.x - g.left) / g.w : 0.5;
    const fy = hv && g.h > 0 ? 1 - (hv.y - g.top) / g.h : 0.5;
    p.onView(zoomStep(p.view, dir, fx, fy, p.boxAxis, p.limits, p.scale));
  };
  const tools = touchTools && (
    <span className={"zoom-touch-tools" + (toolsSlot ? "" : " corner")} role="group" aria-label="Zoom">
      <button type="button" className="btn small zoom-step" aria-label="Zoom in" disabled={!canZoomStep(props.view, "in", stepAxis, props.limits, props.scale)} onClick={() => step("in")}>
        +
      </button>
      <button type="button" className="btn small zoom-step" aria-label="Zoom out" disabled={!canZoomStep(props.view, "out", stepAxis, props.limits, props.scale)} onClick={() => step("out")}>
        −
      </button>
      {!toolsSlot?.reset && (
        <button type="button" className="btn small" disabled={sameView(props.view, props.home)} onClick={() => props.onView(props.home)}>
          Reset
        </button>
      )}
    </span>
  );

  return (
    <div className={props.className ?? "ups-canvas-wrap"} style={props.style}>
      <canvas ref={canvasRef} role="img" aria-label={props.ariaLabel} className="zoom-canvas" />
      {props.children}
      {tools && (toolsSlot ? toolsSlot.el && createPortal(tools, toolsSlot.el) : tools)}
      {editing && (
        <input
          className="zoom-limit-input"
          aria-label={endLabel[editing.end]}
          autoFocus
          value={editing.text}
          style={{
            left: editing.end === "x1" ? undefined : editing.end === "x0" ? editing.x - 4 : 2,
            right: editing.end === "x1" ? Math.max(2, size.current.w - editing.x - 4) : undefined,
            top: Math.max(1, editing.y - 11),
            width: editing.end === "y0" || editing.end === "y1" ? Math.max(40, editing.x - 2) : 72,
          }}
          onFocus={(e) => e.currentTarget.select()}
          onChange={(e) => setEditing({ ...editing, text: e.target.value })}
          onKeyDown={(e) => {
            if (e.key === "Enter") commit(editing);
            else if (e.key === "Escape") {
              editingRef.current = null;
              setEditing(null);
            }
          }}
          onBlur={() => commit(editing)}
        />
      )}
    </div>
  );
}

const clamp01 = (v: number) => Math.max(0, Math.min(1, v));

function fmtTick(v: number, decimals: number): string {
  const s = (Math.abs(v) < 0.5 * Math.pow(10, -decimals) ? 0 : v).toFixed(decimals);
  return s.replace(/^-/, "−");
}

function fmtLogTick(f: number): string {
  if (f >= 1000) {
    const k = f / 1000;
    return `${Number(k.toFixed(1))}k`;
  }
  return String(Math.round(f));
}
