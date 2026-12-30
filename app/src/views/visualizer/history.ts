import {
  decaySpectrumBins, smoothFractionalOctave, smoothSpectrumBins, SPEC_PEAK_FALL_DB_PER_S, SPEC_STALE_FADE_MS, SPEC_STALE_MS,
  updatePeakHoldBins,
} from "../../lib/plot/spectrum";
import type { SpectrumFrame } from "../../store/spectrum";
import { defaults, settings, type VisualizerPrefs } from "./preferences";

export const EXPIRE_MS = SPEC_STALE_MS + SPEC_STALE_FADE_MS;
export const ROWS_PER_SECOND = 20;
export const ROWS = Math.max(...settings.seconds.values) * ROWS_PER_SECOND;
export const COLUMNS = 240;
export const HISTORY_RANGE = Math.max(...settings.range.values);

/** Both the graph and the history show the same three decades, 20 Hz to 20 kHz. */
export function fractionAt(hz: number) {
  return Math.log10(hz / 20) / 3;
}

export function discontinuity(prev: SpectrumFrame, next: SpectrumFrame) {
  const a = prev.spectrum;
  const b = next.spectrum;
  return next.at - prev.at >= EXPIRE_MS || next.at < prev.at || a.rate !== b.rate ||
    a.f_min_hz !== b.f_min_hz || a.bins_per_octave !== b.bins_per_octave ||
    a.pre.length !== b.pre.length || a.post.length !== b.post.length || a.stereo?.epoch !== b.stereo?.epoch;
}

class Trace {
  bins = new Float64Array(0);
  peaks = new Float64Array(0);
  private holdUntil = new Float64Array(0);
  private target: number[] = [];
  readonly pixels = new Uint8Array(COLUMNS * ROWS);

  clear() {
    this.pixels.fill(0);
    this.bins = this.peaks = new Float64Array(0);
    this.target = [];
  }

  // Keep both raw histories so switching sources or cropping the time axis
  // works even with the display frozen. Each row spans 50 ms.
  record(raw: number[], start: number, step: number, shift: number) {
    if (shift > 0) {
      this.pixels.copyWithin(shift * COLUMNS, 0);
      for (let row = 1; row < shift; row++) this.pixels.copyWithin(row * COLUMNS, 0, COLUMNS);
    }
    for (let x = 0; x < COLUMNS; x++) {
      const db = raw[Math.round(start + (x + 0.5) * step)];
      this.pixels[x] = Number.isFinite(db) ? Math.floor(255 * Math.max(0, Math.min(1, 1 + db / HISTORY_RANGE))) : 0;
    }
  }

  retarget(raw: number[], bpo: number, prefs: VisualizerPrefs, at: number, reset: boolean) {
    this.target = smoothFractionalOctave(raw, bpo, prefs.smoothing, -HISTORY_RANGE);
    if (this.bins.length !== raw.length) {
      this.bins = new Float64Array(raw.length).fill(-prefs.range);
    }
    if (reset || this.peaks.length !== raw.length) {
      this.peaks = new Float64Array(raw.length).fill(-HISTORY_RANGE);
      this.holdUntil = new Float64Array(raw.length);
    }
    updatePeakHoldBins(this.peaks, this.holdUntil, this.target, at, 0, -HISTORY_RANGE);
  }

  // Reports capture new maxima. Only animation ticks spend the elapsed fall time.
  fallPeaks(from: number, now: number) {
    for (let i = 0; i < this.peaks.length; i++) {
      const elapsed = now - Math.max(from, this.holdUntil[i]);
      if (elapsed > 0) {
        const target = Number.isFinite(this.target[i]) ? Math.min(0, this.target[i]) : -HISTORY_RANGE;
        this.peaks[i] = Math.max(-HISTORY_RANGE, target, this.peaks[i] - elapsed * SPEC_PEAK_FALL_DB_PER_S / 1000);
      }
    }
  }

  advance(dt: number, prefs: VisualizerPrefs, stale: boolean) {
    if (stale) {
      decaySpectrumBins(this.bins, dt, -HISTORY_RANGE, Math.min(prefs.release, SPEC_STALE_FADE_MS / 5) / 1000);
      return;
    }
    smoothSpectrumBins(this.bins, this.target, dt, -HISTORY_RANGE, prefs.attack / 1000, prefs.release / 1000);
  }
}

export class SpectrumHistory {
  frame: SpectrumFrame | null = null;
  readonly pre = new Trace();
  readonly post = new Trace();
  peakAlpha = 1;
  private lastTick?: number;
  private smoothing = defaults.smoothing;
  private recording = false;

  clear() {
    this.frame = null;
    this.recording = false;
    this.lastTick = undefined;
    this.peakAlpha = 1;
    this.pre.clear();
    this.post.clear();
  }

  push(frame: SpectrumFrame, prefs = defaults) {
    if (this.frame && discontinuity(this.frame, frame)) this.clear();
    const { spectrum: s, at } = frame;
    if (prefs.seconds) {
      const row = (ms: number) => Math.floor(ms * ROWS_PER_SECOND / 1000);
      const shift = this.frame ? row(at) - row(this.frame.at) : 0;
      const start = Math.log2(20 / s.f_min_hz) * s.bins_per_octave;
      const step = Math.log2(1000) * s.bins_per_octave / COLUMNS;
      this.pre.record(s.pre, start, step, shift);
      this.post.record(s.post, start, step, shift);
    } else if (this.recording) {
      // Do not bridge a disabled interval with old rows when recording resumes.
      this.pre.pixels.fill(0);
      this.post.pixels.fill(0);
    }
    this.recording = !!prefs.seconds;
    this.frame = frame;
    this.retarget(prefs);
  }

  private retarget(prefs: VisualizerPrefs) {
    const { spectrum: s, at } = this.frame!;
    const reset = prefs.smoothing !== this.smoothing;
    this.pre.retarget(s.pre, s.bins_per_octave, prefs, at, reset);
    this.post.retarget(s.post, s.bins_per_octave, prefs, at, reset);
    this.smoothing = prefs.smoothing;
  }

  advance(now: number, prefs: VisualizerPrefs, frozen: boolean) {
    if (!this.frame) return;
    const changed = prefs.smoothing !== this.smoothing;
    if (changed) this.retarget(prefs);
    if (frozen && !changed) return;
    const dt = this.lastTick == null ? 1 / 60 : Math.min(0.1, Math.max(0, now - this.lastTick) / 1000);
    if (!frozen && this.lastTick != null) {
      this.pre.fallPeaks(this.lastTick, now);
      this.post.fallPeaks(this.lastTick, now);
    }
    this.lastTick = now;
    // A changed filter on a frozen snapshot has no subsequent animation ticks.
    const staleMs = frozen ? 0 : Math.max(0, now - this.frame.at - SPEC_STALE_MS);
    this.peakAlpha = Math.max(0, 1 - staleMs / SPEC_STALE_FADE_MS);
    this.pre.advance(frozen ? Infinity : dt, prefs, staleMs > 0);
    this.post.advance(frozen ? Infinity : dt, prefs, staleMs > 0);
  }
}
