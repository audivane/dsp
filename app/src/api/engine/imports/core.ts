// The core (non-audio) `audivane` host imports; index.ts merges these
// over its ENOSYS stubs.

import type { AudivaneImports, HostImportsContext } from "./types";

export function createCoreImports(ctx: HostImportsContext): Partial<AudivaneImports> {
  return {
    ipc_ready(tablePtr: number, count: number): void {
      ctx.post({ type: "ipc-ready", tablePtr: tablePtr >>> 0, count: count >>> 0 });
    },
    player_ready(tablePtr: number, count: number): void {
      ctx.post({ type: "player-ready", tablePtr: tablePtr >>> 0, count: count >>> 0 });
    },
    cpus(): number {
      return ctx.cpus >>> 0;
    },
    memory_max_bytes(): bigint {
      return BigInt(ctx.memoryMaxBytes);
    },
    devices_json(outPtr: number, cap: number): number {
      return ctx.rpc("devices_json", [outPtr >>> 0, cap >>> 0]) | 0;
    },
    device_set(idPtr: number, idLen: number): number {
      const id = ctx.readUtf8(idPtr >>> 0, idLen >>> 0);
      return ctx.rpc("device_set", [id]) | 0;
    },
  };
}
