// Pointer rules for the app's sliders, kept apart from React so the gesture logic stays out of the components. Two modes, chosen per press:
//
//   - Mouse, pen, and any pointer in the wide layout: today's behaviour. A
//     press anywhere on the track moves the value there and the drag follows
//     the pointer.
//   - Touch in the compact and medium layouts: the slider lets the page
//     scroll (`touch-action: pan-y` in styles/touch.css). A press on the
//     track does nothing; a drag must start on the thumb and keeps the
//     offset it grabbed with, so touching the thumb never moves the value. A
//     move across the slider's axis (a scroll) before it moves along it
//     leaves the value alone for the rest of that touch.
//
// One pointer at a time; release, cancel and lost capture each end the
// gesture once. Remote's level slider uses the same thumb-grab rule from
// here (`thumbGrab`, `dragTravel`).

import { layoutClassNow, type LayoutClass } from "../layoutClass";

/** Half the thumb's touch target: 44 px across. */
export const THUMB_REACH_PX = 22;
/** How far a touch moves before it counts as a drag or a scroll, CSS px. */
export const TOUCH_SLOP_PX = 6;

/**
 * Where a press lands relative to the thumb's centre, or null when it
 * misses the thumb. A miss does nothing: a tap on the track never moves the
 * value.
 */
export function thumbGrab(pressX: number, thumbX: number, reach = THUMB_REACH_PX): number | null {
  const off = pressX - thumbX;
  return Math.abs(off) <= reach ? off : null;
}

/**
 * The travel (0..1) for a pointer at `clientX` that grabbed the thumb
 * `grab` px off its centre: the thumb keeps its place under the finger, so
 * the grab itself never moves the value.
 */
export function dragTravel(clientX: number, grab: number, trackLeft: number, trackWidth: number): number {
  if (!(trackWidth > 0)) return 0;
  return Math.max(0, Math.min(1, (clientX - grab - trackLeft) / trackWidth));
}

/** Whether a press of this pointer type follows the touch rules in this layout. */
export function usesTouchRules(pointerType: string, layout: LayoutClass = layoutClassNow()): boolean {
  return pointerType === "touch" && layout !== "wide";
}

/** The part of the slider the thumb's centre travels along, in client px on its axis. */
export interface Travel {
  start: number;
  length: number;
}

export interface SliderPointerEvent {
  pointerId: number;
  pointerType: string;
  clientX: number;
  clientY: number;
  /** 0 for the main button or a touch. */
  button?: number;
}

type Phase = "pending" | "drag" | "scroll";

export class SliderPointer {
  private id: number | null = null;
  private touch = false;
  private grab = 0;
  private x0 = 0;
  private y0 = 0;
  private phase: Phase = "drag";
  private travel: Travel = { start: 0, length: 0 };

  constructor(private readonly axis: "x" | "y" = "x") {}

  /** A pointer is held (from an accepted press until its end). */
  get held(): boolean {
    return this.id !== null;
  }

  /** The held pointer follows the touch rules. */
  get touchRules(): boolean {
    return this.id !== null && this.touch;
  }

  /**
   * A press. Returns null when the slider ignores it (another pointer is
   * held, not the main button, a touch that missed the thumb); otherwise
   * the travel to show at once: the press position under the mouse rules,
   * `undefined` for a thumb grab, which does not move the value.
   */
  press(
    e: SliderPointerEvent,
    travel: Travel,
    thumbTravel: number,
    layout: LayoutClass = layoutClassNow(),
  ): { at: number | undefined } | null {
    if (this.id !== null) return null;
    if ((e.button ?? 0) !== 0) return null;
    const touch = usesTouchRules(e.pointerType, layout);
    const p = this.along(e);
    if (touch) {
      const grab = thumbGrab(p, travel.start + thumbTravel * travel.length);
      if (grab === null) return null;
      this.grab = grab;
      this.phase = "pending";
    } else {
      this.grab = 0;
      this.phase = "drag";
    }
    this.id = e.pointerId;
    this.touch = touch;
    this.x0 = e.clientX;
    this.y0 = e.clientY;
    this.travel = travel;
    return { at: touch ? undefined : dragTravel(p, 0, travel.start, travel.length) };
  }

