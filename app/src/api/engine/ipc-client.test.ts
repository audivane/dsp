// EngineIpc against a fake engine in TS implementing the shared-memory ring
// contract: wrap-around counters, partial lines, close, reconnect, events.

import { afterEach, describe, expect, it } from "vitest";
import { DaemonError, ErrorCode } from "../transport";
import { EngineIpc } from "./ipc-client";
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

type Reply = { ok?: unknown; error?: { code: number; message: string } } | null;

interface Session {
  inBuf: Uint8Array;
  outQueue: Uint8Array[];
}

interface FakeOptions {
  count?: number;
  cap?: number;
  countersNearWrap?: boolean;
  outChunkSize?: number;
  handler?: (request: { id: number; method: string; params?: unknown }) => Reply;
}

class FakeEngine {
  readonly buffer = new SharedArrayBuffer(65536);
  readonly ctrl: Int32Array;
  readonly memory: WebAssembly.Memory;
  readonly tablePtr = 0;
  readonly count: number;
  readonly cap: number;
  readonly outChunkSize: number;
  readonly workerBytes = 512;
  private sessions = new Map<number, Session>();
  private timer: ReturnType<typeof setInterval>;
  private handler: NonNullable<FakeOptions["handler"]>;
  rejectedCalls = 0;

  constructor(opts: FakeOptions = {}) {
    this.count = opts.count ?? 4;
    this.cap = opts.cap ?? 64;
    this.outChunkSize = opts.outChunkSize ?? 64;
    this.ctrl = new Int32Array(this.buffer, 0, IPC_HEADER_WORDS + this.count * 16);
    this.memory = { buffer: this.buffer } as unknown as WebAssembly.Memory;
    Atomics.store(this.ctrl, IPC_H_COUNT, this.count);
    Atomics.store(this.ctrl, IPC_H_DOORBELL, 0);
    const counters = opts.countersNearWrap ? 0xfffffff0 : 0;
    for (let i = 0; i < this.count; i++) {
      const base = ipcBlockBase(i);
      const inPtr = this.workerBytes + i * 2 * this.cap;
      const outPtr = inPtr + this.cap;
      this.ctrl[base + IPC_B_MAGIC] = IPC_MAGIC;
      this.ctrl[base + IPC_B_VERSION] = IPC_VERSION;
      this.ctrl[base + IPC_B_STATE] = IPC_STATE_FREE;
      this.ctrl[base + IPC_B_IN_PTR] = inPtr;
      this.ctrl[base + IPC_B_IN_CAP] = this.cap;
      this.ctrl[base + IPC_B_OUT_PTR] = outPtr;
      this.ctrl[base + IPC_B_OUT_CAP] = this.cap;
      this.ctrl[base + IPC_B_IN_WRITE] = counters | 0;
      this.ctrl[base + IPC_B_IN_READ] = counters | 0;
      this.ctrl[base + IPC_B_OUT_WRITE] = counters | 0;
      this.ctrl[base + IPC_B_OUT_READ] = counters | 0;
      this.ctrl[base + IPC_B_GEN] = 0;
    }
    this.handler =
      opts.handler ??
      ((req) => {
        if (req.method === "echo") return { ok: req.params ?? null };
        if (req.method === "fail") return { error: { code: ErrorCode.INVALID_PARAMS, message: "bad params" } };
        if (req.method === "superseded") return { error: { code: 5, message: "Superseded" } };
        if (req.method === "silent") return null;
        return { ok: { method: req.method } };
      });
    this.timer = setInterval(() => this.tick(), 1);
  }

  stop() {
    clearInterval(this.timer);
  }

  emitEvent(event: unknown) {
    const line = `${JSON.stringify(event)}\n`;
    const bytes = new TextEncoder().encode(line);
    for (const s of this.sessions.values()) s.outQueue.push(bytes);
  }

  emitRaw(text: string) {
    const bytes = new TextEncoder().encode(text);
    for (const s of this.sessions.values()) s.outQueue.push(bytes);
  }

  engineClose(index = 0) {
    const base = ipcBlockBase(index);
    Atomics.store(this.ctrl, base + IPC_B_STATE, IPC_STATE_ENGINE_CLOSED);
    Atomics.notify(this.ctrl, base + IPC_B_OUT_WRITE, 1);
    this.sessions.delete(index);
  }

  private readBytes(ptr: number, from: number, len: number): Uint8Array {
    const ring = new Uint8Array(this.buffer, ptr, this.cap);
    const start = from & (this.cap - 1);
    const first = Math.min(len, this.cap - start);
    const out = new Uint8Array(len);
    out.set(ring.subarray(start, start + first), 0);
    if (len > first) out.set(ring.subarray(0, len - first), first);
    return out;
  }

