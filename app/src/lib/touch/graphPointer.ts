// Pointer rules for a plot with draggable handles (the EQ graph), kept apart
// from React so the gesture logic stays out of the components. Two modes, chosen per press:
//
//   - Mouse, pen, and any pointer in the wide layout: today's behaviour. A
//     press on or near a handle grabs it and the handle follows the pointer
//     (no grab offset); a press on empty space does nothing.
//   - Touch in the compact and medium layouts: the plot lets the page scroll
//     vertically (`touch-action: pan-y pinch-zoom`). A finger that starts on
//     a handle (a 22 px reach) drags that band and keeps the offset it
//     grabbed with, so touching a handle never moves it; the band moves only
//     once the finger has travelled a few px. A finger held still on empty
//     space for `LONG_PRESS_MS` asks for a new band there, once; moving,
//     lifting, a cancel (the page started scrolling) or a second finger
//     before then calls it off.
//
// One pointer at a time; release, cancel and lost capture each end the
// gesture once.

import { TOUCH_SLOP_PX } from "./sliderPointer";

/** Handle radius as drawn, and how far off a mouse press still catches the nearest handle, px. */
export const HANDLE_R_PX = 9;
const MOUSE_REACH_PX = 14;
/** How far off a finger still catches the nearest handle: a 44 px target. */
const TOUCH_REACH_PX = 22;
/** How long a still finger on empty graph takes to add a band. */
const LONG_PRESS_MS = 450;
/** How far a finger may wander and still count as held still, px. */
export const LONG_PRESS_SLOP_PX = TOUCH_SLOP_PX;
/** How far a finger on a handle moves before the band follows it, px. */
export const DRAG_SLOP_PX = 3;

export interface Pt {
  x: number;
  y: number;
}

/** Handles in paint order: by index, the selected one last (on top). */
export function paintOrder(n: number, selected: number): number[] {
  const order = Array.from({ length: n }, (_, i) => i).filter((i) => i !== selected);
  if (selected >= 0 && selected < n) order.push(selected);
  return order;
}

/**
 * The band a press at (x, y) takes: the topmost handle drawn under the
 * pointer, as the user sees it (stacked bands, such as several added at
 * the same spot, give the one on top); else the nearest within `reach`.
 */
export function pickHandle(pts: readonly Pt[], x: number, y: number, selected: number, reach = MOUSE_REACH_PX): number {
  const order = paintOrder(pts.length, selected);
  let best = -1;
  let bd = reach;
  for (let k = order.length - 1; k >= 0; k--) {
    const i = order[k];
    const d = Math.hypot(pts[i].x - x, pts[i].y - y);
    if (d <= HANDLE_R_PX) return i;
    if (d < bd) {
      bd = d;
      best = i;
    }
  }
  return best;
}

/** How far a press of this kind reaches for a handle. */
export const handleReach = (touch: boolean) => (touch ? TOUCH_REACH_PX : MOUSE_REACH_PX);

export interface GraphPointerEvent {
  pointerId: number;
  /** Follows the touch rules (a touch in the compact or medium layout). */
  touch: boolean;
  /** Plot-local position, px. */
  x: number;
  y: number;
}

/** What a press did. */
export type GraphDown =
  /** Ignored: another pointer is held, or nothing to do here. */
  | { kind: "none" }
  /** A handle was grabbed: select band `band` and start a drag (one undo step). */
  | { kind: "drag"; band: number }
  /** A touch on empty space: a long press may add a band (the page may scroll). */
  | { kind: "pending" };

/** Where a held handle goes: its centre, plot-local px. */
export type GraphMove = { kind: "none" } | { kind: "drag"; band: number; x: number; y: number };

interface GraphPointerTimers {
  set: (fn: () => void, ms: number) => unknown;
  clear: (handle: unknown) => void;
}

const realTimers: GraphPointerTimers = {
  set: (fn, ms) => setTimeout(fn, ms),
  clear: (h) => clearTimeout(h as ReturnType<typeof setTimeout>),
};

type State =
  | { kind: "idle" }
  | { kind: "drag"; id: number; band: number; touch: boolean; grabX: number; grabY: number; x0: number; y0: number; moved: boolean }
  | { kind: "pending"; id: number; x0: number; y0: number; timer: unknown }
  /** A long press added a band: the rest of this touch does nothing (and must not scroll). */
  | { kind: "spent"; id: number };

export class GraphPointer {
  private state: State = { kind: "idle" };

  /**
   * @param onLongPress A touch held still on empty space: add a band at (x, y), plot-local px.
   */
  constructor(
    private readonly onLongPress: (x: number, y: number) => void,
    private readonly timers: GraphPointerTimers = realTimers,
  ) {}

