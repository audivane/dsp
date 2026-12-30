import type { UpsamplerResponse } from "../../api/types";
import { fmtInt } from "../../lib/format";
import { fmtAmplitude, fmtSampleOffset, rangeMinMax, type Envelope } from "../../lib/plot/impulsePlot";
import type { PersistentHeightState } from "../../lib/plot/plotHeight";
import type { ViewLimits, ViewRange } from "../../lib/plot/plotView";
import { cssVar } from "../../theme";
import { ZoomPlot, type BoxAxis, type DragMode, type PlotGeom } from "../plot/ZoomPlot";
import { PlotGrip } from "./UpsamplingTransitionPlot";

/** The impulse, one min/max per pixel column once samples are closer than a pixel. */
function drawImpulseTrace(ctx: CanvasRenderingContext2D, g: PlotGeom, imp: readonly number[], peak: number, env: Envelope) {
  const n = imp.length;
  if (n === 0) return;
  const v = g.view;
  const yOf = (a: number) => Math.max(g.top - 2000, Math.min(g.top + g.h + 2000, g.yOf(a)));
  const spp = (v.x1 - v.x0) / Math.max(1, g.w);
  ctx.beginPath();
  if (n === 1) {
    const x = g.xOf(-peak);
    ctx.moveTo(x, yOf(0));
    ctx.lineTo(x, yOf(imp[0]));
    ctx.stroke();
    return;
  }
  if (spp <= 1) {
    const i0 = Math.max(0, Math.floor(v.x0 + peak) - 1);
    const i1 = Math.min(n - 1, Math.ceil(v.x1 + peak) + 1);
    for (let i = i0; i <= i1; i++) {
      const x = g.xOf(i - peak);
      if (i === i0) ctx.moveTo(x, yOf(imp[i]));
      else ctx.lineTo(x, yOf(imp[i]));
    }
    ctx.stroke();
    // Far enough apart to tell the samples: mark each one.
    if (spp < 1 / 8) {
      for (let i = i0; i <= i1; i++) {
        ctx.beginPath();
        ctx.arc(g.xOf(i - peak), yOf(imp[i]), 2.25, 0, Math.PI * 2);
        ctx.fill();
      }
    }
    return;
  }
  let started = false;
  for (let c = 0; c <= g.w; c++) {
    const a = v.x0 + peak + c * spp;
    const mm = rangeMinMax(env, a, a + spp);
    if (!mm) continue;
    const x = g.left + c + 0.5;
    if (!started) {
      ctx.moveTo(x, yOf(mm.max));
      started = true;
    } else {
      ctx.lineTo(x, yOf(mm.max));
    }
    ctx.lineTo(x, yOf(mm.min));
  }
  if (started) ctx.stroke();
}

function drawPeakMarker(ctx: CanvasRenderingContext2D, g: PlotGeom) {
  const x = Math.round(g.xOf(0)) + 0.5;
  if (x < g.left || x > g.left + g.w) return;
  ctx.save();
  ctx.strokeStyle = cssVar("--warn");
  ctx.lineWidth = 1;
  ctx.setLineDash([3, 3]);
  ctx.beginPath();
  ctx.moveTo(x, g.top);
  ctx.lineTo(x, g.top + g.h);
  ctx.stroke();
  ctx.restore();
}

/** The impulse plot's subtitle: the phase and length. */
export function ImpulseSub({ r }: { r: UpsamplerResponse }) {
  return (
    <span className="ups-plot-sub">
      {r.phase === "linear" ? "symmetric linear phase" : r.phase === "intermediate" ? "intermediate phase" : "causal minimum phase"} / {fmtInt(r.impulse.length)} samples
    </span>
  );
}

export interface ImpulseCanvasProps {
  r: UpsamplerResponse;
  envelope: Envelope | null;
  frame: { home: ViewRange; limits: ViewLimits };
  view: ViewRange;
  height: number | null;
  mode: DragMode;
  boxAxis: BoxAxis;
  onView: (v: ViewRange) => void;
}

/** The impulse plot itself. */
export function ImpulseCanvas({ r, envelope, frame, view: impView, height, mode, boxAxis, onView }: ImpulseCanvasProps) {
  return (
    <ZoomPlot
      ariaLabel={`Measured upsampler impulse response, ${fmtSampleOffset(Math.round(impView.x0))} to ${fmtSampleOffset(Math.round(impView.x1))} samples from the peak`}
      style={height !== null ? { height } : undefined}
      scale="lin"
      view={impView}
      home={frame.home}
      limits={frame.limits}
      onView={onView}
      freqs={[]}
      mags={[]}
      mode={mode}
      boxAxis={boxAxis}
      lineWidth={1.75}
      xMinStep={1}
      xTick={(v, step) => fmtSampleOffset(v, step)}
      decorate={drawPeakMarker}
      drawCurve={(ctx, g) => envelope && drawImpulseTrace(ctx, g, r.impulse, r.impulse_peak, envelope)}
      readout={(x, g) => {
        const n = r.impulse.length;
        const i = Math.max(0, Math.min(n - 1, Math.round(x + r.impulse_peak)));
        const off = i - r.impulse_peak;
        const a = n > 0 ? r.impulse[i] : null;
        return { x: off, y: a, text: `${fmtSampleOffset(off)} samples   ${a === null ? "-" : fmtAmplitude(a, g.view.y1 - g.view.y0)}` };
      }}
    />
  );
}

interface ImpulseProps extends Omit<ImpulseCanvasProps, "height"> {
  height: PersistentHeightState;
}

/** The impulse plot card of the wide layout. */
export function UpsamplingImpulsePlot({ height, ...canvas }: ImpulseProps) {
  return (
    <div className="ups-plot-card resizable">
      <div className="ups-plot-head">
        <span className="ups-plot-title">Impulse response</span>
        <ImpulseSub r={canvas.r} />
      </div>
      <ImpulseCanvas {...canvas} height={height.height} />
      <PlotGrip label="Resize Impulse response plot height" height={height} />
    </div>
  );
}
