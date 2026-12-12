import { useRef, useState } from "react";
import type { HarmonicsLive } from "../../api/types";
import { loadRangeChoice, saveRangeChoice, type RangeChoice } from "../../lib/plot/graphPrefs";
import { HISTORY_RANGES, type HistoryRange } from "../../lib/harmonics/harmonicsLive";
import type { ViewRange } from "../../lib/plot/plotView";
import { SPECTRUM_SMOOTHINGS, SpectrumAnimator, type SpectrumSmoothing } from "../../lib/plot/spectrum";

function loadPref<T extends string>(key: string, allowed: readonly T[], fallback: T): T {
  try {
    const v = localStorage.getItem(key);
    return (allowed as readonly string[]).includes(v ?? "") ? (v as T) : fallback;
  } catch {
    return fallback;
  }
}

function savePref(key: string, v: string): void {
  try {
    localStorage.setItem(key, v);
  } catch {
    /* storage unavailable */
  }
}

export type SpecUnit = "dbfs" | "dbr";
const SPEC_UNIT_KEY = "avdsp-harm-live-unit";
const SPEC_SMOOTH_KEY = "avdsp-harm-live-smoothing";
const SPEC_RANGE_KEY = "avdsp-harm-live-presets";

const RANGE_KEY = "avdsp-harm-live-range";

/**
 * The live graphs' state, held by the page so a graph keeps it (its hold,
 * zoom, animation, last frame, sticky level axis) when it moves between the
 * column and the slot on top.
 */
export function useLiveGraphs() {
  const [unit, setUnitState] = useState<SpecUnit>(() => loadPref(SPEC_UNIT_KEY, ["dbfs", "dbr"], "dbfs"));
  const [view, setView] = useState<ViewRange | null>(null);
  const [smoothing, setSmoothingState] = useState<SpectrumSmoothing>(() => Number(loadPref(SPEC_SMOOTH_KEY, SPECTRUM_SMOOTHINGS.map(String), "12")) as SpectrumSmoothing);
  const setSmoothing = (v: SpectrumSmoothing) => {
    setSmoothingState(v);
    savePref(SPEC_SMOOTH_KEY, String(v));
  };
  // The range presets (remembered); a zoom is `view`, for the session.
  const [presets, setPresetsState] = useState<RangeChoice>(() => loadRangeChoice(SPEC_RANGE_KEY, { x: "audio", y: "160" }));
  const setPresets = (c: RangeChoice) => {
    setPresetsState(c);
    saveRangeChoice(SPEC_RANGE_KEY, c);
  };
  /** Fit's floor, taken from the traces when Fit is picked (or first drawn), kept until picked again. */
  const fit = useRef<number | null>(null);
  const anim = useRef({ animator: new SpectrumAnimator(), targets: null as unknown, at: 0, cleared: null as unknown, running: false });
  const setUnit = (u: SpecUnit) => {
    setUnitState(u);
    savePref(SPEC_UNIT_KEY, u);
    setView(null);
    fit.current = null;
    anim.current.animator.reset();
  };
  const [hold, setHold] = useState(false);
  const held = useRef<{ music: number[] | null; residual: number[] | null }>({ music: null, residual: null });
  // The last frame drawn, kept through a short gap (a quiet moment, a
  // track change) so the plot doesn't flicker; once nothing has played
  // for PAUSE_KEEP_MS the traces fall away (a peak hold stays). The axes stay.
  const last = useRef<HarmonicsLive | null>(null);
  const lastAt = useRef(0);
  const [range, setRangeState] = useState<HistoryRange>(() => Number(loadPref(RANGE_KEY, HISTORY_RANGES.map(String), "30000")) as HistoryRange);
  const setRange = (r: HistoryRange) => {
    setRangeState(r);
    savePref(RANGE_KEY, String(r));
  };
  const axis = useRef<{ key: string; y0: number; y1: number } | null>(null);
  return { unit, setUnit, view, setView, smoothing, setSmoothing, presets, setPresets, fit, anim, hold, setHold, held, last, lastAt, range, setRange, axis };
}

export type LiveGraphs = ReturnType<typeof useLiveGraphs>;
