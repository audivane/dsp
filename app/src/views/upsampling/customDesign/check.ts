// The live `check_design` of the design on screen: the request, its debounce
// and the state the panels show (errors, plans, advice).

import { useEffect, useRef, useState } from "react";
import type { DesignCheck, FilterDesign, RateTarget } from "../../../api/types";
import { designKey } from "../../../lib/upsampling/filterDesign";
import { errorText } from "../../../store/shared";
import { store, useApp } from "../../../store/store";

export interface CheckState {
  check: DesignCheck | null;
  /** A newer check is on its way (the shown one may be stale). */
  pending: boolean;
  /** The check itself failed (not a refusal of the design). */
  failed: string | null;
}

/** `check_design` on the shown design, debounced, the latest one kept. */
export function useDesignCheck(design: FilterDesign | null, target: RateTarget, ratesKey: string): CheckState {
  const supported = useApp((s) => s.caps.designs) !== false;
  const key = design && target !== "off" && supported ? `${designKey(design)}|${JSON.stringify(target)}|${ratesKey}` : "";
  const [state, setState] = useState<{ key: string; check: DesignCheck | null; failed: string | null }>({ key: "", check: null, failed: null });
  const seq = useRef(0);
  const now = useRef({ design, target });
  now.current = { design, target };
  // A check that failed (it timed out behind a long build, say) is made
  // again once the build is done.
  const builds = useApp((s) => s.upsBuilds);
  const [retry, setRetry] = useState(0);
  const failedNow = state.failed !== null;
  useEffect(() => {
    if (failedNow) setRetry((n) => n + 1);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [builds]);
  useEffect(() => {
    if (!key) return;
    const n = ++seq.current;
    const timer = setTimeout(() => {
      const { design: d, target: t } = now.current;
      if (!d) return;
      store()
        .checkDesign(d, t)
        .then((check) => n === seq.current && setState({ key, check, failed: null }))
        .catch((e: unknown) => n === seq.current && setState({ key, check: null, failed: errorText(e) }));
    }, 150);
    return () => clearTimeout(timer);
  }, [key, retry]);
  if (!key) return { check: null, pending: false, failed: null };
  return { check: state.check, pending: state.key !== key, failed: state.key === key ? state.failed : null };
}
