// The wasm module's `audivane` imports: ENOSYS stubs for anything not
// wired up, overridden by the audio imports (audio.ts) and the core ones
// (core.ts: ipc/player readiness, devices, cpus, memory).

import { createAudivaneImports as createAudioImports } from "./audio";
import { createCoreImports } from "./core";
import { ENOSYS, type AudivaneImports, type HostImportsContext } from "./types";

export function createAudivaneImports(ctx: HostImportsContext): AudivaneImports {
  const merged: AudivaneImports = {
    ipc_ready: () => undefined,
    player_ready: () => undefined,
    audio_open: () => ENOSYS,
    audio_close: (() => ENOSYS) as (headerPtr: number) => void,
    audio_latency_frames: () => ENOSYS,
    devices_json: () => ENOSYS,
    device_set: () => ENOSYS,
    cpus: () => 1,
    memory_max_bytes: () => 0n,
  };
  Object.assign(merged, createAudioImports(ctx), createCoreImports(ctx));
  return merged;
}
