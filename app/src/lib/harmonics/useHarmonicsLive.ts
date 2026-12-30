import { useEffect, useState } from "react";
import type { HarmonicsLive } from "../../api/types";
import { errorText } from "../../store/shared";
import { store } from "../../store/store";
import { liveHistory } from "./harmonicsLive";

/** How often the panel asks the engine for a frame, ms. */
export const POLL_MS = 250;

export type LiveFeed = { frame: HarmonicsLive | null; error: string | null; version: number };

/** The frame to show: during a blind test nothing live, whatever the last frame said. */
export const shownFrame = (live: LiveFeed, blind: boolean): HarmonicsLive | null => (blind ? (live.frame ? { ...live.frame, state: "hidden" } : null) : live.frame);

/**
 * The latest live frame, polled while `enabled` and the window is visible,
 * each new frame added to the session's history. `version` moves with the
 * history.
 */
export function useHarmonicsLive(enabled: boolean): LiveFeed {
  const st = store();
  const [frame, setFrame] = useState<HarmonicsLive | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [version, setVersion] = useState(0);
  useEffect(() => {
    if (!enabled) return;
    let alive = true;
    let busy = false;
    const tick = () => {
      if (busy || document.hidden) return;
      busy = true;
      st.harmonicsLive()
        .then((f) => {
          if (!alive) return;
          setFrame(f);
          setError(null);
          // Hidden (a blind test): nothing from before it stays either.
          if (f.state === "hidden") {
            liveHistory.clear();
            setVersion((v) => v + 1);
          } else if (liveHistory.push(f, Date.now())) setVersion((v) => v + 1);
        })
        .catch((e) => alive && setError(errorText(e)))
        .finally(() => {
          busy = false;
        });
    };
    tick();
    const id = setInterval(tick, POLL_MS);
    return () => {
      alive = false;
      clearInterval(id);
    };
  }, [enabled, st]);
  return { frame, error, version };
}
