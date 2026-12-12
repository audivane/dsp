import type { ResponseWindow, UpsamplerResponse } from "../../api/types";
import { ResizeHandle } from "../../components/ResizeHandle";
import { Seg } from "../../components/Seg";
import { fmtInt, fmtRate, minus } from "../../lib/format";
import type { PersistentHeightState } from "../../lib/plot/plotHeight";
import { DEFAULT_MIN_SPAN_X_HZ, DEFAULT_MIN_SPAN_Y_DB, spliceWindow, steepnessText, type ViewLimits, type ViewRange } from "../../lib/plot/plotView";
import { isResampling, rateRatioText } from "../../lib/summary";
import { fmtHzStat, responsePlotTop } from "../../lib/upsampling/upsamplerPlot";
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

interface TransitionProps {
  r: UpsamplerResponse;
  window: ResponseWindow | null;
  frame: ReturnType<typeof transitionFrame>;
  view: ViewRange;
  height: PersistentHeightState;
  mode: DragMode;
  boxAxis: BoxAxis;
  badge: { live: boolean; label: string; title: string };
  selected: number | null;
  canReset: boolean;
  onView: (v: ViewRange) => void;
  onCrossing: (i: number) => void;
  onReset: () => void;
  setMode: (mode: DragMode) => void;
  setBoxAxis: (axis: BoxAxis) => void;
}

export function UpsamplingTransitionPlot({
  r, window, frame, view: transView, height: transHeight, mode, boxAxis, badge,
  selected, canReset, onView, onCrossing, onReset, setMode, setBoxAxis,
}: TransitionProps) {
  const ratioOff = !isResampling(r.rate_ratio);
  const steep = steepnessText(r.crossings);
  const transData = spliceWindow(r.freqs_hz, r.magnitude_db, window);
  const hzDigits = r.crossings.length > 1 && r.crossings[r.crossings.length - 1].freq_hz - r.crossings[0].freq_hz < 200 ? 3 : 1;
  const edge = bandEdge(r);
  return (
    <div className="ups-plot-card resizable">
      <div className="ups-plot-head">
        <span className="ups-plot-title">Nyquist transition</span>
        <span className={"ups-badge" + (badge.live ? " live" : "")} title={badge.title}>
        {badge.label}
      </span>
      <span className="ups-plot-sub">
          {ratioOff
            ? `Upsampling is off (1:1 bypass at ${fmtRate(r.source_rate)})`
            : `${fmtRate(r.source_rate)} → ${fmtRate(r.output_rate)} (${rateRatioText(r.rate_ratio)})`}
        </span>
        <div className="spacer" />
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
          <button type="button" className="btn small" disabled={!canReset} onClick={onReset} title="Reset both plots (or double-click a plot)">
            Reset
          </button>
        </div>
      </div>
      <ZoomPlot
        ariaLabel={`Upsampler response around the source Nyquist, ${fmtInt(transView.x0)} to ${fmtInt(transView.x1)} Hz`}
        style={transHeight.height !== null ? { height: transHeight.height } : undefined}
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
      {r.crossings.length > 0 && (
        <div className="crossings" aria-label="Threshold crossings">
          <span className="crossings-title" title="First frequency where the measured response falls to each level, refined to under 0.001 Hz. Click one to zoom to it.">
            Crossings
          </span>
          <div className="crossings-list">
            {r.crossings.map((c, i) => (
              <button
                key={c.level_db}
                type="button"
                className="crossing"
                aria-pressed={selected === i}
                title={`Zoom to the ${minus(String(c.level_db))} dB crossing`}
                onClick={() => onCrossing(i)}
              >
                <span className="lvl">{minus(String(c.level_db))}</span>
                <span className="hz">{fmtHzStat(c.freq_hz, 3)}</span>
              </button>
            ))}
          </div>
        </div>
      )}
      <ResizeHandle
        className="ups-card-handle"
        label="Resize Nyquist transition plot height"
        value={transHeight.height}
        min={transHeight.minHeight}
        max={transHeight.maxHeight}
        onChange={transHeight.setHeight}
        onCommit={transHeight.commitHeight}
        onStep={transHeight.stepHeight}
        onReset={transHeight.resetHeight}
      />
    </div>
  );
}
