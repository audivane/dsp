import { useEffect, useLayoutEffect, useRef, useState, type MutableRefObject, type ReactNode } from "react";
import type { Band } from "../../api/types";
import { hasSection, sectionEnabled, sectionSet } from "../../lib/chain";
import { channelShapeDb, design, isGainless, isIdentity, magSq, sectionShapeDb } from "../../lib/eq/eqmath";
import { tiltStageDb, tiltStageOn } from "../../lib/eq/tilt";
import { clamp, fmtDb, fmtFreq, minus } from "../../lib/format";
import { store, useApp } from "../../store/store";
import { cssVar, useSkin } from "../../theme";
import { BAND_F_MAX, BAND_F_MIN, BandEditor, EDITOR_H, EDITOR_W, Q_MAX, Q_MIN } from "./BandEditor";
import { xPresetSpan } from "../../lib/plot/graphPrefs";
import { bandColor, hexA } from "./eqColors";
import { paintOverlays, useOverlayRedraw } from "../plot/OverlayLayer";
import { paintSpectrum, spectrumAnimating, useSpectrumLayer } from "../plot/SpectrumLayer";
import { wheelNotchPx } from "../../components/sliderWheel";
import { canvasScale, onCanvasScaleChange } from "../../lib/plot/canvasScale";
import { liveFrameDue } from "../../lib/plot/frameCap";
import { GraphPointer, handleReach, paintOrder, pickHandle, readoutPos } from "../../lib/touch/graphPointer";
import { usesTouchRules } from "../../lib/touch/sliderPointer";
import { useLayoutClass } from "../../lib/layoutClass";

export { paintOrder, pickHandle };

const DBR = 15;
const PL = 42;
/** Right gutter: holds the spectrum's dBFS scale, clear of the legend. */
const PR = 40;
const PT = 14;
const PB = 26;

/** Grid lines (1–9 per decade) and labels (1, 2, 5) over [lo, hi] Hz. */
export function eqGrid(lo: number, hi: number): { f: number; label: string | null }[] {
  const out: { f: number; label: string | null }[] = [];
  for (let e = Math.floor(Math.log10(lo)); Math.pow(10, e) <= hi; e++)
    for (let m = 1; m <= 9; m++) {
      const f = m * Math.pow(10, e);
      if (f < lo * 0.999 || f > hi * 1.001) continue;
      const label = m === 1 || m === 2 || m === 5 || f === lo || f === hi ? (f >= 1000 ? `${f / 1000}k` : String(f)) : null;
      out.push({ f, label });
    }
  return out;
}

interface Geo {
  w: number;
  h: number;
}
interface Span {
  lo: number;
  hi: number;
}
const xOf = (g: Geo, s: Span, f: number) => PL + (Math.log(f / s.lo) / Math.log(s.hi / s.lo)) * (g.w - PL - PR);
const fOf = (g: Geo, s: Span, x: number) => s.lo * Math.pow(s.hi / s.lo, (x - PL) / (g.w - PL - PR));
const yOf = (g: Geo, db: number) => PT + ((DBR - db) / (2 * DBR)) * (g.h - PT - PB);
const dbOf = (g: Geo, y: number) => DBR - ((y - PT) / (g.h - PT - PB)) * 2 * DBR;
const handleY = (g: Geo, b: Band) => (isGainless(b.kind) ? yOf(g, 0) : yOf(g, clamp(b.gain_db, -DBR, DBR)));

const overlayGeo = (g: Geo, s: Span) => ({ w: g.w, h: g.h, left: PL, right: PR, top: PT, bottom: PB, xOf: (f: number) => xOf(g, s, f), yOf: (db: number) => yOf(g, db) });
export type EqPlotGeometry = ReturnType<typeof overlayGeo>;

class GraphLayer {
  private cv: HTMLCanvasElement | null = null;

  paint(target: HTMLCanvasElement, fn: (ctx: CanvasRenderingContext2D) => void): void {
    this.cv ??= document.createElement("canvas");
    const cv = this.cv;
    if (cv.width !== target.width || cv.height !== target.height) {
      cv.width = target.width;
      cv.height = target.height;
    }
    const ctx = cv.getContext("2d")!;
    ctx.setTransform(1, 0, 0, 1, 0, 0);
    ctx.clearRect(0, 0, cv.width, cv.height);
    const t = target.getContext("2d")!.getTransform();
    ctx.setTransform(t);
    ctx.save();
    fn(ctx);
    ctx.restore();
  }

