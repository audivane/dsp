import { useState } from "react";
import type { ResponseWindow, UpsamplerResponse } from "../../api/types";
import { ResizeHandle } from "../../components/ResizeHandle";
import { Seg } from "../../components/Seg";
import { fmtInt, fmtRate, minus } from "../../lib/format";
import type { PersistentHeightState } from "../../lib/plot/plotHeight";
import { DEFAULT_MIN_SPAN_X_HZ, DEFAULT_MIN_SPAN_Y_DB, spliceWindow, steepnessText, type ViewLimits, type ViewRange } from "../../lib/plot/plotView";
import { isResampling, rateRatioText } from "../../lib/summary";
import { fmtHzStat, responsePlotTop } from "../../lib/upsampling/upsamplerPlot";
import { Hint } from "../../components/Hint";
import { cssVar } from "../../theme";
import { ZoomPlot, type BoxAxis, type DragMode, type PlotGeom } from "../plot/ZoomPlot";

function fmtNyquistKhz(hz: number): string {
  const k = hz / 1000;
  return `${Number(k.toFixed(2))} kHz`;
}

/** The band edge: the source Nyquist, or the output's when downsampling. */
function bandEdge(r: UpsamplerResponse): number {
  return Math.min(r.source_rate, r.output_rate) / 2;
}

function drawNyquistMarker(ctx: CanvasRenderingContext2D, g: PlotGeom, nyqIn: number) {
  const x = Math.round(g.xOf(nyqIn)) + 0.5;
  if (x < g.left || x > g.left + g.w) return;
  ctx.save();
  ctx.strokeStyle = cssVar("--warn");
  ctx.lineWidth = 1.25;
  ctx.setLineDash([5, 4]);
  ctx.beginPath();
  ctx.moveTo(x, g.top);
  ctx.lineTo(x, g.top + g.h);
  ctx.stroke();
  ctx.restore();
}

function drawTransitionBand(ctx: CanvasRenderingContext2D, g: PlotGeom, r: UpsamplerResponse) {
  if (!isResampling(r.rate_ratio) || !(r.minus_0_1_db_hz > 0) || !(r.stopband_start_hz > r.minus_0_1_db_hz)) return;
  const x0 = Math.max(g.left, g.xOf(r.minus_0_1_db_hz));
  const x1 = Math.min(g.left + g.w, g.xOf(r.stopband_start_hz));
  if (x1 <= x0) return;
  ctx.fillStyle = cssVar("--accent-soft");
  ctx.fillRect(x0, g.top, Math.max(2, x1 - x0), g.h);
}

function drawCrossingDots(ctx: CanvasRenderingContext2D, g: PlotGeom, r: UpsamplerResponse, selected: number | null) {
  ctx.save();
  r.crossings.forEach((c, i) => {
    const x = g.xOf(c.freq_hz);
    const y = g.yOf(c.level_db);
    if (x < g.left - 4 || x > g.left + g.w + 4 || y < g.top - 4 || y > g.top + g.h + 4) return;
    ctx.fillStyle = i === selected ? cssVar("--warn") : cssVar("--fg");
    ctx.globalAlpha = i === selected ? 1 : 0.6;
    ctx.beginPath();
    ctx.arc(x, y, i === selected ? 3.5 : 2.25, 0, Math.PI * 2);
    ctx.fill();
  });
  ctx.restore();
}

function drawChip(ctx: CanvasRenderingContext2D, text: string, x: number, y: number, color: string) {
  ctx.font = "500 11px " + cssVar("--font");
  const tw = ctx.measureText(text).width;
  ctx.fillStyle = cssVar("--graph-bg");
  ctx.globalAlpha = 0.88;
  ctx.fillRect(x - 4, y - 8, tw + 8, 17);
  ctx.globalAlpha = 1;
  ctx.fillStyle = color;
  ctx.textAlign = "left";
  ctx.textBaseline = "middle";
  ctx.fillText(text, x, y);
}

export function transitionFrame(r: UpsamplerResponse): { home: ViewRange; limits: ViewLimits } {
  const nyqIn = bandEdge(r);
  const nyqOut = responsePlotTop(r);
  return {
    home: { x0: 0.73 * nyqIn, x1: Math.min(nyqOut, 1.18 * nyqIn), y0: -150, y1: 3 },
    limits: { x0: 0, x1: nyqOut, y0: -220, y1: 20, minSpanX: DEFAULT_MIN_SPAN_X_HZ, minSpanY: DEFAULT_MIN_SPAN_Y_DB },
  };
}

