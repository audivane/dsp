/**
 * Main-thread client for the module render worker: one worker on demand,
 * request ids, progress callbacks, cooperative cancel and hard terminate.
 * Creating the real worker is gated to the demo build and loads the module
 * worker emitted by Vite.
 */

import { assertMusicDemoBuildEnabled } from "./env";
import { MusicError, type MusicErrorCode } from "./errors";
import type {
  CancelMessage,
  RenderDoneMessage,
  RenderErrorMessage,
  RenderProgressMessage,
  RenderRequestMessage,
  RenderWorkerResponse,
} from "./protocol";

interface RenderCallRequest {
  readonly systemId: string;
  readonly sampleRate: number;
  readonly channels: 1 | 2;
  /** Clipped planar Float64 passage; copied before transfer, caller keeps ownership. */
  readonly dry: readonly Float64Array[];
}

interface RenderCallHandlers {
  readonly onProgress?: (progress: RenderProgressMessage) => void;
}

interface PendingCall {
  readonly resolve: (message: RenderDoneMessage) => void;
  readonly reject: (error: MusicError) => void;
  readonly onProgress?: (progress: RenderProgressMessage) => void;
}

export interface MusicRenderWorkerClientOptions {
  /** Test seam; the default creates the Vite module worker after the demo-build check. */
  readonly createWorker?: () => Worker;
}

const MUSIC_CODES: ReadonlySet<string> = new Set<MusicErrorCode>([
  "demo-only",
  "invalid-input",
  "unsupported-rate",
  "unsupported-channels",
  "unsupported-system",
  "source-too-short",
  "passage-too-long",
  "passage-out-of-range",
  "silent-passage",
  "latency-mismatch",
  "lag-check-failed",
  "cancelled",
  "worker-unavailable",
  "worker-failed",
  "asset-invalid",
  "cancelled-by-newer",
  "render-failed",
]);

function workerError(message: RenderErrorMessage): MusicError {
  const code = (MUSIC_CODES.has(message.code) ? message.code : "render-failed") as MusicErrorCode;
  return new MusicError(code, message.message);
}

export class MusicRenderWorkerClient {
  readonly #createWorker: () => Worker;
  #worker: Worker | null = null;
  #nextId = 1;
  readonly #pending = new Map<number, PendingCall>();

  constructor(options: MusicRenderWorkerClientOptions = {}) {
    this.#createWorker = options.createWorker ?? createMusicRenderWorker;
  }

  #ensureWorker(): Worker {
    if (this.#worker !== null) return this.#worker;
    const worker = this.#createWorker();
    worker.addEventListener("message", (event: MessageEvent<RenderWorkerResponse>) => {
      this.#handleMessage(event.data);
    });
    worker.addEventListener("error", (event: ErrorEvent) => {
      this.#handleWorkerError(event);
    });
    this.#worker = worker;
    return worker;
  }

  render(request: RenderCallRequest, handlers: RenderCallHandlers = {}): Promise<RenderDoneMessage> {
    const id = this.#nextId;
    this.#nextId += 1;
    let worker: Worker;
    try {
      worker = this.#ensureWorker();
    } catch (error: unknown) {
      return Promise.reject(error instanceof Error ? error : new MusicError("worker-failed", String(error)));
    }
    return new Promise<RenderDoneMessage>((resolve, reject) => {
      this.#pending.set(id, { resolve, reject, onProgress: handlers.onProgress });
      // Transfer copies, never the caller's buffers: the passage stays usable
      // on the main thread (for side A and a later re-render).
      const dry = request.dry.map((channel) => channel.slice());
      const message: RenderRequestMessage = {
        type: "render",
        id,
        systemId: request.systemId,
        sampleRate: request.sampleRate,
        channels: request.channels,
        dry,
      };
      try {
        const transfer = dry.map((channel) => channel.buffer);
        worker.postMessage(message, transfer);
      } catch (error: unknown) {
        this.#pending.delete(id);
        reject(new MusicError("worker-failed", error instanceof Error ? error.message : String(error)));
      }
    });
  }

  /** Cooperative cancel of one render (or every active render when id is omitted). */
  cancel(id?: number): void {
    if (!this.#worker) return;
    const message: CancelMessage = id === undefined ? { type: "cancel" } : { type: "cancel", id };
    this.#worker.postMessage(message);
  }

  /** Hard cancel: terminate the worker immediately; a fresh worker starts on the next render. */
  terminate(): void {
    const worker = this.#worker;
    this.#worker = null;
    if (worker) worker.terminate();
    for (const pending of this.#pending.values()) {
      pending.reject(new MusicError("cancelled", "The render was cancelled."));
    }
    this.#pending.clear();
  }

  #handleMessage(message: RenderWorkerResponse): void {
    const pending = this.#pending.get(message.id);
    if (!pending) return;
    if (message.type === "progress") {
      pending.onProgress?.(message);
      return;
    }
    this.#pending.delete(message.id);
    if (message.type === "done") pending.resolve(message);
    else if (message.type === "cancelled") pending.reject(new MusicError("cancelled", "The render was cancelled."));
    else pending.reject(workerError(message));
  }

  #handleWorkerError(event: ErrorEvent): void {
    const worker = this.#worker;
    this.#worker = null;
    if (worker) worker.terminate();
    const detail = event.message || "The render worker failed.";
    for (const pending of this.#pending.values()) {
      pending.reject(new MusicError("worker-failed", detail));
    }
    this.#pending.clear();
  }
}

/** Create the real demo worker; refuses outside a build with VITE_DSP_DEMO_MUSIC=1. */
function createMusicRenderWorker(): Worker {
  assertMusicDemoBuildEnabled();
  if (typeof Worker === "undefined") {
    throw new MusicError("worker-unavailable", "This browser does not support module workers.");
  }
  return new Worker(new URL("./render.worker.ts", import.meta.url), { type: "module" });
}
