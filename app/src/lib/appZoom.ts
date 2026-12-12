// The main window's zoom, as a browser's: Ctrl+= and Ctrl+- step through
// the levels, Ctrl+0 goes back to 100 %, and Ctrl+wheel steps one level per
// notch where nothing under the pointer takes Ctrl+wheel itself (the plots
// zoom their own axes with it). The level is the app's setting `zoom`
// (src-tauri/src/ui_settings.rs): the app process applies it with the
// webview's own zoom, so hit-testing and media queries stay as in a browser.

/** The levels the setting offers (1 is 100 %). Mirrors `ZOOMS` in ui_settings.rs. */
export const ZOOM_LEVELS = [0.8, 0.9, 1, 1.1, 1.25, 1.5] as const;

/** The nearest offered level (100 % for a value that is not a number). */
export function snapZoom(z: number): number {
  if (!Number.isFinite(z)) return 1;
  return ZOOM_LEVELS.reduce<number>((best, l) => (Math.abs(l - z) < Math.abs(best - z) ? l : best), 1);
}

/** The level `dir` steps from `z`: +1 in, -1 out, 0 back to 100 %.
 *  Stays put at either end. */
export function stepZoom(z: number, dir: -1 | 0 | 1): number {
  if (dir === 0) return 1;
  const i = ZOOM_LEVELS.indexOf(snapZoom(z) as (typeof ZOOM_LEVELS)[number]);
  return ZOOM_LEVELS[Math.max(0, Math.min(ZOOM_LEVELS.length - 1, i + dir))];
}

/** "125 %" */
export function zoomLabel(z: number): string {
  return `${Math.round(z * 100)} %`;
}

/** The parts of a keydown `zoomKey` reads. */
export interface ZoomKeyEvent {
  key: string;
  code?: string;
  ctrlKey: boolean;
  metaKey?: boolean;
  altKey: boolean;
}

/**
 * Which way a key press zooms: +1 for Ctrl+= or Ctrl++ (with or without
 * Shift, main row or keypad), -1 for Ctrl+-, 0 for Ctrl+0, and null for
 * every other key. Alt+Ctrl is left alone (AltGr on many layouts).
 */
export function zoomKey(e: ZoomKeyEvent): -1 | 0 | 1 | null {
  if (!(e.ctrlKey || e.metaKey) || e.altKey) return null;
  if (e.key === "=" || e.key === "+" || e.code === "NumpadAdd") return 1;
  if (e.key === "-" || e.key === "_" || e.code === "NumpadSubtract") return -1;
  if (e.key === "0" || e.code === "Numpad0" || e.code === "Digit0") return 0;
  return null;
}
