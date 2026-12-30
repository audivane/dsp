// Device pixels per CSS pixel for a canvas's backing store, so plots stay
// sharp at every app zoom and on every screen. Both webviews count their
// zoom in `devicePixelRatio` (WebView2, and WebKitGTK 2.50 as measured).
// Canvases size themselves on a resize of their own box; a canvas whose CSS
// size stays put (the meters) also needs to hear when only the ratio
// changed: `onCanvasScaleChange`. In the compact layout (a phone) the scale
// stops at 2: a 3x screen would fill 9 device pixels per CSS pixel for no
// visible gain at plot line widths.

import { layoutClassNow, type LayoutClass } from "../layoutClass";

/** The most device pixels per CSS pixel a canvas gets in the compact layout. */
const COMPACT_MAX_SCALE = 2;

/** The scale for this device pixel ratio in this layout. */
function scaleFor(ratio: number, layout: LayoutClass): number {
  const d = Number.isFinite(ratio) && ratio > 0 ? ratio : 1;
  return layout === "compact" ? Math.min(d, COMPACT_MAX_SCALE) : d;
}

export function canvasScale(): number {
  if (typeof window === "undefined") return 1;
  return scaleFor(window.devicePixelRatio, layoutClassNow());
}

/**
 * Call `cb` whenever `canvasScale()` may have changed without the canvas
 * being resized: another screen, or a zoom. Returns a stop function.
 */
export function onCanvasScaleChange(cb: () => void): () => void {
  if (typeof window === "undefined") return () => {};
  let last = canvasScale();
  const check = () => {
    const now = canvasScale();
    if (now === last) return;
    last = now;
    cb();
  };
  // WebKitGTK's zoom changes the ratio and fires `resize` but not the
  // resolution query; moving to another screen fires the query.
  let mq: MediaQueryList | null = null;
  const onMq = () => {
    watch();
    check();
  };
  // A resolution query only fires once, on leaving that resolution:
  // watch the new one each time (the screen's own ratio, which the compact
  // cap may hide; a resize covers the cap coming and going).
  const watch = () => {
    mq?.removeEventListener("change", onMq);
    mq = typeof matchMedia === "function" ? matchMedia(`(resolution: ${window.devicePixelRatio || 1}dppx)`) : null;
    mq?.addEventListener("change", onMq);
  };
  watch();
  window.addEventListener("resize", check);
  return () => {
    mq?.removeEventListener("change", onMq);
    window.removeEventListener("resize", check);
  };
}
