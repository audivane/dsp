// Page main thread spawner: owns the engine worker pool and MessagePorts.
// Each Rust thread is a Web Worker instantiating the one compiled module on
// the one shared WebAssembly.Memory; this thread never instantiates wasm and
// never blocks.

interface SpawnerHandle {
  worker: Worker;
  state: "init" | "idle" | "busy" | "exiting" | "dead";
  role: "main" | "helper";
  hostResp: Int32Array;
  pendingStart?: { tid: number; arg: number };
  firstReady?: (error?: string) => void;
}

export interface SpawnerOptions {
  module: WebAssembly.Module;
  memory: WebAssembly.Memory;
  memoryMaxBytes: number;
  ioWorker: Worker;
  ioCtrlSab: SharedArrayBuffer;
  tidCtrlSab: SharedArrayBuffer;
  env: string;
  cpus: number;
  prewarm?: number;
  onHostCall: (name: string, args: Array<number | string>) => Promise<number> | number;
  onIpcReady: (tablePtr: number, count: number) => void;
  onPlayerReady?: (tablePtr: number, count: number) => void;
  onMainExit: (code: number) => void;
  onMainCrash: (message: string) => void;
  onLog?: (stream: "stdout" | "stderr", text: string) => void;
  onThreadCrash?: (message: string) => void;
}

export class Spawner {
  idle: SpawnerHandle[] = [];
  workers = new Set<SpawnerHandle>();
  spawns = 0;
  coldSpawns = 0;
  threadExits = 0;
  threadCrashes = 0;
  maxWorkers = 0;
  private stopping = false;

  constructor(private opts: SpawnerOptions) {}

  private createWorker(): Worker {
    return new Worker(new URL("./engine-worker.ts", import.meta.url), { type: "module" });
  }

  private maxIdleWorkers(): number {
    return Math.max(8, this.opts.cpus + 4);
  }

  makeWorker(role: "main" | "helper"): SpawnerHandle {
    const worker = this.createWorker();
    const control = new MessageChannel();
    const ioChan = new MessageChannel();
    const hostRespSab = new SharedArrayBuffer(16);
    const hostResp = new Int32Array(hostRespSab);
    const h: SpawnerHandle = { worker, state: "init", role, hostResp };
    this.workers.add(h);
    if (this.workers.size > this.maxWorkers) this.maxWorkers = this.workers.size;
    control.port2.onmessage = (ev: MessageEvent) => this.handleMessage(h, ev.data);
    this.opts.ioWorker.postMessage({ type: "port", port: ioChan.port2 }, [ioChan.port2]);
    worker.onerror = (ev: ErrorEvent) => {
      if (this.stopping || h.state === "dead") return;
      const message = ev.message || `engine worker (${role}) failed`;
      this.workerCrashed(h, message);
    };
    worker.postMessage(
      {
        type: "init",
        role,
        module: this.opts.module,
        memory: this.opts.memory,
        controlPort: control.port1,
        ioPort: ioChan.port1,
        ioCtrl: this.opts.ioCtrlSab,
        tidCtrl: this.opts.tidCtrlSab,
        hostResp: hostRespSab,
        cpus: this.opts.cpus,
        memoryMaxBytes: this.opts.memoryMaxBytes,
        env: this.opts.env,
      },
      [control.port1, ioChan.port1],
    );
    return h;
  }

  async prewarm(count: number): Promise<void> {
    const waits: Array<Promise<void>> = [];
    for (let i = 0; i < count; i++) {
      const h = this.makeWorker("helper");
      waits.push(
        new Promise<void>((resolve, reject) => {
          h.firstReady = (error) => (error ? reject(new Error(error)) : resolve());
        }),
      );
    }
    await Promise.all(waits);
  }

  startMain(): SpawnerHandle {
    return this.makeWorker("main");
  }

  private dispatch(h: SpawnerHandle, tid: number, arg: number) {
    h.state = "busy";
    h.pendingStart = undefined;
    h.worker.postMessage({ type: "start", tid, arg });
  }

