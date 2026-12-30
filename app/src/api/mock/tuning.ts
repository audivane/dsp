// Tuning scans in the browser mock: a scan listens for a few seconds of
// music (the demo track sits at A = 432 Hz), then reports it; with nothing
// playing it never gains tonal time and goes stale. A result goes stale
// after 30 s, as the engine's does.

import type { TuningStatus } from "../types";

/** The demo track's tuning, cents from A = 440 Hz (A = 432 Hz). */
const DEMO_CENTS = Math.round(1200 * Math.log2(432 / 440) * 100) / 100;
const LISTEN_MS = 4000;
const EXPIRE_MS = 30_000;

interface TuningMock {
  scan: number;
  started: number;
  /** Whether music played when the scan started. */
  playing: boolean;
  /** The state and progress last pushed as a status event. */
  reported?: string;
}

const state = new WeakMap<object, TuningMock>();

export function mockDetectTuning(owner: object, playing: boolean, now = Date.now()): number {
  const scan = (state.get(owner)?.scan ?? 0) + 1;
  state.set(owner, { scan, started: now, playing });
  return scan;
}

export function mockTuningStatus(owner: object, now = Date.now()): TuningStatus | null {
  const s = state.get(owner);
  if (!s) return null;
  const elapsed = now - s.started;
  const base = { scan: s.scan, confidence: 0, cents: null };
  if (!s.playing) {
    if (elapsed >= EXPIRE_MS) return { ...base, state: "stale", seconds: 0, source_seconds: 0 };
    return { ...base, state: "listening", seconds: 0, source_seconds: 0 };
  }
  if (elapsed < LISTEN_MS) {
    const seconds = Math.round((8 * elapsed) / LISTEN_MS * 10) / 10;
    return { ...base, state: "listening", seconds, source_seconds: Math.round(seconds * 11) / 10, confidence: Math.round(seconds * 10) / 100 };
  }
  const done = { ...base, seconds: 8, source_seconds: 8.8, confidence: 0.86, cents: DEMO_CENTS };
  return { ...done, state: elapsed - LISTEN_MS >= EXPIRE_MS ? "stale" : "found" };
}

/** Whether the scan moved since the last call, so the mock pushes status as the engine does. */
export function mockTuningChanged(owner: object, now = Date.now()): boolean {
  const s = state.get(owner);
  const st = mockTuningStatus(owner, now);
  if (!s || !st) return false;
  const key = `${st.state}:${st.seconds}`;
  if (key === s.reported) return false;
  s.reported = key;
  return true;
}
