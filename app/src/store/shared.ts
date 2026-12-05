// Small helpers shared by the store and its slices (split from store.ts).

import { DaemonError, ErrorCode } from "../api/transport";
import type { EngineConfig } from "../api/types";
import type { AppState, StageId } from "./types";

export const STAGE_NAME: Record<StageId, string> = {
  dc_block: "DC block",
  pitch: "Pitch",
  crossfeed: "Stereo image",
  harmonics: "Harmonics",
  limiter: "Limiter",
};

/** What a config change must leave alone for a blind run to stand. */
export function blindFingerprint(cfg: EngineConfig): string {
  return JSON.stringify([cfg.chain, cfg.ab, cfg.dsp_enabled, cfg.device, cfg.rate]);
}

export const UI_KEY = "avdsp-ui";

export function loadUi(): Partial<Pick<AppState, "view" | "autoPreamp" | "overlayRef">> {
  try {
    const raw = localStorage.getItem(UI_KEY);
    return raw ? (JSON.parse(raw) as Partial<AppState>) : {};
  } catch {
    return {};
  }
}

/** Settings a stage had before it was turned off. Kept in memory too, so
 *  a stage still comes back as it was where storage is unavailable. */
const stashMemory = new Map<string, string>();

/** Forget every remembered setting (tests: each store starts fresh). */
export function clearStash(): void {
  for (const key of stashMemory.keys()) {
    try {
      localStorage.removeItem("avdsp-stash-" + key);
    } catch {
      /* storage unavailable */
    }
  }
  stashMemory.clear();
}

export function stash<T>(key: string, value?: T): T | null {
  if (value === undefined) {
    let raw: string | null = null;
    try {
      raw = localStorage.getItem("avdsp-stash-" + key);
    } catch {
      /* storage unavailable */
    }
    raw ??= stashMemory.get(key) ?? null;
    return raw ? (JSON.parse(raw) as T) : null;
  }
  stashMemory.set(key, JSON.stringify(value));
  try {
    localStorage.setItem("avdsp-stash-" + key, JSON.stringify(value));
  } catch {
    /* storage unavailable */
  }
  return null;
}

/** Daemon error → one plain sentence. */
export function errorText(e: unknown): string {
  if (e instanceof DaemonError) {
    if (e.code === ErrorCode.DISCONNECTED) return "The engine is not reachable.";
    if (e.code === ErrorCode.TIMEOUT) return "The engine did not answer in time.";
    const m = e.message.trim();
    return m ? m.charAt(0).toUpperCase() + m.slice(1).replace(/\.?$/, ".") : "The engine refused the change.";
  }
  return e instanceof Error ? e.message : "Something went wrong.";
}

export const EQ_INTERVAL_MS = 40; // ~25 Hz while dragging
export const VOLUME_INTERVAL_MS = 40;
