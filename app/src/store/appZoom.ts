// Ctrl+=, Ctrl+-, Ctrl+0 and Ctrl+wheel zoom the main window (see
// lib/appZoom.ts). Only in the app: in the browser mock and on the web
// gateway the browser's own zoom keeps these keys, and the browser keeps
// the zoom per site.

import { useEffect } from "react";
import { WheelAccumulator, wheelNotchPx } from "../components/sliderWheel";
import { stepZoom, zoomKey, zoomLabel } from "../lib/appZoom";
import { currentShellView, setUiSettings, shellTransport } from "./shell";
import { store } from "./store";

function zoomBy(dir: -1 | 0 | 1) {
  const view = currentShellView();
  if (!view) return;
  const cur = view.settings.zoom ?? 1;
  const next = stepZoom(cur, dir);
  if (next !== cur) void setUiSettings({ zoom: next });
  store().toast(`Zoom ${zoomLabel(next)}`);
}

export function useAppZoom() {
  useEffect(() => {
    if (shellTransport()?.kind !== "tauri") return;
    // Capture phase: the keys work in a text field too, and before any
    // control's own handler.
    const onKey = (e: KeyboardEvent) => {
      const dir = zoomKey(e);
      if (dir === null) return;
      e.preventDefault();
      e.stopPropagation();
      if (!e.repeat || dir !== 0) zoomBy(dir);
    };
    // Bubble phase, so a plot under the pointer that zooms its own axes
    // with Ctrl+wheel (and says so with preventDefault) keeps it. A touchpad
    // pinch arrives as Ctrl+wheel in small steps: one level per notch.
    const acc = new WheelAccumulator();
    const onWheel = (e: WheelEvent) => {
      if (!e.ctrlKey || e.defaultPrevented) return;
      e.preventDefault();
      const { steps } = acc.pushPx(wheelNotchPx(e), performance.now());
      if (steps !== 0) zoomBy(steps > 0 ? 1 : -1);
    };
    window.addEventListener("keydown", onKey, true);
    window.addEventListener("wheel", onWheel, { passive: false });
    return () => {
      window.removeEventListener("keydown", onKey, true);
      window.removeEventListener("wheel", onWheel);
    };
  }, []);
}
