// The virtual DAC headroom as React state, from the meter reports (which
// live outside the store): what the music asked for and the cut heard now,
// in tenths of a dB so a render happens only when they change.

import { useMemo, useEffect, useState } from "react";
import { chainB } from "../lib/ab/abPatch";
import { headroomCovered } from "../lib/harmonics/signalPath";
import { meterStore } from "../store/meters";
import { useApp } from "../store/store";

export interface DacHeadroom {
  /** The output's learned need, before the volume, dB. */
  learned: number;
  /** The cut heard now (after what the volume covers, where it does), dB. */
  applied: number;
}

const STALE_MS = 2000;
const tenth = (v: number | undefined) => Math.round((v ?? 0) * 10) / 10;

export function useDacHeadroom(): DacHeadroom {
  const [state, setState] = useState<DacHeadroom>({ learned: 0, applied: 0 });
  useEffect(() => {
    const read = () => {
      const m = meterStore.latest;
      const lim = m && performance.now() - m.at < STALE_MS ? m.meters.limiter : undefined;
      const next = { learned: tenth(lim?.learned_db), applied: tenth(lim?.headroom_db) };
      setState((prev) => (prev.learned === next.learned && prev.applied === next.applied ? prev : next));
    };
    read();
    const off = meterStore.onChange(read);
    // Reports stop when nothing plays: age the reading out.
    const timer = setInterval(read, STALE_MS);
    return () => {
      off();
      clearInterval(timer);
    };
  }, []);
  return state;
}

/** Whether the volume covers the virtual DAC headroom on what plays now (both sides with A/B on). */
export function useHeadroomCovered(): boolean {
  const a = useApp((s) => s.config?.chain ?? null);
  const ab = useApp((s) => s.config?.ab ?? null);
  const abOn = useApp((s) => !!s.status?.ab?.enabled);
  return useMemo(() => headroomCovered(a && ab && abOn ? [a, chainB(ab, a)] : [a]), [a, ab, abOn]);
}
