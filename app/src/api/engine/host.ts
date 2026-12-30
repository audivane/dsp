// Page main thread owner of the wasm engine: Web Lock, module compile,
// shared memory, worker spawner (main + pre-warmed helpers), I/O worker,
// host import answers and lifecycle (start / restart / stop / crash).
// Never instantiates wasm and never blocks.

import { applySinkId, listBrowserAudioDevices } from "./devices";
import { IoHost } from "./io-host";
import { createEngineMemory, type EngineMemory } from "./memory";
import { Spawner } from "./spawner";

export const ENGINE_LOCK_NAME = "audivane-engine";
export const ENGINE_LOCKED_MESSAGE = "The engine is running in another tab.";

export class EngineLockedError extends Error {
  constructor() {
    super(ENGINE_LOCKED_MESSAGE);
    this.name = "EngineLockedError";
  }
}

export type EngineModuleKind = "core" | "full";

/** Visible connection detail while the full (stems) module loads and restarts. */
export const LOADING_STEMS_TEXT = "Loading stem separation";

export const ENGINE_MANIFEST_SCHEMA = "engine-web-wasm-v1";

export interface EngineManifestModule {
  name: string;
  artifact: string;
  features: string[];
  sha256: string;
  size: number;
  brotli_size?: number;
}

export interface EngineManifest {
  schema: string;
  toolchain?: string;
  rustc?: string;
  target?: string;
  commit?: string;
  dirty?: boolean;
  features?: Record<string, string[]>;
  rustflags?: string;
  modules: { core: EngineManifestModule; full?: EngineManifestModule };
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function parseManifestModule(kind: EngineModuleKind, raw: unknown): EngineManifestModule {
  if (!isRecord(raw)) throw new Error(`The engine manifest has no ${kind} module.`);
  const artifact = raw.artifact;
  const sha256 = raw.sha256;
  const size = raw.size;
  if (typeof artifact !== "string" || artifact.length === 0 || artifact.startsWith("/") || artifact.includes("..")) {
    throw new Error(`The ${kind} module artifact in the engine manifest is invalid.`);
  }
  if (typeof sha256 !== "string" || !/^[0-9a-f]{64}$/.test(sha256)) {
    throw new Error(`The ${kind} module SHA-256 in the engine manifest is invalid.`);
  }
  if (typeof size !== "number" || !Number.isSafeInteger(size) || size <= 0) {
    throw new Error(`The ${kind} module size in the engine manifest is invalid.`);
  }
  const features = Array.isArray(raw.features) ? raw.features.filter((f): f is string => typeof f === "string") : [];
  return {
    name: typeof raw.name === "string" ? raw.name : kind,
    artifact,
    features,
    sha256,
    size,
    ...(typeof raw.brotli_size === "number" ? { brotli_size: raw.brotli_size } : {}),
  };
}

/** Validate the manifest written by `tools/build-engine-wasm`. */
export function parseEngineManifest(value: unknown): EngineManifest {
  if (!isRecord(value) || !isRecord(value.modules)) {
    throw new Error("The engine manifest is invalid.");
  }
  const core = parseManifestModule("core", value.modules.core);
  const full = value.modules.full !== undefined ? parseManifestModule("full", value.modules.full) : undefined;
  const modules: EngineManifest["modules"] = full ? { core, full } : { core };
  return {
    schema: typeof value.schema === "string" ? value.schema : "",
    ...(typeof value.toolchain === "string" ? { toolchain: value.toolchain } : {}),
    ...(typeof value.rustc === "string" ? { rustc: value.rustc } : {}),
    ...(typeof value.target === "string" ? { target: value.target } : {}),
    ...(typeof value.commit === "string" ? { commit: value.commit } : {}),
    ...(typeof value.dirty === "boolean" ? { dirty: value.dirty } : {}),
    ...(isRecord(value.features)
      ? {
          features: Object.fromEntries(
            Object.entries(value.features).filter(([, v]) => Array.isArray(v)).map(([k, v]) => [k, (v as unknown[]).filter((f): f is string => typeof f === "string")]),
          ),
        }
      : {}),
    ...(typeof value.rustflags === "string" ? { rustflags: value.rustflags } : {}),
    modules,
  };
}

export interface EngineHostOptions {
  /** Engine manifest URL (default: engine-web-manifest.json next to the page, or VITE_DSP_ENGINE_MANIFEST). */
  manifestUrl?: string;
  /** Direct single-module wasm URL (legacy; default none, or VITE_DSP_ENGINE_WASM). */
  wasmUrl?: string;
  prewarm?: number;
  env?: string;
  cpus?: number;
  readyTimeoutMs?: number;
  log?: (stream: "stdout" | "stderr", text: string) => void;
  /** Clock used by the crash-loop guard (tests). */
  now?: () => number;
}

export interface EngineTable {
  ptr: number;
  count: number;
}

export type HostCallHandler = (args: Array<number | string>, memory: WebAssembly.Memory) => Promise<number> | number;

/** How many crashes within `CRASH_WINDOW_MS` stop automatic restarts. */
const MAX_CRASHES_IN_WINDOW = 3;
/** Window in which crashes count toward the crash-loop guard, ms. */
const CRASH_WINDOW_MS = 60_000;

export interface CrashVerdict {
  crashes: number;
  /** True while the engine may be restarted automatically. */
  restart: boolean;
}

/** The crash-loop guard: allow automatic restarts until `maxCrashes` occur
 *  within `windowMs`. */
class CrashLoopGuard {
  private times: number[] = [];

