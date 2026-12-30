/**
 * Provenance: ported from Audivane ABX
 * `packages/engine-browser/src/harmonics-wasm.ts` at commit
 * 026f0e491937cee3d30cebc95bbcaa6e306c9850 (source file SHA-256
 * a5ae62e3dd41c8462f4cc66d385afbbff0bd6a7423d0d7cd0fedb72d1e220655).
 * Changes for the DSP demo: the block size comes from the vendored lock
 * module and SHA-256 is local; the ABI/pointer/error semantics are unchanged.
 *
 * Hand-written adaptor for the isolated Harmonics browser module.
 *
 * The module is a raw C ABI (no bindings generator): one `.wasm` whose bytes
 * are pinned by SHA-256 for the caller and whose ABI version is checked before
 * any other export is used. Every exported pointer is checked for null and
 * re-viewed against the current `WebAssembly.Memory.buffer` after any call that
 * may have grown memory, because growth detaches every existing typed-array
 * view. Errors carry a stable code and the module's last error text.
 *
 * A renderer owns its fixed planar Float64 buffer (`channel c` at `c * 1024`)
 * and carries state between `processBlock` calls. Callers must `free()` every
 * renderer on every exit path; `free()` is idempotent.
 */

import { sha256Hex } from "./hash";
import {
  HARMONICS_WASM_ABI_VERSION,
  HARMONICS_WASM_BLOCK_FRAMES,
  HARMONICS_WASM_MAX_CHANNELS,
  HARMONICS_WASM_RATES,
  HARMONICS_WASM_SYSTEMS,
} from "./lock";

export {
  HARMONICS_WASM_ABI_VERSION,
  HARMONICS_WASM_BLOCK_FRAMES,
  HARMONICS_WASM_MAX_CHANNELS,
  HARMONICS_WASM_RATES,
  HARMONICS_WASM_SYSTEMS,
};

export type HarmonicsWasmErrorCode =
  | "invalid-input"
  | "invalid-configuration"
  | "invalid-expected-hash"
  | "hash-mismatch"
  | "invalid-wasm"
  | "missing-export"
  | "abi-version-mismatch"
  | "system-id-too-long"
  | "unsupported-system"
  | "unsupported-configuration"
  | "renderer-creation-failed"
  | "invalid-handle"
  | "invalid-latency"
  | "null-pointer"
  | "buffer-unavailable"
  | "invalid-frames"
  | "non-finite-input"
  | "non-finite-output"
  | "process-failed"
  | "wasm-trap"
  | "renderer-freed"
  | "free-failed";

class HarmonicsWasmError extends Error {
  readonly code: HarmonicsWasmErrorCode;
  /** Last error text returned by the module, when one was available. */
  readonly lastError: string | null;

  constructor(
    code: HarmonicsWasmErrorCode,
    message: string,
    lastError: string | null = null,
  ) {
    const detail = lastError !== null && lastError.length > 0 ? lastError : null;
    super(detail === null ? message : `${message}: ${detail}`);
    this.name = "HarmonicsWasmError";
    this.code = code;
    this.lastError = detail;
  }
}

interface HarmonicsWasmExports {
  readonly memory: WebAssembly.Memory;
  harmonics_abi_version(): number;
  harmonics_scratch_ptr(): number;
  harmonics_scratch_capacity(): number;
  harmonics_renderer_new(idLength: number, rate: number, channels: number): number;
  harmonics_renderer_buffer_ptr(handle: number): number;
  harmonics_renderer_latency_frames(handle: number): number;
  harmonics_renderer_process(handle: number, frames: number): number;
  harmonics_renderer_free(handle: number): number;
  harmonics_last_error_ptr(): number;
  harmonics_last_error_len(): number;
}