/** The plot tools: drag mode, box axes and reset (and, in the slot, where the touch zoom buttons go). */
export function PlotTools({
  mode, boxAxis, canReset, onReset, setMode, setBoxAxis, zoomSlot,
}: {
  mode: DragMode;
  boxAxis: BoxAxis;
  canReset: boolean;
  onReset: () => void;
  setMode: (mode: DragMode) => void;
  setBoxAxis: (axis: BoxAxis) => void;
  zoomSlot?: (el: HTMLElement | null) => void;
}) {
  const reset = (
    <button type="button" className="btn small" disabled={!canReset} onClick={onReset} title="Reset both plots (or double-click a plot)">
      Reset
    </button>
  );
  return (
    <div
      className="plot-tools"
      title="Drag: zoom to a box (Shift swaps X / X+Y). Ctrl, Alt or middle-drag: pan. Wheel: zoom across (Shift: up and down). Double-click: reset."
    >
      <Seg<DragMode>
        label="Drag mode"
        value={mode}
        onChange={setMode}
        options={[
          ["box", "Zoom", "Drag a box to zoom"],
          ["pan", "Pan", "Drag to move the view"],
        ]}
      />
      <Seg<BoxAxis>
        label="Box zoom axes"
        value={boxAxis}
        onChange={setBoxAxis}
        options={[
          ["x", "X", "Box zoom changes the horizontal axis only"],
          ["xy", "X+Y", "Box zoom changes both axes"],
        ]}
      />
      {zoomSlot ? (
        // The touch zoom buttons and Reset wrap together.
        <span className="zoom-tools-group">
          <span ref={zoomSlot} className="zoom-tools-slot" />
          {reset}
        </span>
      ) : (
        reset
      )}
    </div>
  );
}

/** The transition plot's subtitle: the rates and ratio. */
export function TransitionSub({ r }: { r: UpsamplerResponse }) {
  return (
    <span className="ups-plot-sub">
      {!isResampling(r.rate_ratio)
        ? `Upsampling is off (1:1 bypass at ${fmtRate(r.source_rate)})`
        : `${fmtRate(r.source_rate)} → ${fmtRate(r.output_rate)} (${rateRatioText(r.rate_ratio)})`}
    </span>
  );
}

export interface TransitionCanvasProps {
  r: UpsamplerResponse;
  window: ResponseWindow | null;
  frame: ReturnType<typeof transitionFrame>;
  view: ViewRange;
  height: number | null;
  mode: DragMode;
  boxAxis: BoxAxis;
  selected: number | null;
  onView: (v: ViewRange) => void;
}

/** The transition plot itself. */
export function TransitionCanvas({ r, window, frame, view: transView, height, mode, boxAxis, selected, onView }: TransitionCanvasProps) {
  const steep = steepnessText(r.crossings);
  const transData = spliceWindow(r.freqs_hz, r.magnitude_db, window);
  const hzDigits = r.crossings.length > 1 && r.crossings[r.crossings.length - 1].freq_hz - r.crossings[0].freq_hz < 200 ? 3 : 1;
  const edge = bandEdge(r);
  return (
    <ZoomPlot
      ariaLabel={`Upsampler response around the source Nyquist, ${fmtInt(transView.x0)} to ${fmtInt(transView.x1)} Hz`}
      style={height !== null ? { height } : undefined}
      scale="lin"
      view={transView}
      home={frame.home}
      limits={frame.limits}
      onView={onView}
      freqs={transData.freqs}
      mags={transData.mags}
      mode={mode}
      boxAxis={boxAxis}
      lineWidth={2.25}
      decorate={(ctx, g) => {
        drawTransitionBand(ctx, g, r);
        drawNyquistMarker(ctx, g, edge);
        drawCrossingDots(ctx, g, r, selected);
      }}
      annotate={(ctx, g) => {
        const nyq = edge;
        const nx = g.xOf(nyq);
        if (nx >= g.left && nx <= g.left + g.w) {
          ctx.save();
          ctx.font = "600 11px " + cssVar("--mono");
          ctx.fillStyle = cssVar("--warn");
          const right = nx > g.left + g.w - 110;
          ctx.textAlign = right ? "right" : "left";
          ctx.textBaseline = "bottom";
          ctx.fillText(`${fmtNyquistKhz(nyq)} Nyquist`, nx + (right ? -6 : 6), g.top - 4);
          ctx.restore();
        }
        ctx.save();
        drawChip(ctx, isResampling(r.rate_ratio) ? `Flat to ${fmtHzStat(r.minus_0_1_db_hz, hzDigits)} Hz (−0.1 dB)` : "Flat 1:1 (upsampling off)", g.left + 10, g.top + 13, cssVar("--accent"));
        if (steep) drawChip(ctx, steep, g.left + 10, g.top + 33, cssVar("--fg"));
        ctx.restore();
      }}
    />
  );
}