  private handleSpawn(tid: number, arg: number) {
    if (this.stopping) return;
    this.spawns++;
    const h = this.idle.shift();
    if (h) {
      this.dispatch(h, tid, arg);
    } else {
      this.coldSpawns++;
      const nh = this.makeWorker("helper");
      nh.pendingStart = { tid, arg };
    }
  }

  private workerCrashed(h: SpawnerHandle, message: string) {
    if (h.state === "dead") return;
    h.state = "dead";
    this.workers.delete(h);
    const i = this.idle.indexOf(h);
    if (i >= 0) this.idle.splice(i, 1);
    if (h.firstReady) {
      const ready = h.firstReady;
      h.firstReady = undefined;
      ready(message);
    }
    if (h.role === "main") this.opts.onMainCrash(message);
    else this.opts.onThreadCrash?.(message);
  }

  private handleMessage(h: SpawnerHandle, msg: any) {
    if (!msg || this.stopping) return;
    switch (msg.type) {
      case "spawn":
        this.handleSpawn(msg.tid | 0, msg.arg | 0);
        break;
      case "stdout":
        this.opts.onLog?.("stdout", String(msg.text ?? ""));
        break;
      case "stderr":
        this.opts.onLog?.("stderr", String(msg.text ?? ""));
        break;
      case "ready": {
        h.state = "idle";
        if (h.pendingStart) {
          this.dispatch(h, h.pendingStart.tid, h.pendingStart.arg);
        } else if (this.idle.length >= this.maxIdleWorkers()) {
          // An exiting thread returns its worker here after the burst that
          // spawned it has already subsided: keep the pool bounded.
          h.state = "dead";
          this.workers.delete(h);
          try {
            h.worker.terminate();
          } catch {
            /* already gone */
          }
        } else {
          this.idle.push(h);
        }
        if (h.firstReady) {
          const ready = h.firstReady;
          h.firstReady = undefined;
          ready();
        }
        break;
      }
      case "thread-exit":
        h.state = "exiting";
        this.threadExits++;
        break;
      case "thread-crash":
        this.threadCrashes++;
        this.opts.onThreadCrash?.(String(msg.message ?? "engine thread crashed"));
        break;
      case "exit":
        h.state = "dead";
        this.workers.delete(h);
        if (h.role === "main") this.opts.onMainExit(msg.code | 0);
        break;
      case "crash":
        this.workerCrashed(h, String(msg.message ?? "engine worker crashed"));
        break;
      case "ipc-ready":
        this.opts.onIpcReady(msg.tablePtr | 0, msg.count >>> 0);
        break;
      case "player-ready":
        this.opts.onPlayerReady?.(msg.tablePtr | 0, msg.count >>> 0);
        break;
      case "host-call":
        this.dispatchHostCall(h, String(msg.name ?? ""), Array.isArray(msg.args) ? (msg.args as Array<number | string>) : []);
        break;
      default:
        break;
    }
  }

  private dispatchHostCall(h: SpawnerHandle, name: string, args: Array<number | string>) {
    const resp = h.hostResp;
    Promise.resolve()
      .then(() => this.opts.onHostCall(name, args))
      .catch((e) => {
        this.opts.onLog?.("stderr", `host call ${name} failed: ${e instanceof Error ? e.message : String(e)}`);
        return -29;
      })
      .then((result) => {
        Atomics.store(resp, 1, Number(result) | 0);
        Atomics.store(resp, 0, 2);
        Atomics.notify(resp, 0, 1);
      });
  }

  stop(): void {
    this.stopping = true;
    for (const h of this.workers) {
      h.state = "dead";
      if (h.firstReady) {
        const ready = h.firstReady;
        h.firstReady = undefined;
        ready("The engine was stopped.");
      }
      try {
        h.worker.terminate();
      } catch {
        /* already gone */
      }
    }
    this.workers.clear();
    this.idle = [];
  }
}
