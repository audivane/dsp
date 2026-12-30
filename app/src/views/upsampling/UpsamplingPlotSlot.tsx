// The Upsampling plots in the compact and medium layouts (plotSlot.ts): one
// card with a Transition / Impulse switch, the measurement badge, the plot
// tools with the touch zoom buttons beside them, and the chosen plot.

import { useState } from "react";
import type { ResponseWindow, UpsamplerResponse } from "../../api/types";
import { Seg } from "../../components/Seg";
import type { Envelope } from "../../lib/plot/impulsePlot";
import type { PersistentHeightState } from "../../lib/plot/plotHeight";
import type { ViewLimits, ViewRange } from "../../lib/plot/plotView";
import type { BoxAxis, DragMode } from "../plot/ZoomPlot";
import { ZoomToolsSlot } from "../../lib/touch/zoomTools";
import { ImpulseCanvas, ImpulseSub } from "./UpsamplingImpulsePlot";
import { Crossings, PlotBadge, PlotGrip, PlotTools, TransitionCanvas, TransitionSub, type transitionFrame, type UpsBadge } from "./UpsamplingTransitionPlot";
import type { PlotId } from "./plotSlot";

export interface PlotSlotProps {
  slot: PlotId;
  onSlot: (id: PlotId) => void;
  /** The compact layout: crossings fold behind their count. */
  compact: boolean;
  /** Show the height grip (not for touch). */
  grip: boolean;
  r: UpsamplerResponse;
  badge: UpsBadge;
  mode: DragMode;
  boxAxis: BoxAxis;
  setMode: (mode: DragMode) => void;
  setBoxAxis: (axis: BoxAxis) => void;
  canReset: boolean;
  onReset: () => void;
  trans: {
    window: ResponseWindow | null;
    frame: ReturnType<typeof transitionFrame>;
    view: ViewRange;
    height: PersistentHeightState;
    selected: number | null;
    onView: (v: ViewRange) => void;
    onCrossing: (i: number) => void;
  };
  imp: {
    envelope: Envelope | null;
    frame: { home: ViewRange; limits: ViewLimits };
    view: ViewRange;
    height: PersistentHeightState;
    onView: (v: ViewRange) => void;
  };
}

export function UpsamplingPlotSlot(p: PlotSlotProps) {
  // The element the shown plot puts its touch zoom buttons in.
  const [zoomEl, setZoomEl] = useState<HTMLElement | null>(null);
  const { r, trans, imp } = p;
  return (
    <div className={"ups-plot-card ups-plot-slot" + (p.grip ? " resizable" : "")}>
      <div className="ups-plot-head">
        <Seg<PlotId>
          className="ups-slot-seg"
          label="Plot"
          value={p.slot}
          onChange={p.onSlot}
          options={[
            ["trans", "Transition", "The response around the source Nyquist"],
            ["imp", "Impulse", "The measured impulse response"],
          ]}
        />
        <PlotBadge badge={p.badge} />
        {p.slot === "trans" ? <TransitionSub r={r} /> : <ImpulseSub r={r} />}
        <div className="spacer" />
        <PlotTools mode={p.mode} boxAxis={p.boxAxis} canReset={p.canReset} onReset={p.onReset} setMode={p.setMode} setBoxAxis={p.setBoxAxis} zoomSlot={setZoomEl} />
      </div>
      <ZoomToolsSlot.Provider value={{ el: zoomEl, reset: true }}>
        {p.slot === "trans" ? (
          <TransitionCanvas r={r} window={trans.window} frame={trans.frame} view={trans.view} height={trans.height.height} mode={p.mode} boxAxis={p.boxAxis} selected={trans.selected} onView={trans.onView} />
        ) : (
          <ImpulseCanvas r={r} envelope={imp.envelope} frame={imp.frame} view={imp.view} height={imp.height.height} mode={p.mode} boxAxis={p.boxAxis} onView={imp.onView} />
        )}
      </ZoomToolsSlot.Provider>
      {p.slot === "trans" && <Crossings r={r} selected={trans.selected} onCrossing={trans.onCrossing} fold={p.compact} />}
      {p.grip && <PlotGrip label={p.slot === "trans" ? "Resize Nyquist transition plot height" : "Resize Impulse response plot height"} height={p.slot === "trans" ? trans.height : imp.height} />}
    </div>
  );
}
