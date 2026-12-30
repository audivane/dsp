// Shared by the zoom plots (views/plot/ZoomPlot.tsx) and their callers: whether
// the primary pointer is a touch screen, and where a plot's touch zoom
// buttons go.

import { createContext, useSyncExternalStore } from "react";

const COARSE_QUERY = "(pointer: coarse)";

const subscribe = (on: () => void) => {
  if (typeof window === "undefined" || !window.matchMedia) return () => {};
  const q = window.matchMedia(COARSE_QUERY);
  q.addEventListener("change", on);
  return () => q.removeEventListener("change", on);
};
const coarseNow = () => typeof window !== "undefined" && !!window.matchMedia && window.matchMedia(COARSE_QUERY).matches;

/** A touch screen is the primary pointer (`pointer: coarse`), following changes. */
export function useCoarsePointer(): boolean {
  return useSyncExternalStore(subscribe, coarseNow, () => false);
}

/**
 * Where a plot's touch zoom buttons go instead of its corner: an element the
 * caller renders next to its own plot tools (null until it mounts), and
 * whether the caller has its own reset.
 */
export const ZoomToolsSlot = createContext<{ el: HTMLElement | null; reset: boolean } | null>(null);