  constructor(
    private readonly windowMs: number = CRASH_WINDOW_MS,
    private readonly maxCrashes: number = MAX_CRASHES_IN_WINDOW,
    private readonly now: () => number = () => Date.now(),
  ) {}

  record(at: number = this.now()): CrashVerdict {
    this.times = this.times.filter((t) => at - t < this.windowMs);
    this.times.push(at);
    const crashes = this.times.length;
    return { crashes, restart: crashes < this.maxCrashes };
  }

  reset(): void {
    this.times = [];
  }

  get crashes(): number {
    return this.times.length;
  }
}

interface EngineDownInfo {
  /** The host is restarting the engine automatically after a crash. */
  restarting?: boolean;
  /** Automatic restarts stopped: too many crashes in the window. */
  crashLoop?: boolean;
}

function crashLoopMessage(detail: string, crashes: number): string {
  const seconds = Math.round(CRASH_WINDOW_MS / 1000);
  const last = detail.trim() ? ` Last error: ${detail.trim()}` : "";
  return `The engine crashed ${crashes} times within ${seconds} seconds and was not restarted automatically.${last} Restart the engine by hand.`;
}

const DEFAULT_READY_TIMEOUT_MS = 60000;
const ENGINE_CACHE_NAME = "audivane-engine-wasm";

function defaultManifestUrl(): string {
  const configured = import.meta.env.VITE_DSP_ENGINE_MANIFEST;
  if (typeof configured === "string" && configured.length > 0) return configured;
  if (typeof document !== "undefined" && document.baseURI) {
    return new URL("engine-web-manifest.json", document.baseURI).href;
  }
  if (typeof location !== "undefined" && location.href) {
    return new URL("engine-web-manifest.json", location.href).href;
  }
  return "/engine-web-manifest.json";
}

function configuredWasmUrl(): string | null {
  const configured = import.meta.env.VITE_DSP_ENGINE_WASM;
  return typeof configured === "string" && configured.length > 0 ? configured : null;
}

function moduleLabel(kind: EngineModuleKind): string {
  return kind === "full" ? "stem separation module" : "engine module";
}

function cacheStorage(): CacheStorage | null {
  try {
    return typeof caches !== "undefined" ? caches : null;
  } catch {
    return null;
  }
}

async function sha256Hex(bytes: Uint8Array): Promise<string> {
  const subtle = typeof crypto !== "undefined" ? crypto.subtle : undefined;
  if (!subtle) throw new Error("SHA-256 is not available in this browser.");
  const copy = bytes.slice();
  const digest = await subtle.digest("SHA-256", copy.buffer as ArrayBuffer);
  let out = "";
  for (const byte of new Uint8Array(digest)) out += byte.toString(16).padStart(2, "0");
  return out;
}

function errorMessage(e: unknown): string {
  return e instanceof Error ? e.message : String(e);
}

export class EngineHost {
  readonly wasmUrl: string | null;
  readonly manifestUrl: string | null;
  private readonly prewarmCount: number;
  private readonly env: string;
  private readonly cpusSetting: number | undefined;
  private readonly readyTimeoutMs: number;
  private readonly logSink?: (stream: "stdout" | "stderr", text: string) => void;
  private readonly now: () => number;
  private readonly crashGuard: CrashLoopGuard;