  drawOnto(ctx: CanvasRenderingContext2D): void {
    if (!this.cv) return;
    ctx.save();
    ctx.setTransform(1, 0, 0, 1, 0, 0);
    ctx.drawImage(this.cv, 0, 0);
    ctx.restore();
  }

  release(): void {
    if (!this.cv) return;
    // A zero-size canvas lets the webview drop the backing store now.
    this.cv.width = 0;
    this.cv.height = 0;
    this.cv = null;
  }
}

const roundF = (f: number) => (f < 100 ? Math.round(f * 10) / 10 : Math.round(f));
const roundG = (g: number) => Math.round(g * 10) / 10;
const roundQ = (q: number) => Math.round(q * 100) / 100;

export interface EqCurve {
  db: readonly number[];
  color: string;
  width: number;
  dash: number[];
  alpha: number;
}

export interface EqBandLimits {
  /** Hz (graph span narrows it further for drags and clicks). */
  freq: readonly [number, number];
  /** Max drag/key/double-click gain, dB (capped at graph ±15). */
  dragGain: number;
  /** Max typed gain in the editor, dB. */
  typedGain: number;
  q: readonly [number, number];
}

export const PEQ_LIMITS: EqBandLimits = { freq: [BAND_F_MIN, BAND_F_MAX], dragGain: DBR, typedGain: 30, q: [Q_MIN, Q_MAX] };

export interface EqPlotLive {
  /** When true, paint through cached layers with the spectrum sandwiched between. */
  enabled: () => boolean;
  spectrum: (ctx: CanvasRenderingContext2D, g: EqPlotGeometry) => void;
  overlays: (ctx: CanvasRenderingContext2D, g: EqPlotGeometry) => void;
  animating: () => boolean;
}

export interface EqPlotProps {
  bands: Band[];
  selected: number;
  editable: boolean;
  /** False shows a crosshair over an empty graph. */
  present?: boolean;
  /** Hz. */
  span: Span;
  /** Sample rate in Hz (shading starts at its Nyquist). */
  fs: number;
  dataRate?: number;
  limits: EqBandLimits;
  maxBands?: number;
  curves: (fs: number, freqs: readonly number[]) => EqCurve[];
  handlesActive: boolean;
  channelNote?: string;
  live?: EqPlotLive;
  /** Trigger a repaint (`layers = false` when only live layers moved). */
  kickRef?: MutableRefObject<(layers?: boolean) => void>;
  banner?: ReactNode;
  onSelect: (i: number) => void;
  onChange: (i: number, patch: Partial<Band>, mode: "drag" | "commit") => void;
  onAdd: (band: Partial<Band>) => void;
  onDelete: (i: number) => void;
  onDragStart?: () => void;
  onDragEnd: () => void;
  /** Default true; compact and medium layouts dock the editor under the graph. */
  floatingEditor?: boolean;
  /** Enable compact/medium touch gesture rules (`lib/touch/graphPointer.ts`). */
  touchRules?: boolean;
  /**
   * Identifies the list `bands` indexes into (device + channel). A drag stops
   * if it changes or the band count changes mid-drag, so moves never write to
   * another band.
   */
  dragScope?: string;
}

