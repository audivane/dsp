// Touch rules for the zoomable plots (views/plot/ZoomPlot.tsx), kept apart
// from React so the gesture logic stays out of the components. In the
// compact and medium layouts a touch on a plot never zooms or pans it:
//
//   - The plot lets the page scroll vertically (`touch-action: pan-y`), so a
//     swipe that moves past the slop before the hold time is a scroll and
//     does nothing to the plot.
//   - A tap shows the readout at the tapped point; a tap on the same spot
//     hides it again. On an axis end it opens that limit for typing, as a
//     click does.
//   - A press held still shows the readout there, and a sideways drag after
//     it moves the readout (the page does not pan sideways, so the plot
//     keeps getting the moves).
//   - Zooming is by buttons (`zoomStep`), not by drags.
//
// Mouse, pen, wheel and keyboard keep the wide behaviour at every width
// (`usesTouchRules` in sliderPointer.ts decides per press).

import { clampView, zoomAt, type ViewLimits, type ViewRange, type XScale } from "../plot/plotView";
import { TOUCH_SLOP_PX } from "./sliderPointer";

/** How long a press stays still before it shows the readout, ms. */
export const PLOT_HOLD_MS = 350;
/** A second tap this close to the shown readout hides it, CSS px. */
const READOUT_TOGGLE_PX = 12;
/** One zoom button press scales the span by this. */
const ZOOM_STEP_FACTOR = 2;

export interface PlotPoint {
  x: number;
  y: number;
}

type Phase = "pending" | "held" | "scroll";

/** What a finished touch asks of the plot. */
export type PlotTouchEnd = { kind: "tap"; at: PlotPoint } | { kind: "held" } | null;

/** One touch on a plot at a time, from press to release or cancel. */
export class PlotTouch {
  private id: number | null = null;
  private at: PlotPoint = { x: 0, y: 0 };
  private phase: Phase = "pending";

  /** A touch is down on the plot. */
  get active(): boolean {
    return this.id !== null;
  }

  /** A press. A second finger while one is down is ignored (pinch is not handled). */
  press(pointerId: number, at: PlotPoint): boolean {
    if (this.id !== null) return false;
    this.id = pointerId;
    this.at = at;
    this.phase = "pending";
    return true;
  }

  /** The hold time passed: the readout point, if the press is still still. */
  hold(pointerId: number): PlotPoint | null {
    if (this.id !== pointerId || this.phase !== "pending") return null;
    this.phase = "held";
    return this.at;
  }

  /** A move: the readout point while held, else null (and a move past the slop makes it a scroll). */
  move(pointerId: number, at: PlotPoint): PlotPoint | null {
    if (this.id !== pointerId) return null;
    if (this.phase === "held") return at;
    if (this.phase === "pending" && Math.hypot(at.x - this.at.x, at.y - this.at.y) > TOUCH_SLOP_PX) this.phase = "scroll";
    return null;
  }

  /** The finger lifted: a tap at the press point, the end of a hold, or nothing (a scroll). */
  release(pointerId: number): PlotTouchEnd {
    if (this.id !== pointerId) return null;
    const phase = this.phase;
    this.id = null;
    if (phase === "pending") return { kind: "tap", at: this.at };
    if (phase === "held") return { kind: "held" };
    return null;
  }

  /** The browser took the touch (a scroll began) or it was lost. */
  cancel(pointerId: number): void {
    if (this.id === pointerId) this.id = null;
  }
}

/** The readout after a tap at `at` in the plot: there, or hidden when it was already shown there. */
export function tapReadout(shown: PlotPoint | null, at: PlotPoint): PlotPoint | null {
  if (shown && Math.abs(shown.x - at.x) <= READOUT_TOGGLE_PX && Math.abs(shown.y - at.y) <= READOUT_TOGGLE_PX) return null;
  return at;
}

/** Which axes the zoom buttons scale: the box-zoom axes the plot uses. */
export type StepAxis = "x" | "xy";
export type StepDir = "in" | "out";

/** The view one zoom button press away, around the point at fractions (`fx`, `fy`) of the plot. */
export function zoomStep(view: ViewRange, dir: StepDir, fx: number, fy: number, axis: StepAxis, limits: ViewLimits, scale: XScale): ViewRange {
  const factor = dir === "in" ? 1 / ZOOM_STEP_FACTOR : ZOOM_STEP_FACTOR;
  return zoomAt(view, factor, clamp01(fx), clamp01(fy), axis, limits, scale);
}

/** Whether a zoom button would change the view: in until the smallest span, out until the limits. */
export function canZoomStep(view: ViewRange, dir: StepDir, axis: StepAxis, limits: ViewLimits, scale: XScale): boolean {
  const v = clampView(view, limits, scale);
  const xSpan = scale === "log" ? Math.log10(v.x1 / v.x0) : v.x1 - v.x0;
  const xMin = scale === "log" ? Math.log10(Math.max(1.000001, limits.minSpanX)) : limits.minSpanX;
  const xMax = scale === "log" ? Math.log10(limits.x1 / limits.x0) : limits.x1 - limits.x0;
  const ySpan = v.y1 - v.y0;
  const yMax = limits.y1 - limits.y0;
  const more = (a: number, b: number) => a > b * (1 + 1e-6) + 1e-12;
  if (dir === "in") return more(xSpan, xMin) || (axis === "xy" && more(ySpan, limits.minSpanY));
  return more(xMax, xSpan) || (axis === "xy" && more(yMax, ySpan));
}

const clamp01 = (v: number) => Math.max(0, Math.min(1, v));
