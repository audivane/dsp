// Engine worker: instantiate the one compiled module on the one shared memory.
// role "main" calls _start; role "helper" runs wasi_thread_start(tid, arg) on
// demand and reinstantiates for the next thread (globals/TLS must reset).

import { createWasiImports, IoClient, ProcExit } from "./wasi";
import { createAudivaneImports } from "./imports/index";
import type { HostImportsContext } from "./imports/types";

const sw = self as unknown as {
  onmessage: ((ev: MessageEvent) => void) | null;
  postMessage(message: unknown, transfer?: Transferable[]): void;
};

sw.onmessage = (ev: MessageEvent) => {
  const msg = ev.data;
  if (!msg || msg.type !== "init") return;
  const role: string = msg.role;
  const memory = msg.memory as WebAssembly.Memory;
  const module = msg.module as WebAssembly.Module;
  const controlPort = msg.controlPort as MessagePort;
  const ioPort = msg.ioPort as MessagePort;
  const io = new IoClient(ioPort, msg.ioCtrl as SharedArrayBuffer);
  const resp = new Int32Array(msg.hostResp as SharedArrayBuffer);

  function rpc(name: string, args: Array<number | string>): number {
    Atomics.store(resp, 0, 0);
    Atomics.store(resp, 1, 0);
    controlPort.postMessage({ type: "host-call", name, args });
    for (;;) {
      const st = Atomics.load(resp, 0);
      if (st === 2) break;
      Atomics.wait(resp, 0, st, 1000);
    }
    const value = Atomics.load(resp, 1) | 0;
    Atomics.store(resp, 0, 0);
    return value;
  }

  function readUtf8(ptr: number, len: number): string {
    const bytes = new Uint8Array(memory.buffer, ptr, len).slice();
    return new TextDecoder().decode(bytes);
  }

  const importCtx: HostImportsContext = {
    memory,
    cpus: Number(msg.cpus) || 1,
    memoryMaxBytes: Number(msg.memoryMaxBytes) || 0,
    post(m: unknown): void {
      controlPort.postMessage(m);
    },
    rpc,
    readUtf8,
  };
  const audivane = createAudivaneImports(importCtx);

  const wasi = createWasiImports({
    memory,
    io,
    controlPort,
    tidCtrl: new Int32Array(msg.tidCtrl as SharedArrayBuffer),
    env: msg.env ?? "",
  });
  const imports: Record<string, Record<string, unknown>> = {
    env: { memory },
    wasi: wasi.wasi,
    wasi_snapshot_preview1: wasi.wasi_snapshot_preview1,
    audivane: audivane as unknown as Record<string, unknown>,
  };

  const makeInstance = () => new WebAssembly.Instance(module, imports as unknown as WebAssembly.Imports);

  if (role === "main") {
    let inst: WebAssembly.Instance;
    try {
      inst = makeInstance();
    } catch (e: unknown) {
      controlPort.postMessage({ type: "crash", message: "instantiate: " + String((e as Error)?.stack || e) });
      return;
    }
    try {
      (inst.exports as unknown as { _start(): void })._start();
      controlPort.postMessage({ type: "exit", code: 0 });
    } catch (e: unknown) {
      if (e instanceof ProcExit) {
        controlPort.postMessage({ type: "exit", code: e.code });
      } else {
        controlPort.postMessage({ type: "crash", message: String((e as Error)?.stack || e) });
      }
    }
    return;
  }

  let inst: WebAssembly.Instance;
  try {
    inst = makeInstance();
  } catch (e: unknown) {
    controlPort.postMessage({ type: "crash", message: "helper instantiate: " + String((e as Error)?.stack || e) });
    return;
  }

  sw.onmessage = (ev2: MessageEvent) => {
    const m = ev2.data;
    if (!m) return;
    if (m.type === "start") {
      let ok = true;
      try {
        (inst.exports as unknown as { wasi_thread_start(tid: number, arg: number): void }).wasi_thread_start(m.tid | 0, m.arg | 0);
      } catch (e: unknown) {
        ok = false;
        controlPort.postMessage({
          type: "thread-crash",
          tid: m.tid,
          message: String((e as Error)?.stack || e),
        });
      }
      controlPort.postMessage({ type: "thread-exit", tid: m.tid, ok });
      try {
        inst = makeInstance();
      } catch (e: unknown) {
        controlPort.postMessage({ type: "crash", message: "reinstantiate: " + String((e as Error)?.stack || e) });
        return;
      }
      controlPort.postMessage({ type: "ready" });
    }
  };
  controlPort.postMessage({ type: "ready" });
};