  onIpcReady: ((table: EngineTable) => void) | null = null;
  onPlayerReady: ((table: EngineTable) => void) | null = null;
  onDown: ((detail: string, info?: EngineDownInfo) => void) | null = null;

  private lifecycleEpoch = 0;
  private crashRestart: Promise<void> | null = null;

  private ioHost: IoHost | null = null;
  private kind: EngineModuleKind = "core";
  private manifestPromise: Promise<EngineManifest> | null = null;
  private modulePromises = new Map<string, Promise<WebAssembly.Module>>();
  private legacyModulePromise: Promise<WebAssembly.Module> | null = null;
  private memoryInfo: EngineMemory | null = null;
  private spawner: Spawner | null = null;
  private state: "stopped" | "starting" | "running" = "stopped";
  private startPromise: Promise<void> | null = null;
  private table: EngineTable | null = null;
  private playerTableInfo: EngineTable | null = null;
  private releaseLock: (() => void) | null = null;
  private resolveReady: ((table: EngineTable) => void) | null = null;
  private rejectReady: ((e: Error) => void) | null = null;
  private logTail = "";
  private hostHandlers = new Map<string, HostCallHandler>();
  lastError: string | null = null;

  constructor(options: EngineHostOptions = {}) {
    this.wasmUrl = options.wasmUrl ?? configuredWasmUrl();
    this.manifestUrl = options.manifestUrl ?? (this.wasmUrl ? null : defaultManifestUrl());
    this.prewarmCount = options.prewarm ?? 8;
    this.env = options.env ?? "";
    this.cpusSetting = options.cpus;
    this.readyTimeoutMs = options.readyTimeoutMs ?? DEFAULT_READY_TIMEOUT_MS;
    this.logSink = options.log;
    this.now = options.now ?? (() => Date.now());
    this.crashGuard = new CrashLoopGuard(CRASH_WINDOW_MS, MAX_CRASHES_IN_WINDOW, this.now);
  }

  /** The module requested now (starts as core; full after stems are enabled). */
  get moduleKind(): EngineModuleKind {
    return this.kind;
  }

  get memory(): WebAssembly.Memory | null {
    return this.memoryInfo?.memory ?? null;
  }

  get memoryLimitBytes(): number {
    return this.memoryInfo?.maximumBytes ?? 0;
  }

  get ipcTable(): EngineTable | null {
    return this.table;
  }

  get playerTable(): EngineTable | null {
    return this.playerTableInfo;
  }

  get running(): boolean {
    return this.state === "running";
  }

  get lastLog(): string {
    return this.logTail;
  }

  /** Register or replace a handler for a host import RPC (S7's audio calls). */
  registerHostCall(name: string, handler: HostCallHandler): void {
    this.hostHandlers.set(name, handler);
  }

  /** Predicate that becomes true once the current engine lifecycle stops,
   *  restarts or tears its spawner down. Bound to one in-flight host call so
   *  a stale async open cannot attach a worklet after the engine moved on. */
  hostCallAbandonment(): () => boolean {
    const epoch = this.lifecycleEpoch;
    const spawner = this.spawner;
    return () => this.lifecycleEpoch !== epoch || this.spawner !== spawner;
  }

  private async acquireLock(): Promise<void> {
    if (this.releaseLock) return;
    const locks = typeof navigator !== "undefined" ? (navigator as unknown as { locks?: any }).locks : undefined;
    if (!locks || typeof locks.request !== "function") return;
    await new Promise<void>((resolve, reject) => {
      let settled = false;
      const request = locks.request(ENGINE_LOCK_NAME, { ifAvailable: true }, async (lock: any) => {
        if (!lock) {
          if (!settled) {
            settled = true;
            reject(new EngineLockedError());
          }
          return;
        }
        await new Promise<void>((release) => {
          this.releaseLock = release;
          settled = true;
          resolve();
        });
      });
      request.catch((e: unknown) => {
        if (!settled) {
          settled = true;
          reject(e instanceof Error ? e : new Error(String(e)));
        }
      });
    });
  }

