import { useEffect, useMemo, useState } from "react";
import type { EngineConfig, FollowerLimit } from "../../api/types";
import { liveFollowers, validFollowerLimit } from "../../lib/device/followers";
import { store, useApp } from "../../store/store";

/**
 * What the engine's estimate depends on: the outputs in use, their chains,
 * the rates and whether DSP is on (off, it prices clock correction only).
 * Levels, mutes, trims and parked devices leave it alone.
 */
export function followerAdviceKey(cfg: EngineConfig): string {
  const { outputs, chain, ab, rate, varispeed, quantum, calibration, dsp_enabled } = cfg;
  const live = liveFollowers(outputs).map((f) => [f.output_id ?? null, f.device, f.chain_patch ?? null, f.output_channels ?? null]);
  return JSON.stringify([outputs.max_followers, live, chain, ab ?? null, rate.allowed_rates, varispeed.enabled, quantum ?? null, calibration ?? null, dsp_enabled]);
}

/** A suggestion worth showing: a smaller limit than the outputs in use (0 counts). */
export function adviceBelowUsage(cfg: EngineConfig, advice: number | undefined): advice is number {
  return validFollowerLimit(advice) && advice < liveFollowers(cfg.outputs).length;
}

/**
 * The engine's suggested limit for the Device page, shared by “Also play on”
 * and Advanced. One request per relevant configuration change, after a
 * short pause so slider edits coalesce, never per status tick. A reply for
 * an older configuration or connection is dropped.
 */
export function useFollowerAdvice(active: boolean): number | undefined {
  const cfg = useApp((s) => s.config);
  const connected = useApp((s) => s.conn === "up");
  const epoch = useApp((s) => s.connEpoch);
  const limit = cfg?.outputs?.max_followers;
  const base = useMemo(() => (cfg && validFollowerLimit(cfg.outputs?.max_followers) && liveFollowers(cfg.outputs).length ? followerAdviceKey(cfg) : null), [cfg]);
  const key = active && connected && base !== null ? `${epoch}:${base}` : null;
  const [answer, setAnswer] = useState<{ key: string; value?: number } | null>(null);
  useEffect(() => {
    if (key === null) return;
    let current = true;
    const timer = setTimeout(() => {
      void store().call<FollowerLimit>("get_follower_limit").then((reply) => {
        if (current && reply.max_followers === limit) setAnswer({ key, value: reply.suggested_max_followers });
      }, () => {
        // Advice is optional. The setting still works if the estimate fails.
        if (current) setAnswer(null);
      });
    }, 150);
    return () => {
      current = false;
      clearTimeout(timer);
    };
  }, [key, limit]);
  return key !== null && answer?.key === key ? answer.value : undefined;
}