  /** A pointer is held (from an accepted press until its end). */
  get held(): boolean {
    return this.state.kind !== "idle";
  }

  /** A handle is being dragged. */
  get dragging(): boolean {
    return this.state.kind === "drag";
  }

  /**
   * The current touch must not scroll the page: it holds a handle, or its
   * long press already added a band.
   */
  get claimsTouch(): boolean {
    return (this.state.kind === "drag" && this.state.touch) || this.state.kind === "spent";
  }

  /**
   * A press. `handles` are the handle centres in plot px, `selected` the
   * band drawn on top; `canAdd` whether a long press may add a band.
   */
  down(e: GraphPointerEvent, handles: readonly Pt[], selected: number, canAdd: boolean): GraphDown {
    if (this.state.kind !== "idle") {
      // One pointer at a time. A second finger calls off a pending long
      // press (it is a pinch or a two-finger scroll), and is ignored.
      if (this.state.kind === "pending") this.release();
      return { kind: "none" };
    }
    const band = pickHandle(handles, e.x, e.y, selected, handleReach(e.touch));
    if (band >= 0) {
      const h = handles[band];
      // The mouse keeps today's rule: the handle jumps to the pointer.
      this.state = { kind: "drag", id: e.pointerId, band, touch: e.touch, grabX: e.touch ? e.x - h.x : 0, grabY: e.touch ? e.y - h.y : 0, x0: e.x, y0: e.y, moved: !e.touch };
      return { kind: "drag", band };
    }
    if (!e.touch || !canAdd) return { kind: "none" };
    const id = e.pointerId;
    const { x, y } = e;
    const timer = this.timers.set(() => {
      if (this.state.kind !== "pending" || this.state.id !== id) return;
      this.state = { kind: "spent", id };
      this.onLongPress(x, y);
    }, LONG_PRESS_MS);
    this.state = { kind: "pending", id, x0: x, y0: y, timer };
    return { kind: "pending" };
  }

  /** A move of a held pointer. */
  move(e: GraphPointerEvent): GraphMove {
    const s = this.state;
    if (s.kind === "idle" || s.id !== e.pointerId) return { kind: "none" };
    if (s.kind === "pending") {
      if (Math.hypot(e.x - s.x0, e.y - s.y0) > LONG_PRESS_SLOP_PX) this.release();
      return { kind: "none" };
    }
    if (s.kind !== "drag") return { kind: "none" };
    if (!s.moved) {
      if (Math.hypot(e.x - s.x0, e.y - s.y0) <= DRAG_SLOP_PX) return { kind: "none" };
      s.moved = true;
    }
    return { kind: "drag", band: s.band, x: e.x - s.grabX, y: e.y - s.grabY };
  }

  /**
   * The pointer was released, cancelled or lost its capture. True when this
   * ended a drag (the caller closes its undo step); each drag ends once.
   */
  end(pointerId: number): boolean {
    const s = this.state;
    if (s.kind === "idle" || s.id !== pointerId) return false;
    const wasDrag = s.kind === "drag";
    this.release();
    return wasDrag;
  }

  /** Drop whatever is held without ending a drag (unmount). */
  reset(): void {
    this.release();
  }

  private release(): void {
    if (this.state.kind === "pending") this.timers.clear(this.state.timer);
    this.state = { kind: "idle" };
  }
}

/** Clearance above the touch point (the fingertip, with the hand below it) and beside it, px. */
export const FINGER_ABOVE_PX = 44;
export const FINGER_SIDE_PX = 28;
const READOUT_GAP_PX = 6;

/**
 * Where the drag readout goes for a finger at (x, y) in a plot `w` x `h`:
 * above the finger, centred on it; when that leaves the plot, beside the
 * finger on the side with more room, at the plot's top. Clamped
 * inside the plot.
 */
export function readoutPos(finger: Pt, box: { w: number; h: number }, plot: { w: number; h: number }): { left: number; top: number } {
  const clampX = (v: number) => Math.max(4, Math.min(plot.w - box.w - 4, v));
  const above = finger.y - FINGER_ABOVE_PX - READOUT_GAP_PX - box.h;
  if (above >= 4) return { left: clampX(finger.x - box.w / 2), top: above };
  const right = finger.x + FINGER_SIDE_PX + READOUT_GAP_PX;
  const left = finger.x - FINGER_SIDE_PX - READOUT_GAP_PX - box.w;
  const side = plot.w - (right + box.w) >= left ? right : left;
  // The finger is near the top here: the readout takes the top edge.
  return { left: clampX(side), top: 4 };
}