  private releaseEngineLock(): void {
    const release = this.releaseLock;
    this.releaseLock = null;
    release?.();
  }

  private loadManifest(): Promise<EngineManifest> {
    if (!this.manifestUrl) return Promise.reject(new Error("No engine manifest URL is configured."));
    if (!this.manifestPromise) {
      const url = this.manifestUrl;
      const p = (async () => {
        const response = await fetch(url, { credentials: "same-origin", cache: "no-cache" });
        if (!response.ok) {
          throw new Error(`The engine manifest could not be loaded (${response.status} ${response.statusText || "error"}).`);
        }
        let parsed: unknown;
        try {
          parsed = await response.json();
        } catch (e) {
          throw new Error(`The engine manifest is not valid JSON: ${errorMessage(e)}`);
        }
        return parseEngineManifest(parsed);
      })();
      this.manifestPromise = p;
      p.catch(() => {
        if (this.manifestPromise === p) this.manifestPromise = null;
      });
    }
    return this.manifestPromise;
  }

  private async loadModule(kind: EngineModuleKind): Promise<WebAssembly.Module> {
    if (this.wasmUrl) return this.loadLegacyModule(kind);
    const manifest = await this.loadManifest();
    const entry = manifest.modules[kind];
    if (!entry) throw new Error(`The engine manifest has no ${kind} module.`);
    const key = `${kind}:${entry.sha256}`;
    const cached = this.modulePromises.get(key);
    if (cached) return cached;
    const url = new URL(entry.artifact, this.manifestUrl ?? undefined).href;
    const p = this.loadManifestModule(kind, entry, url);
    this.modulePromises.set(key, p);
    p.catch(() => {
      if (this.modulePromises.get(key) === p) this.modulePromises.delete(key);
    });
    return p;
  }

  private async loadLegacyModule(kind: EngineModuleKind): Promise<WebAssembly.Module> {
    if (!this.legacyModulePromise) {
      const url = this.wasmUrl;
      if (!url) throw new Error("No engine module URL is configured.");
      const p = (async () => {
        const response = await fetch(url, { credentials: "same-origin" });
        if (!response.ok) {
          throw new Error(`The ${moduleLabel(kind)} could not be loaded (${response.status} ${response.statusText || "error"}).`);
        }
        return await WebAssembly.compileStreaming(Promise.resolve(response));
      })();
      this.legacyModulePromise = p;
      p.catch(() => {
        if (this.legacyModulePromise === p) this.legacyModulePromise = null;
      });
    }
    return this.legacyModulePromise;
  }

  private async loadManifestModule(kind: EngineModuleKind, entry: EngineManifestModule, url: string): Promise<WebAssembly.Module> {
    const store = cacheStorage();
    let cacheKey: Request | null = null;
    if (store && this.manifestUrl) {
      cacheKey = new Request(new URL(`engine-web-${entry.sha256}.wasm`, this.manifestUrl).href);
      try {
        const cache = await store.open(ENGINE_CACHE_NAME);
        const hit = await cache.match(cacheKey);
        if (
          hit &&
          hit.headers.get("x-audivane-sha256") === entry.sha256 &&
          (hit.headers.get("content-type") ?? "").toLowerCase().includes("application/wasm")
        ) {
          try {
            return await WebAssembly.compileStreaming(Promise.resolve(hit));
          } catch {
            await cache.delete(cacheKey).catch(() => undefined);
          }
        }
      } catch {
        /* Cache Storage unavailable: fetch from the network. */
      }
    }
    const response = await fetch(url, { credentials: "same-origin", cache: "no-cache" });
    if (!response.ok) {
      throw new Error(`The ${moduleLabel(kind)} could not be loaded (${response.status} ${response.statusText || "error"}).`);
    }
    const verify = response.clone();
    const compiled = WebAssembly.compileStreaming(Promise.resolve(response));
    const verifyAndCache = (async () => {
      const bytes = new Uint8Array(await verify.arrayBuffer());
      if (bytes.byteLength !== entry.size) {
        throw new Error(`The ${moduleLabel(kind)} has the wrong size (${bytes.byteLength} bytes, expected ${entry.size}).`);
      }
      const digest = await sha256Hex(bytes);
      if (digest !== entry.sha256) {
        throw new Error(`The ${moduleLabel(kind)} failed its SHA-256 check.`);
      }
      // Verification is awaited before the module is returned, but writing
      // the verified bytes into Cache Storage runs in the background so the
      // boot path is not held up by quota/serialization work.
      if (store && cacheKey) {
        void (async () => {
          try {
            const cache = await store.open(ENGINE_CACHE_NAME);
            const headers = new Headers();
            headers.set("content-type", "application/wasm");
            headers.set("x-audivane-sha256", entry.sha256);
            await cache.put(cacheKey, new Response(bytes, { status: 200, headers }));
          } catch {
            /* Cache quota or API failure is not fatal. */
          }
        })();
      }
    })();
    const [module] = await Promise.all([compiled, verifyAndCache]);
    return module;
  }

