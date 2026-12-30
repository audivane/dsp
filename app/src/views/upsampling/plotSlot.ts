// The Upsampling plots in the compact and medium layouts: the Transition and
// Impulse plots share one slot with a switch, only the chosen one is
// mounted (the other does not paint), and each keeps its own zoom across
// switches. Heights there are this session's only: a narrow session never
// writes the heights the wide layout saved.

import { useCallback, useEffect, useState } from "react";
import type { LayoutClass } from "../../lib/layoutClass";
import { clampPlotHeight, type PersistentHeightState } from "../../lib/plot/plotHeight";
import type { ViewRange } from "../../lib/plot/plotView";

export type PlotId = "trans" | "imp";

/** The plot heights in the compact layout, px. */
const COMPACT_PLOT_HEIGHT: Record<PlotId, number> = { trans: 200, imp: 160 };

/** The views with one plot's zoom set; the other plot's is kept as it is. */
export function withView(views: Record<PlotId, ViewRange | null>, id: PlotId, view: ViewRange | null): Record<PlotId, ViewRange | null> {
  return { ...views, [id]: view };
}

/** Where a narrow session's plot height starts: the compact height, or the saved one in medium. */
function narrowStartHeight(layout: LayoutClass, id: PlotId, saved: number | null): number | null {
  return layout === "compact" ? COMPACT_PLOT_HEIGHT[id] : saved;
}

/**
 * The plot height to use: the saved one in the wide layout; below it a
 * session-only copy (from `narrowStartHeight`) whose grip, steps and reset
 * leave the saved height alone. It starts again on a change of layout.
 */
export function useLayoutHeight(saved: PersistentHeightState, layout: LayoutClass, id: PlotId): PersistentHeightState {
  const start = layout === "wide" ? null : narrowStartHeight(layout, id, saved.height);
  const [local, setLocal] = useState<number | null>(start);
  useEffect(() => {
    setLocal(layout === "wide" ? null : narrowStartHeight(layout, id, saved.height));
    // Only a change of layout starts it again, not the saved height.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [layout, id]);
  const { minHeight, maxHeight, defaultHeight } = saved;
  const set = useCallback((next: number) => setLocal(clampPlotHeight(next, minHeight, maxHeight)), [minHeight, maxHeight]);
  const step = useCallback(
    (delta: number, fallback?: number) => setLocal((prev) => clampPlotHeight((prev ?? fallback ?? defaultHeight ?? minHeight) + delta, minHeight, maxHeight)),
    [minHeight, maxHeight, defaultHeight],
  );
  const reset = useCallback(() => setLocal(layout === "compact" ? COMPACT_PLOT_HEIGHT[id] : defaultHeight), [layout, id, defaultHeight]);
  if (layout === "wide") return saved;
  return { height: local, minHeight, maxHeight, defaultHeight, setHeight: set, commitHeight: set, stepHeight: step, resetHeight: reset };
}