  private writeBytes(ptr: number, at: number, bytes: Uint8Array) {
    const ring = new Uint8Array(this.buffer, ptr, this.cap);
    const start = at & (this.cap - 1);
    const first = Math.min(bytes.length, this.cap - start);
    ring.set(bytes.subarray(0, first), start);
    if (bytes.length > first) ring.set(bytes.subarray(first), 0);
  }

  private queueReply(session: Session, request: { id: number; method: string; params?: unknown }) {
    const reply = this.handler(request);
    if (!reply) return;
    session.outQueue.push(new TextEncoder().encode(`${JSON.stringify({ id: request.id, ...reply })}\n`));
  }

  private handleInput(index: number, session: Session) {
    const base = ipcBlockBase(index);
    const w = Atomics.load(this.ctrl, base + IPC_B_IN_WRITE) >>> 0;
    const r = Atomics.load(this.ctrl, base + IPC_B_IN_READ) >>> 0;
    const avail = (w - r) >>> 0;
    if (avail === 0) return;
    const chunk = this.readBytes(Atomics.load(this.ctrl, base + IPC_B_IN_PTR) >>> 0, r, avail);
    Atomics.store(this.ctrl, base + IPC_B_IN_READ, (w | 0));
    Atomics.notify(this.ctrl, base + IPC_B_IN_READ, 1);
    const merged = new Uint8Array(session.inBuf.length + chunk.length);
    merged.set(session.inBuf, 0);
    merged.set(chunk, session.inBuf.length);
    session.inBuf = merged;
    for (;;) {
      const nl = session.inBuf.indexOf(0x0a);
      if (nl < 0) break;
      const line = new TextDecoder().decode(session.inBuf.subarray(0, nl));
      session.inBuf = session.inBuf.slice(nl + 1);
      if (!line.trim()) continue;
      try {
        this.queueReply(session, JSON.parse(line));
      } catch {
        this.rejectedCalls++;
      }
    }
  }

  private flushOutput(index: number, session: Session) {
    if (session.outQueue.length === 0) return;
    const base = ipcBlockBase(index);
    const w = Atomics.load(this.ctrl, base + IPC_B_OUT_WRITE) >>> 0;
    const r = Atomics.load(this.ctrl, base + IPC_B_OUT_READ) >>> 0;
    const used = (w - r) >>> 0;
    const space = this.cap - used;
    if (space === 0) return;
    const chunk = session.outQueue[0];
    const take = Math.min(space, chunk.length, this.outChunkSize);
    const part = chunk.subarray(0, take);
    this.writeBytes(Atomics.load(this.ctrl, base + IPC_B_OUT_PTR) >>> 0, w, part);
    const next = (w + take) >>> 0;
    Atomics.store(this.ctrl, base + IPC_B_OUT_WRITE, next | 0);
    Atomics.notify(this.ctrl, base + IPC_B_OUT_WRITE, 1);
    if (take === chunk.length) session.outQueue.shift();
    else session.outQueue[0] = chunk.slice(take);
  }

  tick() {
    for (let i = 0; i < this.count; i++) {
      const base = ipcBlockBase(i);
      const state = Atomics.load(this.ctrl, base + IPC_B_STATE);
      if (state === IPC_STATE_CLAIMED && !this.sessions.has(i)) {
        Atomics.store(this.ctrl, base + IPC_B_STATE, IPC_STATE_ACCEPTED);
        Atomics.notify(this.ctrl, base + IPC_B_STATE, 1);
        this.sessions.set(i, { inBuf: new Uint8Array(0), outQueue: [] });
      }
      if (state === IPC_STATE_HOST_CLOSED) {
        this.sessions.delete(i);
        Atomics.store(this.ctrl, base + IPC_B_STATE, IPC_STATE_FREE);
        Atomics.store(this.ctrl, base + IPC_B_IN_WRITE, 0);
        Atomics.store(this.ctrl, base + IPC_B_IN_READ, 0);
        Atomics.store(this.ctrl, base + IPC_B_OUT_WRITE, 0);
        Atomics.store(this.ctrl, base + IPC_B_OUT_READ, 0);
        Atomics.notify(this.ctrl, base + IPC_B_STATE, 1);
        continue;
      }
      if (state !== IPC_STATE_ACCEPTED) continue;
      const session = this.sessions.get(i);
      if (!session) continue;
      this.handleInput(i, session);
      this.flushOutput(i, session);
    }
  }
}

const engines: FakeEngine[] = [];
function makeEngine(opts: FakeOptions = {}): FakeEngine {
  const e = new FakeEngine(opts);
  engines.push(e);
  return e;
}

afterEach(() => {
  for (const e of engines.splice(0)) e.stop();
});