  private appendLog(stream: "stdout" | "stderr", text: string): void {
    if (text.length === 0) return;
    this.logTail = (this.logTail + text).slice(-8192);
    this.logSink?.(stream, text);
  }

  private handleHostCall(name: string, args: Array<number | string>): Promise<number> | number {
    const custom = this.hostHandlers.get(name);
    const memory = this.memoryInfo?.memory ?? null;
    if (custom && memory) return custom(args, memory);
    switch (name) {
      case "devices_json":
        return this.devicesJson(args);
      case "device_set":
        return applySinkId(String(args[0] ?? "default"));
      case "audio_open":
      case "audio_close":
      case "audio_latency_frames":
        return -38;
      default:
        return -38;
    }
  }

  private async devicesJson(args: Array<number | string>): Promise<number> {
    const outPtr = Number(args[0] ?? 0) | 0;
    const cap = Number(args[1] ?? 0) >>> 0;
    const devices = await listBrowserAudioDevices();
    const bytes = new TextEncoder().encode(JSON.stringify(devices));
    if (bytes.length > cap) return -bytes.length;
    const memory = this.memoryInfo?.memory;
    if (!memory) return -29;
    const buffer = memory.buffer;
    if (outPtr < 0 || outPtr + bytes.length > buffer.byteLength) return -28;
    new Uint8Array(buffer, outPtr, bytes.length).set(bytes);
    return bytes.length;
  }

