/**
 * Module worker entry for "Your music". Vite emits this as a same-origin
 * worker chunk with the pinned wasm emitted as a hashed asset URL. The
 * worker fetches the wasm, checks its size and SHA-256 against the lock and
 * instantiates it once for its lifetime.
 */

import lock from "../../assets/wasm/harmonics.lock.json";
import wasmUrl from "../../assets/wasm/harmonics-2-3598832c.wasm?url";
import { MusicError } from "./errors";
import { loadHarmonicsWasm } from "./harmonicsWasm";
import { MusicRenderWorker } from "./renderWorkerCore";
import type { RenderWorkerRequest, RenderWorkerResponse } from "./protocol";

interface WorkerScope {
  onmessage: ((event: MessageEvent<RenderWorkerRequest>) => void) | null;
  postMessage(message: RenderWorkerResponse, transfer?: Transferable[]): void;
}

const scope = self as unknown as WorkerScope;

const controller = new MusicRenderWorker(
  (message, transfer) => scope.postMessage(message, transfer ?? []),
  {
    loadModule: async () => {
      let response: Response;
      try {
        response = await fetch(wasmUrl);
      } catch (error: unknown) {
        const detail = error instanceof Error ? error.message : String(error);
        throw new MusicError("asset-invalid", `Could not fetch the Harmonics renderer (${detail}).`);
      }
      if (!response.ok) {
        throw new MusicError(
          "asset-invalid",
          `Could not fetch the Harmonics renderer (HTTP ${String(response.status)}).`,
        );
      }
      const bytes = await response.arrayBuffer();
      if (bytes.byteLength !== lock.size) {
        throw new MusicError(
          "asset-invalid",
          `Harmonics renderer is ${String(bytes.byteLength)} bytes; the lock pins ${String(lock.size)} bytes.`,
        );
      }
      return loadHarmonicsWasm(bytes, lock.sha256);
    },
    now: () => performance.now(),
  },
);

scope.onmessage = (event: MessageEvent<RenderWorkerRequest>) => {
  void controller.handleMessage(event.data);
};