export function EqPlot(props: EqPlotProps) {
  const { bands, selected: sel, editable, limits } = props;
  const canvas = useRef<HTMLCanvasElement>(null);
  const geo = useRef<Geo>({ w: 0, h: 0 });
  const now = useRef(props);
  now.current = props;
  // Asks for one repaint; the frame loop only runs while there is something
  // new to draw (a prop change, a spectrum frame, its decay), then sleeps.
  // `layers` is false when only the spectrum moved: the grid and the curves
  // over it are drawn from their cached layers.
  const kick = useRef<(layers?: boolean) => void>(() => {});
  const gesture = useRef<GraphPointer | null>(null);
  const touchPress = useRef(false);
  const [readout, setReadout] = useState<{ x: number; y: number; text: string } | null>(null);
  const readoutEl = useRef<HTMLDivElement>(null);
  // Skip live repaints while scrolled off-screen or document is hidden.
  const shown = useRef(true);
  const wheelTimer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const [size, setSize] = useState<Geo>({ w: 0, h: 0 });
  const skin = useSkin();
  void skin;
  if (props.kickRef) props.kickRef.current = (layers?: boolean) => kick.current(layers);

  const clampF = (f: number) => {
    const p = now.current;
    return clamp(f, Math.max(p.span.lo, p.limits.freq[0]), Math.min(p.span.hi, p.limits.freq[1]));
  };
  const dragGain = () => Math.min(DBR, now.current.limits.dragGain);
  const atLimit = () => now.current.maxBands !== undefined && now.current.bands.length >= now.current.maxBands;

  useEffect(() => {
    const cv = canvas.current!;
    const ctx = cv.getContext("2d")!;
    let raf = 0;
    // Under the spectrum: the grid; over it: overlays, curves and handles.
    // Both only change with the bands, the overlays, the size or the skin, so
    // a spectrum frame draws two images instead of all of the graph.
    const layers = { under: new GraphLayer(), over: new GraphLayer(), dirty: true };
    let paintedAt = -Infinity;
    const draw = () => {
      const g = geo.current;
      const live = now.current.live;
      if (!live?.enabled()) {
        // Nothing moves on its own: paint straight, keep no layers.
        layers.under.release();
        layers.over.release();
        layers.dirty = true;
        ctx.clearRect(0, 0, g.w, g.h);
        paintUnder(ctx, g);
        paintOver(ctx, g);
        return;
      }
      if (layers.dirty) {
        layers.under.paint(cv, (c) => paintUnder(c, g));
        layers.over.paint(cv, (c) => paintOver(c, g));
        layers.dirty = false;
      }
      ctx.clearRect(0, 0, g.w, g.h);
      layers.under.drawOnto(ctx);
      live.spectrum(ctx, overlayGeo(g, now.current.span));
      layers.over.drawOnto(ctx);
    };
    const resize = () => {
      const r = cv.getBoundingClientRect();
      const d = canvasScale();
      geo.current = { w: r.width, h: r.height };
      cv.width = Math.max(1, Math.round(r.width * d));
      cv.height = Math.max(1, Math.round(r.height * d));
      ctx.setTransform(d, 0, 0, d, 0, 0);
      layers.dirty = true;
      draw();
      setSize((prev) => (prev.w === r.width && prev.h === r.height ? prev : { w: r.width, h: r.height }));
    };
    const ro = new ResizeObserver(resize);
    ro.observe(cv);
    const offScale = onCanvasScaleChange(resize);
    resize();
    const loop = (t: number) => {
      // The spectrum's own animation runs at the live rate; a change to
      // the graph (a drag, a key) paints on the next frame.
      if (!layers.dirty && !liveFrameDue(t, paintedAt)) {
        raf = requestAnimationFrame(loop);
        return;
      }
      paintedAt = t;
      draw();
      raf = shown.current && now.current.live?.animating() ? requestAnimationFrame(loop) : 0;
    };
    kick.current = (changed = true) => {
      if (changed) layers.dirty = true;
      // Off screen or in a hidden document only an edit is noted; the next
      // showing repaints it, with the latest live frame.
      if (!shown.current) return;
      if (!raf) raf = requestAnimationFrame(loop);
    };
    // Pause the live layers while the graph is scrolled out of view or the
    // document is hidden; resume with one repaint of everything.
    const setShown = (on: boolean) => {
      if (shown.current === on) return;
      shown.current = on;
      if (on) kick.current(true);
      else if (raf) {
        cancelAnimationFrame(raf);
        raf = 0;
      }
    };
    let inView = true;
    const sync = () => setShown(inView && document.visibilityState !== "hidden");
    const io =
      typeof IntersectionObserver === "undefined"
        ? null
        : new IntersectionObserver((entries) => {
            const e = entries[entries.length - 1];
            if (!e) return;
            inView = e.isIntersecting;
            sync();
          });
    io?.observe(cv);
    document.addEventListener("visibilitychange", sync);
    return () => {
      cancelAnimationFrame(raf);
      raf = 0;
      kick.current = () => {};
      io?.disconnect();
      document.removeEventListener("visibilitychange", sync);
      ro.disconnect();
      offScale();
      layers.under.release();
      layers.over.release();
    };
  }, []);
  useEffect(() => kick.current());

  function paintUnder(ctx: CanvasRenderingContext2D, g: Geo) {
    if (!g.w || !g.h) return;
    const { fs, span } = now.current;
    const muted = cssVar("--muted");
    const grid = cssVar("--grid");
    const gridS = cssVar("--grid-strong");
    const mono = cssVar("--mono");
    ctx.font = "11px " + mono;
    ctx.textBaseline = "middle";
    ctx.lineWidth = 1;
    const { lo, hi } = span;
    const nyq = fs / 2;
    for (const { f, label } of eqGrid(lo, hi)) {
      const x = Math.round(xOf(g, span, f)) + 0.5;
      ctx.strokeStyle = f === 100 || f === 1000 || f === 10000 ? gridS : grid;
      ctx.beginPath();
      ctx.moveTo(x, PT);
      ctx.lineTo(x, g.h - PB);
      ctx.stroke();
      if (label) {
        ctx.fillStyle = muted;
        ctx.textAlign = f === lo ? "left" : f === hi ? "right" : "center";
        ctx.fillText(label, x, g.h - PB / 2);
      }
    }
    // Above the output's Nyquist: shaded, no response.
    if (nyq < hi) {
      const nx = xOf(g, span, nyq);
      ctx.save();
      ctx.fillStyle = muted;
      ctx.globalAlpha = 0.1;
      ctx.fillRect(nx, PT, g.w - PR - nx, g.h - PT - PB);
      ctx.globalAlpha = 1;
      if (g.w - PR - nx >= 90) {
        ctx.textAlign = "center";
        ctx.fillText("above Nyquist", (nx + g.w - PR) / 2, PT + 12);
      }
      ctx.restore();
    }
    const plotH = g.h - PT - PB;
    const dbStep = plotH >= 780 ? 1 : plotH >= 360 ? 2.5 : 5;
    const steps = Math.round((2 * DBR) / dbStep);
    for (let k = 0; k <= steps; k++) {
      const d = Number((-DBR + k * dbStep).toFixed(2));
      const y = Math.round(yOf(g, d)) + 0.5;
      ctx.strokeStyle = d === 0 ? gridS : grid;
      ctx.beginPath();
      ctx.moveTo(PL, y);
      ctx.lineTo(g.w - PR, y);
      ctx.stroke();
      ctx.fillStyle = muted;
      ctx.textAlign = "right";
      ctx.fillText((d > 0 ? "+" : "") + minus(String(d)), PL - 8, y);
    }
  }

  function paintOver(ctx: CanvasRenderingContext2D, g: Geo) {
    if (!g.w || !g.h) return;
    const p = now.current;
    const { fs, span } = p;
    const fg = cssVar("--fg");
    const gbg = cssVar("--graph-bg");
    const font = cssVar("--font");
    const nyq = fs / 2;
    const nx = nyq < span.hi ? xOf(g, span, nyq) : g.w - PR;
    ctx.lineWidth = 1;
    p.live?.overlays(ctx, overlayGeo(g, span));

    const xs: number[] = [];
    const fsAt: number[] = [];
    for (let x = PL; x <= nx; x += 1.5) {
      xs.push(x);
      fsAt.push(fOf(g, span, x));
    }
    if (xs.length && xs[xs.length - 1] < nx - 0.01) {
      xs.push(nx);
      fsAt.push(Math.min(fOf(g, span, nx), nyq * 0.9999));
    }
    const curves = p.curves(fs, fsAt);
    if (!curves.length && !p.bands.length) return;
    const ks = p.bands.map((b) => design(b, fs));
    const fillAlpha = p.handlesActive ? 1 : 0.35;

    const y0 = yOf(g, 0);
    p.bands.forEach((b, i) => {
      if (!b.enabled || isIdentity(ks[i])) return;
      ctx.save();
      ctx.globalAlpha = fillAlpha;
      ctx.beginPath();
      ctx.moveTo(PL, y0);
      for (let j = 0; j < xs.length; j++) {
        const db = 10 * Math.log10(magSq(ks[i], fsAt[j], fs));
        ctx.lineTo(xs[j], clamp(yOf(g, db), PT, g.h - PB));
      }
      ctx.lineTo(xs[xs.length - 1], y0);
      ctx.closePath();
      ctx.fillStyle = hexA(bandColor(i), i === p.selected ? 0.22 : 0.045);
      ctx.fill();
      ctx.restore();
    });

    for (const c of curves) {
      ctx.save();
      ctx.globalAlpha = c.alpha;
      ctx.strokeStyle = c.color;
      ctx.lineWidth = c.width;
      ctx.setLineDash(c.dash);
      ctx.lineJoin = "round";
      ctx.beginPath();
      for (let j = 0; j < xs.length; j++) {
        const y = clamp(yOf(g, c.db[j]), PT - 4, g.h - PB + 4);
        if (j === 0) ctx.moveTo(xs[j], y);
        else ctx.lineTo(xs[j], y);
      }
      ctx.stroke();
      ctx.restore();
    }

    for (const i of paintOrder(p.bands.length, p.selected)) {
      const b = p.bands[i];
      const x = xOf(g, span, clampF(b.freq_hz));
      const y = handleY(g, b);
      const col = bandColor(i);
      const selected = i === p.selected;
      ctx.save();
      ctx.globalAlpha = p.handlesActive ? 1 : 0.45;
      if (selected) {
        ctx.beginPath();
        ctx.arc(x, y, 13, 0, 7);
        ctx.fillStyle = hexA(col, 0.22);
        ctx.fill();
      }
      ctx.beginPath();
      ctx.arc(x, y, selected ? 9 : 8, 0, 7);
      ctx.fillStyle = b.enabled ? col : gbg;
      ctx.fill();
      ctx.lineWidth = 2;
      ctx.strokeStyle = b.enabled ? (selected ? fg : col) : col;
      ctx.stroke();
      ctx.fillStyle = b.enabled ? "#0b1020" : col;
      ctx.font = "600 10px " + font;
      ctx.textAlign = "center";
      ctx.textBaseline = "middle";
      ctx.fillText(String(i + 1), x, y + 0.5);
      ctx.restore();
    }
  }

  function editorPos(g: Geo, b: Band): React.CSSProperties {
    const hx = xOf(g, props.span, clampF(b.freq_hz));
    const hy = handleY(g, b);
    const w = Math.min(EDITOR_W, g.w - 16);
    const left = clamp(hx - w / 2, 8, Math.max(8, g.w - w - 8));
    const below = hy + 20;
    const above = hy - 20 - EDITOR_H;
    const top = hy < g.h / 2 ? (below + EDITOR_H <= g.h - PB ? below : above) : above >= PT ? above : below;
    return { left, top: clamp(top, 4, Math.max(4, g.h - EDITOR_H - 4)), width: w };
  }

  const local = (e: { clientX: number; clientY: number }) => {
    const r = canvas.current!.getBoundingClientRect();
    return { x: e.clientX - r.left, y: e.clientY - r.top };
  };
  const handlePts = () => {
    const p = now.current;
    return p.bands.map((b) => ({ x: xOf(geo.current, p.span, clampF(b.freq_hz)), y: handleY(geo.current, b) }));
  };
  const hit = (x: number, y: number, touch = false) => pickHandle(handlePts(), x, y, now.current.selected, handleReach(touch));
  const bandAt = (x: number, y: number): Partial<Band> => ({ freq_hz: roundF(clampF(fOf(geo.current, now.current.span, x))), gain_db: roundG(clamp(dbOf(geo.current, y), -dragGain(), dragGain())), q: 1 });
  const touchRulesFor = (pointerType: string) => !!now.current.touchRules && usesTouchRules(pointerType);
  gesture.current ??= new GraphPointer((x, y) => {
    const p = now.current;
    if (!p.editable || atLimit()) return;
    window.getSelection()?.removeAllRanges();
    // A long press takes no focus: a field still being typed in commits to
    // its own band now, not to the band about to be selected.
    const typing = document.activeElement;
    if (typing instanceof HTMLElement && typing !== canvas.current && typing.matches("input, select, textarea")) typing.blur();
    p.onAdd(bandAt(x, y));
  });
  /** What the held band's index meant when its drag began. */
  const dragFrom = useRef<{ scope: string | undefined; count: number } | null>(null);

  const onPointerDown = (e: React.PointerEvent<HTMLCanvasElement>) => {
    const touch = touchRulesFor(e.pointerType);
    touchPress.current = touch;
    if (!editable) return;
    const p = local(e);
    const res = gesture.current!.down({ pointerId: e.pointerId, touch, x: p.x, y: p.y }, handlePts(), now.current.selected, !atLimit());
    if (res.kind !== "drag") return;
    const i = res.band;
    e.preventDefault();
    // A selection left by an earlier double-click would follow the drag.
    window.getSelection()?.removeAllRanges();
    // A finger: focusing must not scroll the page under it.
    if (touch) canvas.current!.focus({ preventScroll: true });
    else canvas.current!.focus();
    props.onSelect(i);
    props.onDragStart?.();
    dragFrom.current = { scope: props.dragScope, count: props.bands.length };
    canvas.current!.setPointerCapture(e.pointerId);
  };
  const onPointerMove = (e: React.PointerEvent<HTMLCanvasElement>) => {
    const p = local(e);
    const cv = canvas.current!;
    const g = gesture.current!;
    const m = g.move({ pointerId: e.pointerId, touch: false, x: p.x, y: p.y });
    if (!g.dragging) {
      cv.style.cursor = editable && hit(p.x, p.y) >= 0 ? "grab" : !editable && props.present !== false ? "default" : "crosshair";
      return;
    }
    cv.style.cursor = "grabbing";
    if (m.kind !== "drag") return;
    // Another finger removed a band, cleared the list or switched the
    // channel or device: the index no longer names the band that was held.
    const from = dragFrom.current;
    if (from && (from.scope !== now.current.dragScope || from.count !== now.current.bands.length)) {
      if (g.end(e.pointerId)) {
        setReadout(null);
        now.current.onDragEnd();
      }
      return;
    }
    const b = now.current.bands[m.band];
    if (!b) return;
    const patch: Partial<Band> = { freq_hz: roundF(clampF(fOf(geo.current, props.span, m.x))) };
    if (!isGainless(b.kind)) patch.gain_db = roundG(clamp(dbOf(geo.current, m.y), -dragGain(), dragGain()));
    props.onChange(m.band, patch, "drag");
    if (g.claimsTouch) {
      const f = patch.freq_hz ?? b.freq_hz;
      setReadout({ x: p.x, y: p.y, text: `${fmtFreq(f)} Hz` + (isGainless(b.kind) ? "" : ` / ${fmtDb(patch.gain_db ?? b.gain_db)} dB`) });
    }
  };
  const endDrag = (e: React.PointerEvent<HTMLCanvasElement>) => {
    if (!gesture.current!.end(e.pointerId)) return;
    setReadout(null);
    now.current.onDragEnd();
  };
  const onDoubleClick = (e: React.MouseEvent<HTMLCanvasElement>) => {
    // A touch adds a band by a long press, never by a double tap.
    if (!editable || atLimit() || touchPress.current) return;
    const p = local(e);
    if (hit(p.x, p.y) >= 0) return;
    props.onAdd(bandAt(p.x, p.y));
  };

  // Touch: a finger that lands on a handle, or whose long press added a
  // band, must not scroll the page. Only a non-passive touch listener can
  // stop that; a finger anywhere else leaves the page to scroll.
  useEffect(() => {
    const cv = canvas.current!;
    const onStart = (e: TouchEvent) => {
      const p = now.current;
      if (!p.touchRules || !p.editable || e.touches.length !== 1 || !usesTouchRules("touch")) return;
      const pt = local(e.touches[0]);
      if (pickHandle(handlePts(), pt.x, pt.y, p.selected, handleReach(true)) >= 0) e.preventDefault();
    };
    const onMove = (e: TouchEvent) => {
      if (gesture.current?.claimsTouch && e.cancelable) e.preventDefault();
    };
    // Android opens a context menu (and iOS a callout) on a long press.
    const onMenu = (e: Event) => {
      if (now.current.touchRules && touchPress.current) e.preventDefault();
    };
    cv.addEventListener("touchstart", onStart, { passive: false });
    cv.addEventListener("touchmove", onMove, { passive: false });
    cv.addEventListener("contextmenu", onMenu);
    return () => {
      cv.removeEventListener("touchstart", onStart);
      cv.removeEventListener("touchmove", onMove);
      cv.removeEventListener("contextmenu", onMenu);
      // Removed mid-drag (a width class change remounts the page): close
      // the drag so its undo step and draft settle.
      if (gesture.current?.dragging) now.current.onDragEnd();
      gesture.current?.reset();
    };
  }, []);

  useLayoutEffect(() => {
    const el = readoutEl.current;
    if (!el || !readout) return;
    const at = readoutPos(readout, { w: el.offsetWidth, h: el.offsetHeight }, geo.current);
    el.style.left = `${at.left}px`;
    el.style.top = `${at.top}px`;
  }, [readout]);

  useEffect(() => {
    const cv = canvas.current!;
    const onWheel = (e: WheelEvent) => {
      const p = now.current;
      if (!p.editable) return;
      const pt = local(e);
      let i = hit(pt.x, pt.y);
      if (i < 0) i = p.selected;
      const b = p.bands[i];
      const dy = wheelNotchPx(e);
      if (!b || dy === 0) return;
      e.preventDefault();
      if (!wheelTimer.current) p.onDragStart?.();
      else clearTimeout(wheelTimer.current);
      wheelTimer.current = setTimeout(() => {
        wheelTimer.current = null;
        now.current.onDragEnd();
      }, 400);
      p.onSelect(i);
      p.onChange(i, { q: roundQ(clamp(b.q * (dy < 0 ? 1.08 : 1 / 1.08), p.limits.q[0], p.limits.q[1])) }, "drag");
    };
    cv.addEventListener("wheel", onWheel, { passive: false });
    return () => cv.removeEventListener("wheel", onWheel);
  }, []);

  const onKeyDown = (e: React.KeyboardEvent<HTMLCanvasElement>) => {
    const b = bands[sel];
    if (!b) return;
    const step = e.shiftKey ? 4 : 1;
    const [fMin, fMax] = limits.freq;
    const [qMin, qMax] = limits.q;
    const gMax = dragGain();
    let patch: Partial<Band> | null = null;
    if (e.key === "ArrowLeft") patch = { freq_hz: roundF(clamp(b.freq_hz / Math.pow(2, step / 24), fMin, fMax)) };
    else if (e.key === "ArrowRight") patch = { freq_hz: roundF(clamp(b.freq_hz * Math.pow(2, step / 24), fMin, fMax)) };
    else if (e.key === "ArrowUp" && !isGainless(b.kind)) patch = { gain_db: roundG(clamp(b.gain_db + 0.5 * step, -gMax, gMax)) };
    else if (e.key === "ArrowDown" && !isGainless(b.kind)) patch = { gain_db: roundG(clamp(b.gain_db - 0.5 * step, -gMax, gMax)) };
    else if (e.key === "PageUp") patch = { q: roundQ(clamp(b.q * 1.1, qMin, qMax)) };
    else if (e.key === "PageDown") patch = { q: roundQ(clamp(b.q / 1.1, qMin, qMax)) };
    else if (e.key === "Tab" && !e.shiftKey && sel < bands.length - 1) {
      e.preventDefault();
      props.onSelect(sel + 1);
      return;
    } else if (e.key === "Tab" && e.shiftKey && sel > 0) {
      e.preventDefault();
      props.onSelect(sel - 1);
      return;
    }
    if (patch && editable) {
      e.preventDefault();
      props.onChange(sel, patch, "commit");
    }
  };

  const selBand = bands[sel];
  const label = selBand
    ? `EQ frequency response. Band ${sel + 1}: ${fmtFreq(selBand.freq_hz)} Hz, ${fmtDb(selBand.gain_db)} dB, Q ${selBand.q.toFixed(2)}. Arrow keys move it, Page Up and Page Down change Q.`
    : editable && !atLimit()
      ? props.touchRules
        ? "EQ frequency response. Double-click, or touch and hold, to add a band."
        : "EQ frequency response. Double-click to add a band."
      : "EQ frequency response.";

  return (
    <>
      <canvas
        ref={canvas}
        tabIndex={0}
        role="img"
        aria-label={label}
        onPointerDown={onPointerDown}
        onPointerMove={onPointerMove}
        onPointerUp={endDrag}
        onPointerCancel={endDrag}
        onLostPointerCapture={endDrag}
        onDoubleClick={onDoubleClick}
        onMouseDown={(e) => e.detail > 1 && e.preventDefault()}
        onDragStart={(e) => e.preventDefault()}
        onKeyDown={onKeyDown}
        data-rate={props.dataRate ?? props.fs}
      />
      {readout && (
        <div ref={readoutEl} className="eq-drag-readout" aria-hidden="true">
          {readout.text}
        </div>
      )}
      {selBand && editable && size.w > 0 && props.floatingEditor !== false && (
        <BandEditor
          band={selBand}
          index={sel}
          channelNote={props.channelNote ?? ""}
          style={editorPos(size, selBand)}
          limits={limits}
          onChange={(patch) => props.onChange(sel, patch, "commit")}
          onDelete={() => props.onDelete(sel)}
          onClose={() => props.onSelect(-1)}
        />
      )}
      {props.banner}
    </>
  );
}

