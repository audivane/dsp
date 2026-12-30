/**
 * The pinned browser Harmonics artifact for the demo's "Your music" mode.
 *
 * The wasm bytes and `manifest.json` in `src/assets/wasm/` are copied from
 * `dsp/dist/wasm` at commit `3598832cd02d6a5d5dc4c437165572bd9ab179ea`.
 * `harmonics.lock.json` is the small committed pin the app checks at load:
 * SHA-256 and size before compile, ABI 2 after instantiate, and the renderer
 * latency expected for each (system, rate).
 */

import lockJson from "../../assets/wasm/harmonics.lock.json";

export interface HarmonicsLock {
  readonly artifact: string;
  readonly commit: string;
  readonly sha256: string;
  readonly size: number;
  readonly abi: 2;
  readonly latency_frames: Readonly<Record<string, Readonly<Record<string, number>>>>;
}

export const HARMONICS_LOCK: HarmonicsLock = Object.freeze(JSON.parse(JSON.stringify(lockJson)) as HarmonicsLock);

export const HARMONICS_WASM_ABI_VERSION = 2 as const;
export const HARMONICS_WASM_BLOCK_FRAMES = 1024 as const;
export const HARMONICS_WASM_MAX_CHANNELS = 2 as const;
export const HARMONICS_WASM_RATES = Object.freeze([44_100, 48_000] as const);
export const HARMONICS_WASM_SYSTEMS = Object.freeze(Object.keys(HARMONICS_LOCK.latency_frames));
/** Phase 1 renders stock full drive; the wasm ABI has no drive control yet. */
export const HARMONICS_STOCK_DRIVE_DB = 0 as const;

export function isSupportedSystem(systemId: string): boolean {
  return Object.prototype.hasOwnProperty.call(HARMONICS_LOCK.latency_frames, systemId);
}

export function isSupportedRate(sampleRate: number): boolean {
  return (HARMONICS_WASM_RATES as readonly number[]).includes(sampleRate);
}

/** Manifest latency for (system, rate), or throws for an unadmitted pair. */
export function expectedLatencyFrames(systemId: string, sampleRate: number): number {
  const byRate = HARMONICS_LOCK.latency_frames[systemId];
  const latency = byRate?.[String(sampleRate)];
  if (!Number.isSafeInteger(latency) || latency === undefined || latency < 0) {
    throw new Error(
      `No pinned Harmonics latency for system ${JSON.stringify(systemId)} at ${String(sampleRate)} Hz`,
    );
  }
  return latency;
}
