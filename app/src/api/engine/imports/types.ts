// Typed host imports in the wasm module's `audivane` namespace.

export interface AudivaneImports {
  ipc_ready(tablePtr: number, count: number): void;
  player_ready(tablePtr: number, count: number): void;
  audio_open(headerPtr: number, rate: number, channels: number): number;
  audio_close(headerPtr: number): void;
  audio_latency_frames(): number;
  devices_json(outPtr: number, cap: number): number;
  device_set(idPtr: number, idLen: number): number;
  cpus(): number;
  memory_max_bytes(): bigint;
}

export type HostRpcName = string;

export interface HostImportsContext {
  memory: WebAssembly.Memory;
  cpus: number;
  memoryMaxBytes: number;
  /** Post a message to the page main thread over this worker's control port. */
  post(msg: unknown): void;
  /** Block this engine worker while the main thread answers (i32 result). */
  rpc(name: HostRpcName, args: Array<number | string>): number;
  /** Copy UTF-8 bytes out of the module's memory. */
  readUtf8(ptr: number, len: number): string;
}

export const ENOSYS = -38;
