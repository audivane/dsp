/** Whether the live view is showing the A/B side that has no harmonics stage. */

import { useMemo } from "react";
import { chainB } from "../../lib/ab/abPatch";
import { useApp } from "../../store/store";

/**
 * During an A/B comparison where only the side not heard has a harmonics
 * stage, the live view shows that side (both sides run): say so.
 */
export function useOtherSide(): { text: string; shows: "a" | "b" } | null {
  const current = useApp((a) => (a.status?.ab?.enabled ? a.status.ab.current : null));
  const cfg = useApp((a) => a.config);
  return useMemo(() => {
    if (!current || !cfg?.ab) return null;
    const onA = !!cfg.chain.harmonics?.enabled;
    let onB = onA;
    try {
      onB = !!chainB(cfg.ab, cfg.chain).harmonics?.enabled;
    } catch {
      return null;
    }
    if (current === "b" && onA && !onB) return { text: "Side B plays without harmonics: this is what side A's stage adds.", shows: "a" };
    if (current === "a" && onB && !onA) return { text: "Side A plays without harmonics: this is what side B's stage adds.", shows: "b" };
    return null;
  }, [current, cfg]);
}
