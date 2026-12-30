// Main-thread client for the dedicated I/O worker: engine file requests use
// shared-memory slots, while pickers, overlays and music mounting use these
// request/ack messages.

import { IO_CTRL_WORDS, IO_FREE_WORD } from "./io-protocol";

export interface HostDirEntry {
  name: string;
  kind: string;
}

interface Pending {
  resolve: (value: any) => void;
  reject: (error: Error) => void;
}

export class IoHost {
  readonly ioCtrlSab: SharedArrayBuffer;
  worker: Worker | null = null;
  private readyPromise: Promise<void> | null = null;
  private resolveReady: (() => void) | null = null;
  private rejectReady: ((e: Error) => void) | null = null;
  private pending = new Map<number, Pending>();
  private nextId = 1;
  backend = "unknown";
  opfsError = "";

  constructor() {
    this.ioCtrlSab = new SharedArrayBuffer(IO_CTRL_WORDS * 4);
    Atomics.store(new Int32Array(this.ioCtrlSab), IO_FREE_WORD, 0);
  }

  start(): Promise<void> {
    if (this.readyPromise) return this.readyPromise;
    this.readyPromise = new Promise<void>((resolve, reject) => {
      this.resolveReady = resolve;
      this.rejectReady = reject;
    });
    const worker = new Worker(new URL("./io-worker.ts", import.meta.url), { type: "module" });
    this.worker = worker;
    worker.onmessage = (ev: MessageEvent) => {
      const msg = ev.data;
      if (!msg) return;
      if (msg.type === "ready") {
        this.backend = String(msg.backend ?? "unknown");
        this.opfsError = String(msg.opfsError ?? "");
        if (msg.error) {
          const err = new Error(`The engine storage could not start: ${msg.error}`);
          const rej = this.rejectReady;
          this.rejectReady = null;
          this.resolveReady = null;
          rej?.(err);
          return;
        }
        const res = this.resolveReady;
        this.resolveReady = null;
        this.rejectReady = null;
        res?.();
        return;
      }
      if (msg.type === "ack" && typeof msg.id === "number") {
        const p = this.pending.get(msg.id);
        if (!p) return;
        this.pending.delete(msg.id);
        if (msg.ok) p.resolve(msg);
        else p.reject(new Error(String(msg.error ?? "storage operation failed")));
      }
    };
    worker.onerror = (ev) => {
      const err = new Error(ev.message || "I/O worker failed");
      const rej = this.rejectReady;
      this.rejectReady = null;
      this.resolveReady = null;
      rej?.(err);
      for (const p of this.pending.values()) p.reject(err);
      this.pending.clear();
    };
    worker.postMessage({ type: "init", ioCtrl: this.ioCtrlSab });
    return this.readyPromise;
  }

  private request(msg: Record<string, unknown>, transfer?: Transferable[]): Promise<any> {
    const worker = this.worker;
    if (!worker) return Promise.reject(new Error("The I/O worker is not running."));
    const id = this.nextId++;
    msg.id = id;
    return new Promise((resolve, reject) => {
      this.pending.set(id, { resolve, reject });
      worker.postMessage(msg, transfer ?? []);
    });
  }

  async mountMusic(files: File[]): Promise<string[]> {
    await this.start();
    const ack = await this.request({ type: "music-set", files });
    return Array.isArray(ack.paths) ? (ack.paths as string[]) : [];
  }

  async writeFile(path: string, data: Uint8Array | ArrayBuffer): Promise<void> {
    await this.start();
    const bytes = data instanceof Uint8Array ? data.slice() : new Uint8Array(data.slice(0));
    const ab = bytes.buffer as ArrayBuffer;
    await this.request({ type: "host-write", path, data: ab }, [ab]);
  }

  async readFile(path: string): Promise<Uint8Array | null> {
    await this.start();
    const ack = await this.request({ type: "host-read", path });
    if (!ack.data) return null;
    return new Uint8Array(ack.data as ArrayBuffer);
  }

  async remove(path: string, recursive = true): Promise<void> {
    await this.start();
    await this.request({ type: "host-remove", path, recursive });
  }

  async list(path: string): Promise<HostDirEntry[]> {
    await this.start();
    const ack = await this.request({ type: "host-list", path });
    return Array.isArray(ack.entries) ? (ack.entries as HostDirEntry[]) : [];
  }

  terminate(): void {
    this.worker?.terminate();
    this.worker = null;
    this.readyPromise = null;
    this.resolveReady = null;
    this.rejectReady = null;
    const err = new Error("The I/O worker stopped.");
    for (const p of this.pending.values()) p.reject(err);
    this.pending.clear();
  }
}