const CROSSINGS_TIP = "First frequency where the measured response falls to each level, refined to under 0.001 Hz. Click one to zoom to it.";

/** The threshold crossings, each a button that zooms to it. Folded behind a count when `fold`. */
export function Crossings({ r, selected, onCrossing, fold }: { r: UpsamplerResponse; selected: number | null; onCrossing: (i: number) => void; fold?: boolean }) {
  const [all, setAll] = useState(false);
  const keyLevels = [-0.1, -1, -3, -6, -60, -100];
  const compact = !fold && r.crossings.length > keyLevels.length && r.crossings.some(c => keyLevels.includes(c.level_db));
  if (r.crossings.length === 0) return null;
  const list = (
    <div className="crossings-list">
      {r.crossings.map((c, i) => compact && !all && selected !== i && !keyLevels.includes(c.level_db) ? null : (
        <button
          key={c.level_db}
          type="button"
          className="crossing"
          aria-pressed={selected === i}
          title={`Zoom to the ${minus(String(c.level_db))} dB crossing`}
          onClick={() => onCrossing(i)}
        >
          <span className="lvl">{minus(String(c.level_db))}</span>
          <span className="hz">{fmtHzStat(c.freq_hz, 1)}</span>
        </button>
      ))}
    </div>
  );
  if (fold) {
    return (
      <details className="ups-fold crossings-fold" aria-label="Threshold crossings">
        <summary>
          <Hint className="crossings-title" text={CROSSINGS_TIP}>
            Crossings
          </Hint>
          <span className="ups-fold-count">{r.crossings.length}</span>
        </summary>
        {list}
      </details>
    );
  }
  return (
    <div className="crossings" aria-label="Threshold crossings">
      <Hint className="crossings-title" text={CROSSINGS_TIP}>
        Crossings
      </Hint>
      {list}
      {compact && <button type="button" className="link-btn" aria-expanded={all} onClick={() => setAll(!all)}>{all ? "Less" : "All"}</button>}
    </div>
  );
}

/** The plot height grip. */
export function PlotGrip({ label, height }: { label: string; height: PersistentHeightState }) {
  return (
    <ResizeHandle
      className="ups-card-handle"
      label={label}
      value={height.height}
      min={height.minHeight}
      max={height.maxHeight}
      onChange={height.setHeight}
      onCommit={height.commitHeight}
      onStep={height.stepHeight}
      onReset={height.resetHeight}
    />
  );
}

export interface UpsBadge {
  live: boolean;
  label: string;
  title: string;
}

/** Whether the shown measurement plays now, is a preview, or is stale. */
export function PlotBadge({ badge }: { badge: UpsBadge }) {
  return (
    <span className={"ups-badge" + (badge.live ? " live" : "")} title={badge.title}>
      {badge.label}
    </span>
  );
}

interface TransitionProps {
  r: UpsamplerResponse;
  window: ResponseWindow | null;
  frame: ReturnType<typeof transitionFrame>;
  view: ViewRange;
  height: PersistentHeightState;
  mode: DragMode;
  boxAxis: BoxAxis;
  badge: UpsBadge;
  selected: number | null;
  canReset: boolean;
  onView: (v: ViewRange) => void;
  onCrossing: (i: number) => void;
  onReset: () => void;
  setMode: (mode: DragMode) => void;
  setBoxAxis: (axis: BoxAxis) => void;
}

/** The transition plot card of the wide layout. */
export function UpsamplingTransitionPlot({
  r, window, frame, view, height, mode, boxAxis, badge,
  selected, canReset, onView, onCrossing, onReset, setMode, setBoxAxis,
}: TransitionProps) {
  return (
    <div className="ups-plot-card resizable">
      <div className="ups-plot-head">
        <span className="ups-plot-title">Nyquist transition</span>
        <PlotBadge badge={badge} />
        <TransitionSub r={r} />
        <div className="spacer" />
        <PlotTools mode={mode} boxAxis={boxAxis} canReset={canReset} onReset={onReset} setMode={setMode} setBoxAxis={setBoxAxis} />
      </div>
      <TransitionCanvas r={r} window={window} frame={frame} view={view} height={height.height} mode={mode} boxAxis={boxAxis} selected={selected} onView={onView} />
      <Crossings r={r} selected={selected} onCrossing={onCrossing} />
      <PlotGrip label="Resize Nyquist transition plot height" height={height} />
    </div>
  );
}
