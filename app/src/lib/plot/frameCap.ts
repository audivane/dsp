// Live plots and meters paint at most 30 times a second. Their data arrives
// at 30 Hz (meters) or slower (spectrum, the Harmonics poll), so a 120 Hz
// screen would otherwise rasterize and composite four frames per report,
// in both webview processes. Direct input (a drag, a key) still repaints on
// the next frame: only the free-running animation is held back.

export const LIVE_FPS = 30;
// A little under the period: animation frames jitter, and a 60 Hz frame
// that lands a hair early must still count.
const MIN_GAP_MS = 1000 / LIVE_FPS - 4;

/** True when an animation frame at `now` may paint, the last having painted at `lastAt`. */
export function liveFrameDue(now: number, lastAt: number): boolean {
  return now - lastAt >= MIN_GAP_MS;
}