  private async doStart(): Promise<void> {
    const kind = this.kind;
    this.state = "starting";
    this.lastError = null;
    this.table = null;
    this.playerTableInfo = null;
    this.logTail = "";
    try {
      await this.acquireLock();
      if (!this.ioHost) this.ioHost = new IoHost();
      const ioHost = this.ioHost;
      // The I/O worker and the module compile do not depend on each other.
      const [module] = await Promise.all([this.loadModule(kind), ioHost.start()]);
      if (this.kind !== kind) throw new Error("The engine module changed while starting.");
      const memoryInfo = createEngineMemory();
      this.memoryInfo = memoryInfo;
      const tidCtrlSab = new SharedArrayBuffer(16);
      Atomics.store(new Int32Array(tidCtrlSab), 0, 1);
      const cpus = this.cpusSetting ?? (typeof navigator !== "undefined" ? navigator.hardwareConcurrency || 1 : 1);

      const spawner = new Spawner({
        module,
        memory: memoryInfo.memory,
        memoryMaxBytes: memoryInfo.maximumBytes,
        ioWorker: ioHost.worker!,
        ioCtrlSab: ioHost.ioCtrlSab,
        tidCtrlSab,
        env: this.env,
        cpus,
        onHostCall: (name, args) => this.handleHostCall(name, args),
        onIpcReady: (ptr, count) => {
          if (this.spawner !== spawner) return;
          const table = { ptr, count };
          const resolve = this.resolveReady;
          this.resolveReady = null;
          this.rejectReady = null;
          resolve?.(table);
        },
        onPlayerReady: (ptr, count) => {
          if (this.spawner !== spawner) return;
          const table = { ptr, count };
          this.playerTableInfo = table;
          try {
            this.onPlayerReady?.(table);
          } catch {
            /* listener failure must not mark the engine down */
          }
        },
        onMainExit: (code) => {
          if (this.spawner !== spawner) return;
          this.engineDown(
            code === 0 ? "The engine exited unexpectedly." : `The engine exited unexpectedly (code ${code}).`,
            true,
          );
        },
        onMainCrash: (message) => {
          if (this.spawner !== spawner) return;
          this.engineDown(message || "The engine crashed.", true);
        },
        onLog: (stream, text) => this.appendLog(stream, text),
        onThreadCrash: (message) => {
          this.appendLog("stderr", `\n[engine thread crashed] ${message}\n`);
          if (this.spawner !== spawner) return;
          // panic=abort traps one thread (or a worker trap kills its worker):
          // the host treats any such trap as an engine crash.
          this.engineDown(message ? `An engine worker trapped: ${message}` : "An engine worker trapped.", true);
        },
      });
      this.spawner = spawner;
      const ready = new Promise<EngineTable>((resolve, reject) => {
        this.resolveReady = resolve;
        this.rejectReady = reject;
      });
      // Suppress unhandled rejection while helper prewarm runs; the race
      // below still observes the original rejection.
      void ready.catch(() => undefined);
      // Start main immediately once the module is compiled; all helper
      // prewarming runs concurrently in the background (0 blocking prewarm).
      spawner.startMain();
      const prewarmTotal = Math.max(0, this.prewarmCount);
      if (prewarmTotal > 0) {
        void spawner.prewarm(prewarmTotal).catch((e) => {
          if (this.spawner === spawner) this.appendLog("stderr", `Helper prewarm failed: ${errorMessage(e)}\n`);
        });
      }

      let timer: ReturnType<typeof setTimeout> | null = null;
      const timeout = new Promise<EngineTable>((_, reject) => {
        timer = setTimeout(() => {
          reject(new Error("The engine did not start in time."));
        }, this.readyTimeoutMs);
      });
      let table: EngineTable;
      try {
        table = await Promise.race([ready, timeout]);
      } finally {
        if (timer) clearTimeout(timer);
        this.resolveReady = null;
        this.rejectReady = null;
      }
      if (this.spawner !== spawner) throw new Error("The engine was stopped while starting.");
      if (this.kind !== kind) throw new Error("The engine module changed while starting.");
      this.table = table;
      this.state = "running";
      try {
        this.onIpcReady?.(table);
      } catch {
        /* listener failure must not mark the engine down */
      }
    } catch (e) {
      this.state = "stopped";
      this.lastError = errorMessage(e);
      if (this.spawner) {
        this.spawner.stop();
        this.spawner = null;
      }
      this.rejectPendingReady(this.lastError);
      this.memoryInfo = null;
      this.table = null;
      this.playerTableInfo = null;
      this.releaseEngineLock();
      throw e;
    }
  }

  private rejectPendingReady(message: string): void {
    const reject = this.rejectReady;
    this.rejectReady = null;
    this.resolveReady = null;
    reject?.(new Error(message));
  }

  private engineDown(detail: string, crash = false): void {
    const message = detail || this.lastLog.trim().split("\n").filter(Boolean).pop() || "The engine stopped.";
    this.lastError = message;
    this.rejectPendingReady(message);
    if (this.state !== "running") return;
    if (crash) {
      const verdict = this.crashGuard.record(this.now());
      if (verdict.restart) {
        this.state = "stopped";
        this.stopWorkers();
        // Keep the engine lock and I/O worker across the automatic restart.
        try {
          this.onDown?.(message, { restarting: true });
        } catch {
          /* listener failure */
        }
        const epoch = this.lifecycleEpoch;
        const p = this.restartAfterCrash(epoch);
        this.crashRestart = p;
        p.finally(() => {
          if (this.crashRestart === p) this.crashRestart = null;
        });
        return;
      }
      const loopMessage = crashLoopMessage(message, verdict.crashes);
      this.lastError = loopMessage;
      this.state = "stopped";
      this.stopWorkers();
      this.releaseEngineLock();
      try {
        this.onDown?.(loopMessage, { crashLoop: true });
      } catch {
        /* listener failure */
      }
      return;
    }
    this.state = "stopped";
    this.stopWorkers();
    this.releaseEngineLock();
    try {
      this.onDown?.(message);
    } catch {
      /* listener failure */
    }
  }