export function EqGraph() {
  const kick = useRef<(layers?: boolean) => void>(() => {});
  useOverlayRedraw();
  useSpectrumLayer(() => kick.current(false));
  // Subscribe to inputs read by the canvas painter so every change triggers a repaint.
  const eqDraft = useApp((s) => s.eqDraft);
  const eqCfg = useApp((s) => s.config?.chain.eq);
  useApp((s) => s.eqOff);
  const target = useApp((s) => s.eqTarget);
  useApp((s) => s.outputEqDrafts);
  useApp((s) => s.outputEq);
  useApp((s) => s.outputEqCap);
  const mode = useApp((s) => s.eqMode);
  const sel = useApp((s) => s.selectedBand);
  const dsp = useApp((s) => s.config?.dsp_enabled ?? true);
  const rate = useApp((s) => s.status?.graph_rate ?? 48000);
  const range = useApp((s) => s.eqRange);
  // Compact and medium dock the band editor under the graph (EqView.tsx).
  const wide = useLayoutClass() === "wide";
  void eqDraft;

  const st = store();
  const eq = st.eq();
  const eqOn = target === null ? !!eqCfg || !!eqDraft : !!eq;
  const editable = st.eqEditable();
  const edited = sectionSet(eq, mode);
  const fs = rate || 48000;
  const active = !!eq && dsp;
  const secActive = active && !!eq && hasSection(eq, mode) && sectionEnabled(eq, mode);

  const curves = (fsNow: number, freqs: readonly number[]): EqCurve[] => {
    if (!eq) return [];
    const accent = cssVar("--accent");
    const chL = cssVar("--ch-l");
    const chR = cssVar("--ch-r");
    const fg = cssVar("--fg");
    const muted = cssVar("--muted");
    const secOn = sectionEnabled(eq, mode);
    // Curves show the filter shape (global preamp is a flat offset, shown in the header).
    const lDb = channelShapeDb(eq, 0, fsNow, freqs);
    const rDb = channelShapeDb(eq, 1, fsNow, freqs);
    const same = lDb.every((v, j) => Math.abs(v - rDb[j]) < 1e-6);
    const curveAlpha = active ? 1 : 0.4;
    const out: EqCurve[] = same
      ? [{ db: lDb, color: accent, width: 2.5, dash: [], alpha: curveAlpha }]
      : [
          { db: lDb, color: chL, width: 2.25, dash: [], alpha: curveAlpha },
          { db: rDb, color: chR, width: 2.25, dash: [], alpha: curveAlpha },
        ];
    // The tilt on its own, thin and dotted, under the combined curve that includes it.
    if (tiltStageOn(eq)) out.push({ db: tiltStageDb(eq, fsNow, freqs), color: muted, width: 1.25, dash: [2, 3], alpha: active ? 0.8 : 0.35 });
    if (hasSection(eq, mode) && (mode !== "linked" || !same || !secOn)) {
      const secColor = mode === "left" ? chL : mode === "right" ? chR : same ? accent : fg;
      out.push({ db: sectionShapeDb(eq, mode, fsNow, freqs), color: secColor, width: 1.75, dash: [5, 4], alpha: active ? (secOn ? 0.85 : 0.45) : 0.3 });
    }
    return out;
  };

  return (
    <EqPlot
      bands={eq ? edited.bands : []}
      selected={sel}
      editable={!!eq && editable}
      present={!!eq}
      span={xPresetSpan(range, fs / 2)}
      fs={fs}
      dataRate={rate}
      limits={PEQ_LIMITS}
      curves={curves}
      handlesActive={secActive}
      channelNote={mode === "linked" ? "" : mode === "left" ? " / L" : " / R"}
      kickRef={kick}
      live={{ enabled: () => store().getState().spectrum.enabled, spectrum: paintSpectrum, overlays: paintOverlays, animating: spectrumAnimating }}
      banner={
        <>
          {!eqOn && <div className="off-banner">{target === null ? "EQ is off" : "No EQ on this device"}</div>}
          {eqOn && !dsp && <div className="off-banner">Bypass is on. The EQ is not applied.</div>}
        </>
      }
      onSelect={(i) => st.selectBand(i)}
      onChange={(i, patch, m) => st.updateBand(i, patch, m)}
      onAdd={(b) => st.addBand(b)}
      onDelete={(i) => st.deleteBand(i)}
      onDragStart={() => st.beginEqDrag()}
      onDragEnd={() => st.endEqDrag()}
      floatingEditor={wide}
      touchRules
      dragScope={`${target ?? ""}:${mode}`}
    />
  );
}