const delay = (ms: number) => new Promise((r) => setTimeout(r, ms));

describe("EngineIpc", () => {
  it("matches replies by id and decodes events with partial lines", async () => {
    const engine = makeEngine({ outChunkSize: 5 });
    const events: unknown[] = [];
    const ipc = new EngineIpc({ onEvent: (e) => events.push(e) });
    await ipc.attach(engine.memory, engine.tablePtr, engine.count);
    const a = ipc.request("echo", { n: 1 });
    const b = ipc.request("status");
    expect(await b).toEqual({ method: "status" });
    expect(await a).toEqual({ n: 1 });
    engine.emitEvent({ event: "status", data: { version: "test" } });
    engine.emitRaw('{"event":"meters","data":{"l":1');
    await delay(15);
    engine.emitRaw(',"r":2}}\n');
    await delay(30);
    expect(events).toContainEqual({ event: "status", data: { version: "test" } });
    expect(events).toContainEqual({ event: "meters", data: { l: 1, r: 2 } });
    ipc.close();
  });

  it("handles large messages and u32 counter wrap-around", async () => {
    const engine = makeEngine({ cap: 64, countersNearWrap: true, outChunkSize: 1000 });
    const ipc = new EngineIpc({ onEvent: () => undefined });
    await ipc.attach(engine.memory, engine.tablePtr, engine.count);
    const payload = "wrap-".repeat(80); // 400 bytes, much larger than the 64-byte rings
    expect(await ipc.request("echo", { payload })).toEqual({ payload });
    for (let i = 0; i < 20; i++) {
      expect(await ipc.request("echo", { i })).toEqual({ i });
    }
    ipc.close();
  });

  it("maps daemon errors and superseded code", async () => {
    const engine = makeEngine();
    const ipc = new EngineIpc();
    await ipc.attach(engine.memory, engine.tablePtr, engine.count);
    const err = (await ipc.request("fail").catch((e: unknown) => e)) as DaemonError;
    expect(err).toBeInstanceOf(DaemonError);
    expect(err.code).toBe(ErrorCode.INVALID_PARAMS);
    expect(err.message).toBe("bad params");
    const sup = (await ipc.request("superseded").catch((e: unknown) => e)) as DaemonError;
    expect(sup.code).toBe(ErrorCode.SUPERSEDED);
    ipc.close();
  });

  it("rejects pending calls on close and reconnects on a freed block", async () => {
    const engine = makeEngine();
    const ipc = new EngineIpc();
    await ipc.attach(engine.memory, engine.tablePtr, engine.count);
    const firstBlock = ipc.block;
    const pending = ipc.request("silent");
    ipc.close();
    await expect(pending).rejects.toMatchObject({ code: ErrorCode.DISCONNECTED });
    expect(ipc.isActive).toBe(false);
    await delay(10);
    await ipc.attach(engine.memory, engine.tablePtr, engine.count);
    expect(ipc.block).toBe(firstBlock);
    expect(await ipc.request("echo", { again: true })).toEqual({ again: true });
    ipc.close();
  });

  it("notices an engine-closed connection and reconnects on another block", async () => {
    const engine = makeEngine();
    const ipc = new EngineIpc();
    await ipc.attach(engine.memory, engine.tablePtr, engine.count);
    const firstBlock = ipc.block;
    const pending = ipc.request("silent");
    const closed = new Promise<string>((resolve) => {
      ipc.onClose = (reason) => resolve(reason);
    });
    await delay(5);
    engine.engineClose(firstBlock);
    expect(await closed).toMatch(/closed/i);
    await expect(pending).rejects.toMatchObject({ code: ErrorCode.DISCONNECTED });
    expect(ipc.isActive).toBe(false);
    await ipc.attach(engine.memory, engine.tablePtr, engine.count);
    expect(ipc.block).not.toBe(firstBlock);
    expect(await ipc.request("echo", { reconnected: 1 })).toEqual({ reconnected: 1 });
    ipc.close();
  });

  it("reconnects to a fresh engine table after the old memory is gone", async () => {
    const first = makeEngine();
    const ipc = new EngineIpc();
    await ipc.attach(first.memory, first.tablePtr, first.count);
    expect(await ipc.request("echo", { old: 1 })).toEqual({ old: 1 });
    const pending = ipc.request("silent");
    ipc.detach("engine restarted");
    await expect(pending).rejects.toMatchObject({ code: ErrorCode.DISCONNECTED });
    const second = makeEngine({ countersNearWrap: true });
    await ipc.attach(second.memory, second.tablePtr, second.count);
    expect(await ipc.request("echo", { fresh: 2 })).toEqual({ fresh: 2 });
    ipc.close();
  });
});
