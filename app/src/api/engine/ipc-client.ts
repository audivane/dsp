// Host side of the engine IPC table: one connection block (an SPSC pair of
// shared-memory byte rings) carrying newline-delimited JSON, the same wire
// protocol as the desktop control socket. Main thread only; never blocks.

import { DaemonError, ErrorCode } from "../transport";
import {
  IPC_B_GEN,
  IPC_B_IN_CAP,
  IPC_B_IN_PTR,
  IPC_B_IN_READ,
  IPC_B_IN_WRITE,
  IPC_B_MAGIC,
  IPC_B_OUT_CAP,
  IPC_B_OUT_PTR,
  IPC_B_OUT_READ,
  IPC_B_OUT_WRITE,
  IPC_B_STATE,
  IPC_B_VERSION,
  IPC_H_COUNT,
  IPC_H_DOORBELL,
  IPC_HEADER_WORDS,
  IPC_MAGIC,
  IPC_STATE_ACCEPTED,
  IPC_STATE_CLAIMED,
  IPC_STATE_ENGINE_CLOSED,
  IPC_STATE_FREE,
  IPC_STATE_HOST_CLOSED,
  IPC_VERSION,
  ipcBlockBase,
} from "./ipc-protocol";

export interface EngineIpcOptions {
  onEvent?: (event: unknown) => void;
  onClose?: (reason: string) => void;
  connectTimeoutMs?: number;
  /** Read/state poll interval when Atomics.waitAsync is unavailable. */
  pollMs?: number;
}

interface Pending {
  resolve: (value: unknown) => void;
  reject: (error: unknown) => void;
}

interface TableView {
  ctrl: Int32Array;
  base: number;
}

function disconnected(message: string): DaemonError {
  return new DaemonError(ErrorCode.DISCONNECTED, message);
}