/** A single renderer's fixed planar Float64 buffer, channel `c` at `c * 1024`. */
export interface HarmonicsRenderer {
  readonly systemId: string;
  readonly sampleRate: number;
  readonly channels: 1 | 2;
  readonly latencyFrames: number;
  /** True once `free()` has run; subsequent calls refuse the stale handle. */
  readonly freed: boolean;
  /**
   * Copy `frames` samples of each planar input channel into the renderer's
   * buffer, run the stage in place, and copy the processed first `frames`
   * samples into `outputs`. Input and output arrays may alias. Frames must be
   * an integer in 1..=1024. Non-finite input or output is refused by the
   * module and surfaced as a structured error.
   */
  processBlock(
    inputs: readonly Float64Array[],
    outputs: readonly Float64Array[],
    frames: number,
  ): void;
  /** Release the module handle. Idempotent; throws only if the module refuses a live handle. */
  free(): void;
}

export interface VerifiedHarmonicsModule {
  readonly abiVersion: number;
  /** Construct one fresh renderer for a stock system and rate/channels. */
  newRenderer(systemId: string, sampleRate: number, channels: 1 | 2): HarmonicsRenderer;
}

function errorText(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

function errorCodeForLast(lastError: string, fallback: HarmonicsWasmErrorCode): HarmonicsWasmErrorCode {
  if (/non-finite input/i.test(lastError)) return "non-finite-input";
  if (/non-finite output/i.test(lastError)) return "non-finite-output";
  if (/unsupported system/i.test(lastError)) return "unsupported-system";
  if (/unsupported sample rate|unsupported channel count/i.test(lastError)) {
    return "unsupported-configuration";
  }
  if (/frame count/i.test(lastError)) return "invalid-frames";
  if (/invalid renderer handle/i.test(lastError)) return "invalid-handle";
  return fallback;
}

function asBytes(input: Uint8Array | ArrayBuffer): Uint8Array {
  if (input instanceof Uint8Array) return input;
  if (input instanceof ArrayBuffer) return new Uint8Array(input);
  throw new HarmonicsWasmError(
    "invalid-input",
    "Harmonics WASM bytes must be a Uint8Array or ArrayBuffer",
  );
}

function lastErrorText(w: HarmonicsWasmExports): string {
  const length = w.harmonics_last_error_len();
  if (length === 0) return "";
  const pointer = w.harmonics_last_error_ptr();
  if (pointer === 0) return "instrument last-error pointer was null";
  if (pointer + length > w.memory.buffer.byteLength) {
    return "last-error range exceeded WASM memory";
  }
  // Fresh view after the calls above and before any later memory growth.
  return new TextDecoder().decode(new Uint8Array(w.memory.buffer, pointer, length));
}

function trapDetail(w: HarmonicsWasmExports, trap: unknown): string {
  try {
    const last = lastErrorText(w);
    if (last.length > 0) return last;
  } catch {
    // A trap can leave the module unable to report its last error; keep the
    // platform trap text so the failure is still actionable.
  }
  return errorText(trap);
}

class WasmHarmonicsRenderer implements HarmonicsRenderer {
  readonly systemId: string;
  readonly sampleRate: number;
  readonly channels: 1 | 2;
  readonly latencyFrames: number;
  #freed = false;
  readonly #w: HarmonicsWasmExports;
  readonly #handle: number;
  readonly #bufferPointer: number;

  constructor(
    w: HarmonicsWasmExports,
    handle: number,
    systemId: string,
    sampleRate: number,
    channels: 1 | 2,
    latencyFrames: number,
    bufferPointer: number,
  ) {
    this.#w = w;
    this.#handle = handle;
    this.systemId = systemId;
    this.sampleRate = sampleRate;
    this.channels = channels;
    this.latencyFrames = latencyFrames;
    this.#bufferPointer = bufferPointer;
  }

  get freed(): boolean {
    return this.#freed;
  }

  #bufferView(): Float64Array {
    const samples = this.channels * HARMONICS_WASM_BLOCK_FRAMES;
    const byteLength = samples * Float64Array.BYTES_PER_ELEMENT;
    const pointer = this.#bufferPointer;
    if (pointer <= 0) {
      throw new HarmonicsWasmError("null-pointer", "Harmonics renderer buffer pointer was null");
    }
    if (pointer + byteLength > this.#w.memory.buffer.byteLength) {
      throw new HarmonicsWasmError(
        "buffer-unavailable",
        `Harmonics renderer buffer at ${String(pointer)} (${String(byteLength)} bytes) ` +
          "exceeds WASM memory",
      );
    }
    try {
      // A fresh view is required after every call that may grow memory.
      return new Float64Array(this.#w.memory.buffer, pointer, samples);
    } catch (error: unknown) {
      throw new HarmonicsWasmError(
        "buffer-unavailable",
        `Harmonics renderer buffer view could not be created (${errorText(error)})`,
      );
    }
  }

  processBlock(
    inputs: readonly Float64Array[],
    outputs: readonly Float64Array[],
    frames: number,
  ): void {
    if (this.#freed) {
      throw new HarmonicsWasmError("renderer-freed", "Harmonics renderer has already been freed");
    }
    if (!Number.isInteger(frames) || frames < 1 || frames > HARMONICS_WASM_BLOCK_FRAMES) {
      throw new HarmonicsWasmError(
        "invalid-frames",
        `Harmonics frame count ${String(frames)} is outside 1..=${String(HARMONICS_WASM_BLOCK_FRAMES)}`,
      );
    }
    if (!Array.isArray(inputs) || !Array.isArray(outputs) ||
        inputs.length !== this.channels || outputs.length !== this.channels) {
      throw new HarmonicsWasmError(
        "invalid-input",
        `Harmonics renderer expects ${String(this.channels)} planar input and output channel(s)`,
      );
    }
    for (let channel = 0; channel < this.channels; channel += 1) {
      if (!(inputs[channel] instanceof Float64Array) || !(outputs[channel] instanceof Float64Array)) {
        throw new HarmonicsWasmError(
          "invalid-input",
          `Harmonics planar channel ${String(channel)} must be a Float64Array`,
        );
      }
      if (inputs[channel].length < frames || outputs[channel].length < frames) {
        throw new HarmonicsWasmError(
          "invalid-input",
          `Harmonics planar channel ${String(channel)} has fewer than ${String(frames)} samples`,
        );
      }
    }
    let view = this.#bufferView();
    for (let channel = 0; channel < this.channels; channel += 1) {
      const start = channel * HARMONICS_WASM_BLOCK_FRAMES;
      view.set(inputs[channel]!.subarray(0, frames), start);
    }
    let status: number;
    try {
      status = this.#w.harmonics_renderer_process(this.#handle, frames);
    } catch (error: unknown) {
      if (error instanceof WebAssembly.RuntimeError) {
        throw new HarmonicsWasmError(
          "wasm-trap",
          `Harmonics renderer trapped processing ${String(frames)} frames`,
          trapDetail(this.#w, error),
        );
      }
      throw error;
    }
    if (status !== 0) {
      const last = lastErrorText(this.#w);
      throw new HarmonicsWasmError(
        errorCodeForLast(last, "process-failed"),
        `Harmonics renderer failed processing ${String(frames)} frames`,
        last,
      );
    }
    // Re-view after the call in case the module grew memory.
    view = this.#bufferView();
    for (let channel = 0; channel < this.channels; channel += 1) {
      const start = channel * HARMONICS_WASM_BLOCK_FRAMES;
      outputs[channel]!.set(view.subarray(start, start + frames), 0);
    }
  }

  free(): void {
    if (this.#freed) return;
    this.#freed = true;
    const status = this.#w.harmonics_renderer_free(this.#handle);
    if (status !== 0) {
      const last = lastErrorText(this.#w);
      throw new HarmonicsWasmError(
        "free-failed",
        `Harmonics renderer free failed for handle ${String(this.#handle)}`,
        last,
      );
    }
  }
}

class VerifiedModule implements VerifiedHarmonicsModule {
  readonly abiVersion = HARMONICS_WASM_ABI_VERSION;
  readonly #w: HarmonicsWasmExports;

  constructor(w: HarmonicsWasmExports) {
    this.#w = w;
  }

  newRenderer(systemId: string, sampleRate: number, channels: 1 | 2): HarmonicsRenderer {
    if (typeof systemId !== "string" || systemId.length === 0) {
      throw new HarmonicsWasmError("invalid-configuration", "Harmonics system id must be a non-empty string");
    }
    if (!Number.isSafeInteger(sampleRate) || sampleRate <= 0) {
      throw new HarmonicsWasmError(
        "invalid-configuration",
        `Harmonics sample rate ${String(sampleRate)} is invalid`,
      );
    }
    if (channels !== 1 && channels !== 2) {
      throw new HarmonicsWasmError(
        "invalid-configuration",
        `Harmonics channel count ${String(channels)} must be 1 or 2`,
      );
    }
    const id = new TextEncoder().encode(systemId);
    const capacity = this.#w.harmonics_scratch_capacity();
    if (id.length > capacity) {
      throw new HarmonicsWasmError(
        "system-id-too-long",
        `Harmonics system id is ${String(id.length)} bytes; scratch capacity is ${String(capacity)}`,
      );
    }
    const scratch = this.#w.harmonics_scratch_ptr();
    if (scratch === 0) {
      throw new HarmonicsWasmError("null-pointer", "Harmonics scratch pointer was null");
    }
    if (scratch + id.length > this.#w.memory.buffer.byteLength) {
      throw new HarmonicsWasmError("buffer-unavailable", "Harmonics scratch range exceeds WASM memory");
    }
    // Fresh view before the call; renderer_new may grow memory afterwards.
    new Uint8Array(this.#w.memory.buffer, scratch, id.length).set(id);
    let handle: number;
    try {
      handle = this.#w.harmonics_renderer_new(id.length, sampleRate, channels);
    } catch (error: unknown) {
      if (error instanceof WebAssembly.RuntimeError) {
        throw new HarmonicsWasmError(
          "wasm-trap",
          `Harmonics renderer creation trapped for ${JSON.stringify(systemId)} at ` +
            `${String(sampleRate)} Hz/${String(channels)} ch`,
          trapDetail(this.#w, error),
        );
      }
      throw error;
    }
    if (handle === 0) {
      const last = lastErrorText(this.#w);
      throw new HarmonicsWasmError(
        errorCodeForLast(last, "renderer-creation-failed"),
        `Harmonics renderer creation failed for ${JSON.stringify(systemId)} at ` +
          `${String(sampleRate)} Hz/${String(channels)} ch`,
        last,
      );
    }
    try {
      const latency = this.#w.harmonics_renderer_latency_frames(handle);
      if (!Number.isSafeInteger(latency) || latency < 0) {
        const last = lastErrorText(this.#w);
        throw new HarmonicsWasmError(
          "invalid-latency",
          `Harmonics renderer reported an invalid latency ${String(latency)}`,
          last,
        );
      }
      const bufferPointer = this.#w.harmonics_renderer_buffer_ptr(handle);
      if (bufferPointer === 0) {
        const last = lastErrorText(this.#w);
        throw new HarmonicsWasmError(
          "null-pointer",
          "Harmonics renderer returned a null buffer pointer",
          last,
        );
      }
      return new WasmHarmonicsRenderer(
        this.#w,
        handle,
        systemId,
        sampleRate,
        channels,
        latency,
        bufferPointer,
      );
    } catch (error: unknown) {
      // Free on every construction failure after the handle exists.
      try {
        this.#w.harmonics_renderer_free(handle);
      } catch {
        // Preserve the construction error.
      }
      throw error;
    }
  }
}

function requireExports(raw: WebAssembly.Exports): HarmonicsWasmExports {
  const exports = raw as unknown as Record<string, unknown>;
  // Check the ABI function first so a mismatched module is refused before any
  // other export is interpreted.
  const abiFunction = exports.harmonics_abi_version;
  if (typeof abiFunction !== "function") {
    throw new HarmonicsWasmError(
      "missing-export",
      "Harmonics WASM module does not export harmonics_abi_version",
    );
  }
  const abi = (abiFunction as () => number)();
  if (abi !== HARMONICS_WASM_ABI_VERSION) {
    throw new HarmonicsWasmError(
      "abi-version-mismatch",
      `Harmonics WASM ABI version ${String(abi)} is unsupported; expected ${String(HARMONICS_WASM_ABI_VERSION)}`,
    );
  }
  if (!(exports.memory instanceof WebAssembly.Memory)) {
    throw new HarmonicsWasmError("missing-export", "Harmonics WASM module does not export memory");
  }
  const functions = [
    "harmonics_scratch_ptr",
    "harmonics_scratch_capacity",
    "harmonics_renderer_new",
    "harmonics_renderer_buffer_ptr",
    "harmonics_renderer_latency_frames",
    "harmonics_renderer_process",
    "harmonics_renderer_free",
    "harmonics_last_error_ptr",
    "harmonics_last_error_len",
  ] as const;
  for (const name of functions) {
    if (typeof exports[name] !== "function") {
      throw new HarmonicsWasmError(
        "missing-export",
        `Harmonics WASM module is missing required export ${name}`,
      );
    }
  }
  return raw as unknown as HarmonicsWasmExports;
}

/**
 * Verify the module SHA-256 and ABI version, then instantiate it. The hash is
 * checked before compilation or instantiation; the ABI version is checked
 * before any other export is called. No caller pointer crosses into WASM.
 */
export async function loadHarmonicsWasm(
  wasmBytes: Uint8Array | ArrayBuffer,
  expectedSha256: string,
): Promise<VerifiedHarmonicsModule> {
  // Copy once at entry so hashing and compilation see the same immutable bytes
  // even if the caller mutates its view while the digest is in flight.
  const source = asBytes(wasmBytes);
  const bytes = new Uint8Array(source.byteLength);
  bytes.set(source);
  if (bytes.byteLength === 0) {
    throw new HarmonicsWasmError("invalid-wasm", "Harmonics WASM module bytes are empty");
  }
  if (typeof expectedSha256 !== "string" || !/^[0-9a-f]{64}$/i.test(expectedSha256)) {
    throw new HarmonicsWasmError(
      "invalid-expected-hash",
      "Harmonics expected WASM SHA-256 must be a 64-character hexadecimal digest",
    );
  }
  const expected = expectedSha256.toLowerCase();
  const actual = await sha256Hex(bytes);
  if (actual !== expected) {
    throw new HarmonicsWasmError(
      "hash-mismatch",
      `Harmonics WASM SHA-256 mismatch: expected ${expected}, got ${actual}`,
    );
  }
  let module: WebAssembly.Module;
  try {
    module = await WebAssembly.compile(bytes as BufferSource);
  } catch (error: unknown) {
    throw new HarmonicsWasmError(
      "invalid-wasm",
      `Harmonics WASM module failed to compile (${errorText(error)})`,
    );
  }
  let instance: WebAssembly.Instance;
  try {
    // The browser module imports nothing; a future import change must fail
    // closed instead of silently resolving host functions.
    instance = await WebAssembly.instantiate(module, {});
  } catch (error: unknown) {
    throw new HarmonicsWasmError(
      "invalid-wasm",
      `Harmonics WASM module failed to instantiate (${errorText(error)})`,
    );
  }
  const exports = requireExports(instance.exports);
  return new VerifiedModule(exports);
}

/** Verify bytes and ABI without constructing a renderer (capability probe). */
export async function verifyHarmonicsWasm(
  wasmBytes: Uint8Array | ArrayBuffer,
  expectedSha256: string,
): Promise<{ readonly abiVersion: number; readonly systemIds: readonly string[] }> {
  const module = await loadHarmonicsWasm(wasmBytes, expectedSha256);
  return Object.freeze({
    abiVersion: module.abiVersion,
    systemIds: HARMONICS_WASM_SYSTEMS,
  });
}