  /** A move: the travel to show, or null when the value stays. */
  move(e: SliderPointerEvent): number | null {
    if (this.id !== e.pointerId) return null;
    if (this.phase === "scroll") return null;
    if (this.phase === "pending") {
      const along = Math.abs(this.axis === "x" ? e.clientX - this.x0 : e.clientY - this.y0);
      const across = Math.abs(this.axis === "x" ? e.clientY - this.y0 : e.clientX - this.x0);
      if (Math.max(along, across) < TOUCH_SLOP_PX) return null;
      this.phase = along > across ? "drag" : "scroll";
      if (this.phase === "scroll") return null;
    }
    return dragTravel(this.along(e), this.grab, this.travel.start, this.travel.length);
  }

  /** Release, cancel or lost capture: true once for the held pointer. */
  end(e: { pointerId: number }): boolean {
    if (this.id !== e.pointerId) return false;
    this.id = null;
    this.touch = false;
    return true;
  }

  private along(e: SliderPointerEvent): number {
    return this.axis === "x" ? e.clientX : e.clientY;
  }
}

/** Thumb half-width of a native range input (the browsers' default 16 px thumb). */
export const RANGE_THUMB_HALF_PX = 8;

/** The thumb's travel along a native horizontal range input. */
function rangeTravel(rect: { left: number; width: number }): Travel {
  return {
    start: rect.left + RANGE_THUMB_HALF_PX,
    length: Math.max(0, rect.width - 2 * RANGE_THUMB_HALF_PX),
  };
}

/** How long after a touch ends a native range input's own change still belongs to it, ms (the tap's compatibility mouse events come after the release). */
const RANGE_TOUCH_TAIL_MS = 1000;

/**
 * The touch rules for a native `<input type="range">`. The browser moves a
 * range input itself on a touch (a tap on the track jumps there), so while
 * a touch owns the input its native changes are ignored (a controlled input
 * snaps back) and the value follows `move` instead. Mouse, pen, wheel and
 * keyboard never go through here and keep the native behaviour.
 */
export class RangeTouch {
  private readonly ptr = new SliderPointer();
  private until = 0;

  /**
   * A press. "other" for a pointer that keeps the native behaviour, "miss"
   * for a touch off the thumb (nothing moves), "grab" for a touch on it.
   */
  down(
    e: SliderPointerEvent,
    rect: { left: number; width: number },
    thumbTravel: number,
    layout: LayoutClass = layoutClassNow(),
  ): "other" | "miss" | "grab" {
    if (!usesTouchRules(e.pointerType, layout)) {
      if (!this.ptr.held) this.until = 0;
      return "other";
    }
    if (this.ptr.held) return "miss";
    this.until = Number.POSITIVE_INFINITY;
    const hit = this.ptr.press(e, rangeTravel(rect), thumbTravel, layout);
    if (hit) return "grab";
    this.touchEnded();
    return "miss";
  }

  /** The travel (0..1) to show for this move, or null. */
  move(e: SliderPointerEvent): number | null {
    return this.ptr.move(e);
  }

  /** Release, cancel or lost capture: true once for the held touch. */
  end(e: { pointerId: number }, now = performance.now()): boolean {
    if (!this.ptr.end(e)) return false;
    this.touchEnded(now);
    return true;
  }

  /** Whether a native change now comes from a touch and must be ignored. */
  owns(now = performance.now()): boolean {
    return this.ptr.held || now < this.until;
  }

  /** A key: the native changes that follow are the keyboard's. */
  release(): void {
    if (!this.ptr.held) this.until = 0;
  }

  private touchEnded(now = performance.now()): void {
    this.until = now + RANGE_TOUCH_TAIL_MS;
  }
}