function sleep(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

/** Wait until a shared i32 word differs from `expected` (or times out). */
function waitOnWord(ctrl: Int32Array, index: number, expected: number, timeoutMs: number, pollMs: number): Promise<void> {
  const waitAsync = (Atomics as unknown as {
    waitAsync?: (array: Int32Array, index: number, value: number, timeout?: number) => { async: boolean; value: unknown };
  }).waitAsync;
  if (typeof waitAsync === "function") {
    try {
      const r = waitAsync.call(Atomics, ctrl, index, expected, timeoutMs);
      if (r.async) return r.value as Promise<void>;
      return Promise.resolve();
    } catch {
      /* fall back to a timer */
    }
  }
  return sleep(Math.min(timeoutMs, pollMs));
}

function isPowerOfTwo(n: number): boolean {
  return n > 0 && n <= 0x80000000 && (n & (n - 1)) === 0;
}

/**
 * One host connection over the engine's shared-memory IPC table.
 *
 * Attach claims a free block (CAS state 0 -> 1), bumps its generation, rings
 * the doorbell, waits for the engine to accept it, then runs a reader pump on
 * the out ring. Requests are written as newline JSON into the in ring.
 */
export class EngineIpc {
  onEvent: (event: unknown) => void;
  onClose: (reason: string) => void;

  private readonly connectTimeoutMs: number;
  private readonly pollMs: number;
  private readonly encoder = new TextEncoder();
  private readonly decoder = new TextDecoder();

  private memory: WebAssembly.Memory | null = null;
  private tablePtr = 0;
  private count = 0;
  private blockIndex = -1;
  private inPtr = 0;
  private inCap = 0;
  private outPtr = 0;
  private outCap = 0;

  private active = false;
  private token = 0;
  private nextId = 1;
  private pending = new Map<number, Pending>();
  private writeChain: Promise<void> = Promise.resolve();
  private lineBuf: Uint8Array<ArrayBufferLike> = new Uint8Array(0);

  constructor(options: EngineIpcOptions = {}) {
    this.onEvent = options.onEvent ?? (() => undefined);
    this.onClose = options.onClose ?? (() => undefined);
    this.connectTimeoutMs = options.connectTimeoutMs ?? 10000;
    this.pollMs = options.pollMs ?? 4;
  }

  get isActive(): boolean {
    return this.active && this.blockIndex >= 0;
  }

  get block(): number {
    return this.blockIndex;
  }

  private table(memory: WebAssembly.Memory, tablePtr: number, count: number): Int32Array {
    const words = IPC_HEADER_WORDS + count * 16;
    return new Int32Array(memory.buffer, tablePtr, words);
  }

  private view(): TableView | null {
    const memory = this.memory;
    if (!memory || this.blockIndex < 0) return null;
    const ctrl = this.table(memory, this.tablePtr, this.count);
    return { ctrl, base: ipcBlockBase(this.blockIndex) };
  }

  /** Claim a block on `memory` at `tablePtr` and start reading replies and events. */
  async attach(memory: WebAssembly.Memory, tablePtr: number, count: number): Promise<void> {
    this.detach("Reattached to a new engine IPC table.");
    if (!Number.isInteger(tablePtr) || tablePtr < 0 || tablePtr % 4 !== 0) {
      throw new Error("Invalid engine IPC table pointer.");
    }
    if (!Number.isInteger(count) || count < 1) {
      throw new Error("The engine IPC table has no connection blocks.");
    }
    const wordBytes = (IPC_HEADER_WORDS + count * 16) * 4;
    if (tablePtr + wordBytes > memory.buffer.byteLength) {
      throw new Error("The engine IPC table lies outside the shared memory.");
    }
    const ctrl = this.table(memory, tablePtr, count);
    const headerCount = Atomics.load(ctrl, IPC_H_COUNT) >>> 0;
    if (headerCount !== count) {
      throw new Error(`The engine IPC table header says ${headerCount} blocks, expected ${count}.`);
    }

    const deadline = Date.now() + this.connectTimeoutMs;
    let index = -1;
    let base = 0;
    for (;;) {
      for (let i = 0; i < count; i++) {
        const b = ipcBlockBase(i);
        if (Atomics.load(ctrl, b + IPC_B_MAGIC) !== IPC_MAGIC) continue;
        if (Atomics.load(ctrl, b + IPC_B_VERSION) !== IPC_VERSION) continue;
        if (Atomics.load(ctrl, b + IPC_B_STATE) !== IPC_STATE_FREE) continue;
        if (Atomics.compareExchange(ctrl, b + IPC_B_STATE, IPC_STATE_FREE, IPC_STATE_CLAIMED) === IPC_STATE_FREE) {
          index = i;
          base = b;
          break;
        }
      }
      if (index >= 0) break;
      if (Date.now() >= deadline) {
        throw new Error("Timed out waiting for a free engine IPC connection block.");
      }
      await sleep(2);
    }

    Atomics.add(ctrl, base + IPC_B_GEN, 1);
    Atomics.add(ctrl, IPC_H_DOORBELL, 1);
    Atomics.notify(ctrl, IPC_H_DOORBELL);

    try {
      for (;;) {
        const st = Atomics.load(ctrl, base + IPC_B_STATE);
        if (st === IPC_STATE_ACCEPTED) break;
        if (st !== IPC_STATE_CLAIMED) {
          throw new Error("The engine refused the IPC connection.");
        }
        if (Date.now() >= deadline) {
          throw new Error("Timed out waiting for the engine to accept the IPC connection.");
        }
        await waitOnWord(ctrl, base + IPC_B_STATE, st, 25, this.pollMs);
      }

      const inPtr = Atomics.load(ctrl, base + IPC_B_IN_PTR) >>> 0;
      const inCap = Atomics.load(ctrl, base + IPC_B_IN_CAP) >>> 0;
      const outPtr = Atomics.load(ctrl, base + IPC_B_OUT_PTR) >>> 0;
      const outCap = Atomics.load(ctrl, base + IPC_B_OUT_CAP) >>> 0;
      const bytes = memory.buffer.byteLength;
      if (!isPowerOfTwo(inCap) || !isPowerOfTwo(outCap) || inPtr + inCap > bytes || outPtr + outCap > bytes) {
        throw new Error("The engine IPC block has an invalid ring layout.");
      }

      this.memory = memory;
      this.tablePtr = tablePtr;
      this.count = count;
      this.blockIndex = index;
      this.inPtr = inPtr;
      this.inCap = inCap;
      this.outPtr = outPtr;
      this.outCap = outCap;
      this.lineBuf = new Uint8Array(0);
      this.writeChain = Promise.resolve();
      this.active = true;
      this.token++;
      void this.pump(this.token);
    } catch (e) {
      try {
        const st = Atomics.load(ctrl, base + IPC_B_STATE);
        if (st === IPC_STATE_CLAIMED || st === IPC_STATE_ACCEPTED) {
          Atomics.store(ctrl, base + IPC_B_STATE, IPC_STATE_HOST_CLOSED);
        }
        Atomics.add(ctrl, IPC_H_DOORBELL, 1);
        Atomics.notify(ctrl, IPC_H_DOORBELL);
      } catch {
        /* memory gone */
      }
      this.resetConnection();
      throw e;
    }
  }

  /** Send one protocol request and resolve with its `ok` value. */
  request(method: string, params?: unknown): Promise<unknown> {
    if (!this.active || this.blockIndex < 0) {
      return Promise.reject(disconnected("The engine is not connected."));
    }
    const token = this.token;
    const id = this.nextId++;
    const request: Record<string, unknown> = { id, method };
    if (params !== undefined) request.params = params;
    const bytes = this.encoder.encode(`${JSON.stringify(request)}\n`);
    let entry: Pending | null = null;
    const promise = new Promise<unknown>((resolve, reject) => {
      entry = { resolve, reject };
      this.pending.set(id, entry);
    });
    const written = this.writeChain.then(() => this.writeRaw(bytes, token));
    this.writeChain = written.catch(() => undefined);
    written.catch((e: unknown) => {
      const current = this.pending.get(id);
      if (current && current === entry) {
        this.pending.delete(id);
        current.reject(disconnected(e instanceof Error ? e.message : String(e)));
      }
    });
    return promise;
  }

  /** Send one newline JSON message without a request id (the player channel). */
  send(message: unknown): void {
    if (!this.active || this.blockIndex < 0) return;
    const token = this.token;
    const bytes = this.encoder.encode(`${JSON.stringify(message)}\n`);
    const written = this.writeChain.then(() => this.writeRaw(bytes, token));
    this.writeChain = written.catch(() => undefined);
  }

  /** Close the connection (state 3 + doorbell); rejected pending calls get DISCONNECTED. */
  close(): void {
    if (!this.memory || this.blockIndex < 0) {
      this.detach("The engine connection was closed.");
      return;
    }
    const memory = this.memory;
    const tablePtr = this.tablePtr;
    const count = this.count;
    const index = this.blockIndex;
    const reason = "The engine connection was closed.";
    this.active = false;
    this.token++;
    this.rejectPending(reason);

    try {
      const ctrl = this.table(memory, tablePtr, count);
      const base = ipcBlockBase(index);
      const st = Atomics.load(ctrl, base + IPC_B_STATE);
      if (st === IPC_STATE_CLAIMED || st === IPC_STATE_ACCEPTED) {
        Atomics.store(ctrl, base + IPC_B_STATE, IPC_STATE_HOST_CLOSED);
      }
      Atomics.add(ctrl, IPC_H_DOORBELL, 1);
      Atomics.notify(ctrl, IPC_H_DOORBELL);
    } catch {
      /* memory gone */
    }
    this.resetConnection();
  }

  /** Forget the connection without touching the table (engine crashed/restarted). */
  detach(reason = "The engine stopped."): void {
    if (this.active || this.blockIndex >= 0) {
      this.active = false;
      this.token++;
      this.rejectPending(reason);
    }
    this.resetConnection();
  }

  private resetConnection(): void {
    this.memory = null;
    this.tablePtr = 0;
    this.count = 0;
    this.blockIndex = -1;
    this.inPtr = 0;
    this.inCap = 0;
    this.outPtr = 0;
    this.outCap = 0;
    this.lineBuf = new Uint8Array(0);
    this.writeChain = Promise.resolve();
  }

  private rejectPending(message: string): void {
    if (this.pending.size === 0) return;
    const all = [...this.pending.values()];
    this.pending.clear();
    for (const p of all) p.reject(disconnected(message));
  }

  private handleRemoteClose(reason: string): void {
    if (!this.active) return;
    this.active = false;
    this.token++;
    this.rejectPending(reason);
    this.memory = null;
    this.blockIndex = -1;
    try {
      this.onClose(reason);
    } catch {
      /* listener failed */
    }
  }

  private async writeRaw(bytes: Uint8Array, token: number): Promise<void> {
    let off = 0;
    while (off < bytes.length) {
      if (!this.active || token !== this.token) throw new Error("The engine connection was closed.");
      const view = this.view();
      if (!view) throw new Error("The engine connection was closed.");
      const { ctrl, base } = view;
      const w = Atomics.load(ctrl, base + IPC_B_IN_WRITE) >>> 0;
      const r = Atomics.load(ctrl, base + IPC_B_IN_READ) >>> 0;
      const used = (w - r) >>> 0;
      const space = this.inCap - used;
      if (space === 0) {
        await waitOnWord(ctrl, base + IPC_B_IN_READ, r, 100, this.pollMs);
        continue;
      }
      const n = Math.min(space, bytes.length - off);
      const ring = new Uint8Array(this.memory!.buffer, this.inPtr, this.inCap);
      const start = w & (this.inCap - 1);
      const first = Math.min(n, this.inCap - start);
      ring.set(bytes.subarray(off, off + first), start);
      if (n > first) ring.set(bytes.subarray(off + first, off + n), 0);
      const next = (w + n) >>> 0;
      Atomics.store(ctrl, base + IPC_B_IN_WRITE, next | 0);
      Atomics.notify(ctrl, base + IPC_B_IN_WRITE, 1);
      off += n;
    }
  }

  private async pump(token: number): Promise<void> {
    while (this.active && token === this.token) {
      const memory = this.memory;
      if (!memory) return;
      let ctrl: Int32Array;
      let base: number;
      try {
        const view = this.view();
        if (!view) return;
        ctrl = view.ctrl;
        base = view.base;
      } catch {
        return;
      }
      const state = Atomics.load(ctrl, base + IPC_B_STATE);
      if (state === IPC_STATE_ENGINE_CLOSED || state === IPC_STATE_HOST_CLOSED || state === IPC_STATE_FREE) {
        this.handleRemoteClose("The engine closed the connection.");
        return;
      }
      const w = Atomics.load(ctrl, base + IPC_B_OUT_WRITE) >>> 0;
      const r = Atomics.load(ctrl, base + IPC_B_OUT_READ) >>> 0;
      const avail = (w - r) >>> 0;
      if (avail > 0) {
        const take = Math.min(avail, 65536);
        let chunk: Uint8Array;
        try {
          const ring = new Uint8Array(memory.buffer, this.outPtr, this.outCap);
          const start = r & (this.outCap - 1);
          const first = Math.min(take, this.outCap - start);
          chunk = new Uint8Array(take);
          chunk.set(ring.subarray(start, start + first), 0);
          if (take > first) chunk.set(ring.subarray(0, take - first), first);
        } catch {
          return;
        }
        const next = (r + take) >>> 0;
        Atomics.store(ctrl, base + IPC_B_OUT_READ, next | 0);
        Atomics.notify(ctrl, base + IPC_B_OUT_READ, 1);
        this.consume(chunk);
        if (!this.active || token !== this.token) return;
        continue;
      }
      await waitOnWord(ctrl, base + IPC_B_OUT_WRITE, w, 100, this.pollMs);
    }
  }

  private consume(chunk: Uint8Array): void {
    let data: Uint8Array;
    if (this.lineBuf.length === 0) {
      data = chunk;
    } else {
      data = new Uint8Array(this.lineBuf.length + chunk.length);
      data.set(this.lineBuf, 0);
      data.set(chunk, this.lineBuf.length);
    }
    let start = 0;
    for (let i = 0; i < data.length; i++) {
      if (data[i] !== 0x0a) continue;
      const line = data.subarray(start, i);
      if (line.length > 0) this.handleLine(line);
      start = i + 1;
    }
    if (start >= data.length) {
      this.lineBuf = new Uint8Array(0);
    } else if (start === 0) {
      this.lineBuf = data;
    } else {
      this.lineBuf = data.slice(start);
    }
  }

  private handleLine(bytes: Uint8Array): void {
    let end = bytes.length;
    if (end > 0 && bytes[end - 1] === 0x0d) end--;
    let text: string;
    try {
      text = this.decoder.decode(bytes.subarray(0, end));
    } catch {
      return;
    }
    if (text.trim().length === 0) return;
    let msg: unknown;
    try {
      msg = JSON.parse(text);
    } catch {
      return;
    }
    if (!msg || typeof msg !== "object") return;
    const obj = msg as Record<string, unknown>;
    if (typeof obj.id === "number") {
      const pending = this.pending.get(obj.id);
      if (!pending) return;
      this.pending.delete(obj.id);
      if ("ok" in obj) {
        pending.resolve(obj.ok ?? null);
        return;
      }
      if ("error" in obj && obj.error && typeof obj.error === "object") {
        const err = obj.error as Record<string, unknown>;
        const rawCode = typeof err.code === "number" && Number.isInteger(err.code) ? err.code : ErrorCode.INTERNAL;
        if (rawCode === 5) {
          pending.reject(new DaemonError(ErrorCode.SUPERSEDED, "Superseded by a newer measurement."));
          return;
        }
        const message = typeof err.message === "string" ? err.message : "error";
        pending.reject(new DaemonError(rawCode, message));
        return;
      }
      pending.resolve(null);
      return;
    }
    if (typeof obj.event === "string") {
      try {
        this.onEvent(obj);
      } catch {
        /* listener failed */
      }
    }
  }
}
