/**
 * Worker-side driver: one render at a time, latest request wins, one cached
 * verified wasm module for the worker's lifetime. Cooperative cancel sets a
 * token observed by the render loop between blocks; the hard cancel path is
 * `worker.terminate()` on the client side (`workerClient.ts`).
 */

import { analysePassage } from "./analysis";
import { MusicError, musicErrorText } from "./errors";
import type { VerifiedHarmonicsModule } from "./harmonicsWasm";
import type { RenderPhase, RenderRequestMessage, RenderWorkerRequest, RenderWorkerResponse } from "./protocol";
import { cancellationChecker, renderPassage } from "./renderCore";
import type { SpeedEstimate } from "./speed";

export interface MusicRenderWorkerOptions {
  readonly loadModule: () => Promise<VerifiedHarmonicsModule>;
  readonly now?: () => number;
  readonly yieldFn?: () => Promise<void>;
  readonly yieldEveryMs?: number;
  readonly progressIntervalMs?: number;
}

type Post = (message: RenderWorkerResponse, transfer?: Transferable[]) => void;

function errorCode(error: unknown): string {
  if (error instanceof MusicError) return error.code;
  if (error && typeof error === "object" && "code" in error && typeof (error as { code: unknown }).code === "string") {
    return (error as { code: string }).code;
  }
  return "render-failed";
}

export class MusicRenderWorker {
  readonly #post: Post;
  readonly #options: MusicRenderWorkerOptions;
  #modulePromise: Promise<VerifiedHarmonicsModule> | null = null;
  #activeToken: { cancelled: boolean } | null = null;
  #activeId: number | null = null;
  #activeRun: Promise<void> | null = null;
  #pending: RenderRequestMessage | null = null;
  readonly #waiters = new Map<number, () => void>();

  constructor(post: Post, options: MusicRenderWorkerOptions) {
    this.#post = post;
    this.#options = options;
  }

  /**
   * Handle one message. Returns a promise that settles when that render
   * message has posted done/cancelled/error (or immediately for cancel).
   */
  handleMessage(message: RenderWorkerRequest): Promise<void> {
    if (message.type === "cancel") {
      this.#cancel(message.id);
      return Promise.resolve();
    }
    return new Promise<void>((resolve) => {
      this.#waiters.set(message.id, resolve);
      if (this.#activeRun !== null) {
        if (this.#pending !== null) {
          // Latest wins: the superseded pending request was never started.
          this.#post({ type: "cancelled", id: this.#pending.id });
          this.#settle(this.#pending.id);
        }
        this.#activeToken!.cancelled = true;
        this.#pending = message;
        return;
      }
      void this.#start(message);
    });
  }

  #settle(id: number): void {
    const resolve = this.#waiters.get(id);
    if (resolve) {
      this.#waiters.delete(id);
      resolve();
    }
  }

  #cancel(id?: number): void {
    if (this.#pending !== null && (id === undefined || this.#pending.id === id)) {
      const pending = this.#pending;
      this.#pending = null;
      this.#post({ type: "cancelled", id: pending.id });
      this.#settle(pending.id);
    }
    if (this.#activeToken !== null && this.#activeId !== null && (id === undefined || this.#activeId === id)) {
      this.#activeToken.cancelled = true;
    }
  }

  #loadModule(): Promise<VerifiedHarmonicsModule> {
    if (this.#modulePromise === null) {
      this.#modulePromise = this.#options.loadModule().catch((error: unknown) => {
        this.#modulePromise = null;
        throw error;
      });
    }
    return this.#modulePromise;
  }

  async #start(message: RenderRequestMessage): Promise<void> {
    const token = { cancelled: false };
    this.#activeToken = token;
    this.#activeId = message.id;
    const run = this.#run(message, token).finally(() => {
      if (this.#activeId === message.id) {
        this.#activeId = null;
        this.#activeToken = null;
        this.#activeRun = null;
      }
      this.#settle(message.id);
      const next = this.#pending;
      this.#pending = null;
      if (next !== null && this.#activeRun === null) {
        void this.#start(next);
      }
    });
    this.#activeRun = run;
    await run;
  }

  async #run(message: RenderRequestMessage, token: { cancelled: boolean }): Promise<void> {
    const total = message.dry[0]?.length ?? 0;
    const now = this.#options.now ?? (() => performance.now());
    const progress = (
      phase: RenderPhase,
      done: number,
      totalFrames = total,
      speed: SpeedEstimate | null = null,
    ) => {
      this.#post({ type: "progress", id: message.id, phase, done, total: totalFrames, speed });
    };
    const check = () => {
      if (token.cancelled) throw new MusicError("cancelled", "The render was cancelled.");
    };
    try {
      progress("loading", 0);
      let module: VerifiedHarmonicsModule;
      try {
        module = await this.#loadModule();
      } catch (error: unknown) {
        if (token.cancelled) throw new MusicError("cancelled", "The render was cancelled.");
        throw error;
      }
      check();
      progress("constructing", 0);
      const result = await renderPassage(module, message.dry, message.sampleRate, message.systemId, {
        onProgress: (done, totalFrames, speed) => {
          this.#post({
            type: "progress",
            id: message.id,
            phase: "rendering",
            done,
            total: totalFrames,
            speed,
          });
        },
        checkCancelled: cancellationChecker(token),
        now: this.#options.now,
        yieldFn: this.#options.yieldFn,
        yieldEveryMs: this.#options.yieldEveryMs,
        progressIntervalMs: this.#options.progressIntervalMs,
      });
      check();
      const analyseStart = now();
      this.#post({
        type: "progress",
        id: message.id,
        phase: "analysing",
        done: total,
        total,
        speed: result.speed,
      });
      const analysis = analysePassage(message.dry, result.wet, message.sampleRate);
      if (!analysis.lag.ok) {
        throw new MusicError(
          "lag-check-failed",
          `The Harmonics side is not sample-aligned (correlation peak at lag ${String(analysis.lag.peakLag)} frames).`,
        );
      }
      check();
      const wet: Float32Array[] = result.wet.map((channel) => {
        const out = new Float32Array(channel.length);
        for (let i = 0; i < channel.length; i += 1) out[i] = channel[i]!;
        return out;
      });
      const timing = {
        constructionSeconds: result.timing.constructionSeconds,
        renderSeconds: result.timing.renderSeconds,
        totalSeconds: result.timing.totalSeconds + (now() - analyseStart) / 1000,
      };
      this.#post(
        {
          type: "done",
          id: message.id,
          wet,
          analysis,
          abiVersion: result.abiVersion,
          latencyFrames: result.latencyFrames,
          timing,
          speed: result.speed,
        },
        wet.map((channel) => channel.buffer),
      );
    } catch (error: unknown) {
      if (token.cancelled || (error instanceof MusicError && error.code === "cancelled")) {
        this.#post({ type: "cancelled", id: message.id });
      } else {
        this.#post({
          type: "error",
          id: message.id,
          code: errorCode(error),
          message: musicErrorText(error),
        });
      }
    }
  }
}