  /** Restart from the persisted OPFS config until a start succeeds or the
   *  crash-loop guard stops automatic restarts. */
  private async restartAfterCrash(epoch: number): Promise<void> {
    for (;;) {
      if (this.lifecycleEpoch !== epoch) return;
      try {
        this.stopWorkers();
        this.state = "stopped";
        await this.doStart();
        if (this.lifecycleEpoch !== epoch) {
          this.stopWorkers();
          this.state = "stopped";
          this.releaseEngineLock();
        }
        return;
      } catch (e) {
        if (this.lifecycleEpoch !== epoch) return;
        const detail = errorMessage(e);
        this.state = "stopped";
        this.stopWorkers();
        this.releaseEngineLock();
        this.lastError = detail;
        const verdict = this.crashGuard.record(this.now());
        if (verdict.restart) {
          // Yield before retrying so a synchronous failure cannot spin.
          await Promise.resolve();
          continue;
        }
        const loopMessage = crashLoopMessage(detail, verdict.crashes);
        this.lastError = loopMessage;
        try {
          this.onDown?.(loopMessage, { crashLoop: true });
        } catch {
          /* listener failure */
        }
        return;
      }
    }
  }

  private stopWorkers(): void {
    if (this.spawner) {
      this.spawner.stop();
      this.spawner = null;
    }
    this.memoryInfo = null;
    this.table = null;
    this.playerTableInfo = null;
  }

  /** Start the engine workers once; concurrent callers share the start. */
  ensureStarted(): Promise<void> {
    if (this.state === "running" && this.spawner) return Promise.resolve();
    if (this.crashRestart) return this.crashRestart;
    if (this.startPromise) return this.startPromise;
    // An explicit start/restart starts with a fresh crash-loop count.
    this.crashGuard.reset();
    const p = this.doStart();
    this.startPromise = p;
    const clear = () => {
      if (this.startPromise === p) this.startPromise = null;
    };
    p.then(clear, clear);
    return p;
  }

  /** Tear down the engine workers and start fresh ones on a new memory. */
  async restart(kind: EngineModuleKind = this.kind): Promise<void> {
    this.lifecycleEpoch++;
    this.crashGuard.reset();
    this.kind = kind;
    if (this.crashRestart) {
      try {
        await this.crashRestart;
      } catch {
        /* crashed restart; starting again below */
      }
    }
    this.stopWorkers();
    this.state = "stopped";
    this.table = null;
    this.lastError = null;
    if (this.startPromise) {
      try {
        await this.startPromise;
      } catch {
        /* previous start failed; start again below */
      }
    }
    // A start that was in flight when stopWorkers ran may have come up.
    this.stopWorkers();
    this.state = "stopped";
    this.table = null;
    this.lastError = null;
    await this.ensureStarted();
  }

  /** Make sure the engine runs the requested module, restarting into it when needed. */
  async ensureModule(kind: EngineModuleKind): Promise<void> {
    if (this.kind === kind) {
      await this.ensureStarted();
      return;
    }
    await this.restart(kind);
  }

  /** Stop the engine (browser replacement for `shutdown`): workers down, lock released. */
  async stop(): Promise<void> {
    this.lifecycleEpoch++;
    this.crashGuard.reset();
    this.state = "stopped";
    this.table = null;
    this.rejectPendingReady("The engine was stopped.");
    this.stopWorkers();
    this.releaseEngineLock();
    if (this.startPromise) {
      try {
        await this.startPromise;
      } catch {
        /* already stopped */
      }
    }
    if (this.crashRestart) {
      try {
        await this.crashRestart;
      } catch {
        /* already stopped */
      }
    }
  }

  dispose(): void {
    void this.stop();
    this.ioHost?.terminate();
    this.ioHost = null;
  }

  private async io(): Promise<IoHost> {
    if (!this.ioHost) this.ioHost = new IoHost();
    await this.ioHost.start();
    return this.ioHost;
  }

  async mountMusic(files: File[]): Promise<string[]> {
    return (await this.io()).mountMusic(files);
  }

  async writeHostFile(path: string, data: Uint8Array | ArrayBuffer): Promise<void> {
    await (await this.io()).writeFile(path, data);
  }

  async readHostFile(path: string): Promise<Uint8Array | null> {
    return (await this.io()).readFile(path);
  }

  async removeHostPath(path: string, recursive = true): Promise<void> {
    await (await this.io()).remove(path, recursive);
  }

  async listHostDir(path: string): Promise<Array<{ name: string; kind: string }>> {
    return (await this.io()).list(path);
  }
}
