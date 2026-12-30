// Smoke test for the browser module, no npm dependencies:
//
//   cargo build --release -p audivane-harmonics-wasm --target wasm32-unknown-unknown
//   node crates/harmonics-wasm/smoke.mjs [path/to/audivane_harmonics_wasm.wasm]
//
// Optionally, when HARMONICS_WASM_REFERENCE_DIR names the directory written
// by the native `reference_outputs_when_dir_set` test, compares every
// combination against the native reference f64 output, requires every
// reference file to exist with finite samples, and fails above a max
// absolute difference of 1e-8. Instantiates the .wasm (it imports nothing),
// renders all 8 allowlisted combinations (2 systems x 44.1/48 kHz x
// mono/stereo) for one second, checks pointers, handles, latency, finite and
// non-silent output, checks the wasm exports directly for refusals, slot
// reuse, error-buffer isolation and memory growth during a live render, and
// reports timings, memory pages and module size. Exits nonzero on failure.

import { existsSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { brotliCompressSync, constants } from "node:zlib";

const SYSTEMS = ["set_amp", "class_a_ss_amp"];
const RATES = [44_100, 48_000];
const CHANNELS = [1, 2];
const BLOCK = 1024;
const SCRATCH_CAPACITY = 64;
const PAGE = 65_536;
const EXPECTED_LATENCY = 78;
const REFERENCE_MAX_ABS_TOLERANCE = 1e-8;

const path =
  process.argv[2] ??
  fileURLToPath(
    new URL(
      "../../target/wasm32-unknown-unknown/release/audivane_harmonics_wasm.wasm",
      import.meta.url,
    ),
  );
const referenceDir = process.env.HARMONICS_WASM_REFERENCE_DIR ?? "";
const bytes = readFileSync(path);
const brotli = brotliCompressSync(bytes, {
  params: { [constants.BROTLI_PARAM_QUALITY]: 11 },
}).length;
console.log(`module ${path}`);
console.log(`size ${bytes.length} bytes raw, ${brotli} bytes brotli (q11)`);

let failed = false;
function check(ok, message) {
  if (!ok) {
    failed = true;
    console.error(`FAIL ${message}`);
  }
}

// Every pointer must be nonzero before a view is made over memory.
function requirePtr(ptr, what) {
  if (ptr === 0) {
    check(false, `${what}: null pointer`);
    throw new Error(`${what}: null pointer`);
  }
}

const text = new TextEncoder();

// A handle belongs to one wasm instance. Each renderer binds the instance
// that issued it and only ever drives that instance.
function makeRenderer(instance, handle) {
  const w = instance.exports;
  return {
    instance,
    handle,
    latency: () => w.harmonics_renderer_latency_frames(handle),
    bufferPtr: () => w.harmonics_renderer_buffer_ptr(handle),
    process: (frames) => w.harmonics_renderer_process(handle, frames),
    free: () => w.harmonics_renderer_free(handle),
    f64: (ptr, length) => new Float64Array(w.memory.buffer, ptr, length),
  };
}

function createHost(instance, name) {
  const w = instance.exports;
  const scratchPtr = w.harmonics_scratch_ptr();
  requirePtr(scratchPtr, `${name} scratch`);
  const scratchCapacity = w.harmonics_scratch_capacity();
  return {
    name,
    instance,
    exports: w,
    scratchPtr,
    scratchCapacity,
    pages() {
      return w.memory.buffer.byteLength / PAGE;
    },
    lastError() {
      const len = w.harmonics_last_error_len();
      if (len === 0) return "";
      const ptr = w.harmonics_last_error_ptr();
      requirePtr(ptr, `${name} last error`);
      // Fresh view after any possible memory growth.
      return new TextDecoder().decode(new Uint8Array(w.memory.buffer, ptr, len));
    },
    scratchView(length = scratchCapacity) {
      return new Uint8Array(w.memory.buffer, scratchPtr, length);
    },
    newRenderer(system, rate, channels) {
      const id = text.encode(system);
      if (id.length > scratchCapacity) {
        throw new Error(`system id too long: ${id.length} > ${scratchCapacity}`);
      }
      // Fresh view: a previous call may have grown memory.
      new Uint8Array(w.memory.buffer, scratchPtr, id.length).set(id);
      const handle = w.harmonics_renderer_new(id.length, rate, channels);
      if (handle === 0) return null;
      return makeRenderer(instance, handle);
    },
  };
}

async function newHost(name) {
  const { instance } = await WebAssembly.instantiate(bytes, {});
  return createHost(instance, name);
}

function sameBits(a, b) {
  if (a.length !== b.length) return false;
  const ba = new Uint8Array(a.buffer, a.byteOffset, a.byteLength);
  const bb = new Uint8Array(b.buffer, b.byteOffset, b.byteLength);
  for (let i = 0; i < ba.length; i++) {
    if (ba[i] !== bb[i]) return false;
  }
  return true;
}

// The fixed one-second signal shared with the native reference test.
// Integer-only so the input bits are identical in JS and Rust.
function signalSample(i, c) {
  const a =
    (Math.imul(i, 1103515245) + 12345 + Math.imul(c, 2654435761)) >>> 0;
  const b = (Math.imul(a, 1103515245) + 12345) >>> 0;
  const u = (b >>> 8) / 16_777_216;
  const phase = ((i + c * 137) % 500) / 250 - 1;
  return 0.25 * (u * 2 - 1) + 0.3 * phase;
}

function loadSignal(renderer, ptr, channels, start, frames) {
  const buf = renderer.f64(ptr, channels * BLOCK);
  for (let c = 0; c < channels; c++) {
    for (let i = 0; i < frames; i++) {
      buf[c * BLOCK + i] = signalSample(start + i, c);
    }
  }
}

function capture(renderer, ptr, channels, frames) {
  const buf = renderer.f64(ptr, channels * BLOCK);
  const out = new Float64Array(channels * frames);
  for (let c = 0; c < channels; c++) {
    for (let i = 0; i < frames; i++) {
      out[c * frames + i] = buf[c * BLOCK + i];
    }
  }
  return out;
}

const t0 = performance.now();
const primary = await newHost("primary");
const w = primary.instance.exports;
const abi = w.harmonics_abi_version();
console.log(
  `instantiate ${(performance.now() - t0).toFixed(1)} ms, abi ${abi}, ${primary.pages()} pages`,
);

check(abi === 2, `abi version is ${abi}, expected 2`);
check(
  primary.scratchCapacity === SCRATCH_CAPACITY,
  `scratch capacity ${primary.scratchCapacity}`,
);

// A refused request reports why.
check(
  primary.newRenderer("no_such_system", 48_000, 2) === null,
  "unknown system refused",
);
check(
  primary.lastError().includes("unsupported system"),
  `error message: ${primary.lastError()}`,
);

// Wasm-side checks through the real exports.
{
  const h = await newHost("bad-id");
  const cap = h.exports.harmonics_scratch_capacity();
  check(cap === SCRATCH_CAPACITY, `bad-id scratch capacity ${cap}`);
  for (const len of [cap + 1, 0xffff_ffff]) {
    const handle = h.exports.harmonics_renderer_new(len, 48_000, 2);
    check(handle === 0, `bad id length ${len} refused`);
    check(
      h.lastError().includes("length"),
      `bad id length ${len} error: ${h.lastError()}`,
    );
  }
  check(
    h.exports.harmonics_renderer_new(0, 48_000, 2) === 0,
    "empty id refused",
  );
  check(h.lastError().includes("empty"), `empty id error: ${h.lastError()}`);
  const ok = h.newRenderer("set_amp", 48_000, 2);
  check(ok !== null, `valid construction after refusals: ${h.lastError()}`);
  if (ok) {
    const ptr = ok.bufferPtr();
    check(ptr !== 0, "bad-id buffer pointer");
    if (ptr !== 0) {
      loadSignal(ok, ptr, 2, 0, 32);
      check(ok.process(32) === 0, `bad-id live render: ${h.lastError()}`);
    }
    check(ok.free() === 0, `bad-id free: ${h.lastError()}`);
  }
}

{
  const h = await newHost("non-finite");
  const r = h.newRenderer("set_amp", 48_000, 2);
  check(r !== null, `non-finite construction: ${h.lastError()}`);
  if (r) {
    const ptr = r.bufferPtr();
    check(ptr !== 0, "non-finite buffer pointer");
    if (ptr !== 0) {
      let badIndex = 0;
      for (const bad of [Number.NaN, Number.POSITIVE_INFINITY, Number.NEGATIVE_INFINITY]) {
        const frames = 32;
        const channel = badIndex % 2;
        const frame = badIndex === 2 ? frames - 1 : 5 + badIndex;
        loadSignal(r, ptr, 2, badIndex * 11, frames);
        const buf = r.f64(ptr, 2 * BLOCK);
        buf[channel * BLOCK + frame] = bad;
        const before = new Float64Array(buf);
        const status = r.process(frames);
        check(status === -1, `non-finite ${bad} was not refused`);
        check(
          h.lastError().includes("non-finite input"),
          `non-finite ${bad} error: ${h.lastError()}`,
        );
        const after = r.f64(ptr, 2 * BLOCK);
        check(
          sameBits(before, after),
          `non-finite ${bad} touched the input buffer`,
        );
        badIndex++;
      }
      loadSignal(r, ptr, 2, 0, 32);
      check(r.process(32) === 0, `non-finite recovery: ${h.lastError()}`);
    }
    check(r.free() === 0, `non-finite free: ${h.lastError()}`);
  }
}

{
  const h = await newHost("reuse");
  const first = h.newRenderer("set_amp", 48_000, 2);
  check(first !== null, `reuse first construction: ${h.lastError()}`);
  if (first) {
    const oldHandle = first.handle;
    check(first.free() === 0, `reuse free: ${h.lastError()}`);
    const second = h.newRenderer("class_a_ss_amp", 44_100, 1);
    check(second !== null, `reuse second construction: ${h.lastError()}`);
    if (second) {
      check(
        second.handle !== oldHandle,
        `reused slot kept old handle ${oldHandle}`,
      );
      check(first.process(8) === -1, "stale handle still processes");
      check(first.bufferPtr() === 0, "stale handle still has a buffer");
      check(first.latency() < 0, "stale handle still has latency");
      const ptr = second.bufferPtr();
      check(ptr !== 0, "reuse second buffer pointer");
      if (ptr !== 0) {
        loadSignal(second, ptr, 1, 0, 32);
        check(second.process(32) === 0, `reuse second render: ${h.lastError()}`);
      }
      check(second.free() === 0, `reuse second free: ${h.lastError()}`);
    }
  }
}

{
  const h = await newHost("error-buffer");
  const r = h.newRenderer("set_amp", 48_000, 2);
  check(r !== null, `error-buffer construction: ${h.lastError()}`);
  if (r) {
    const bufPtr = r.bufferPtr();
    check(bufPtr !== 0, "error-buffer buffer pointer");
    check(r.process(0) === -1, "error-buffer bad frame count refused");
    const errorBefore = h.lastError();
    check(
      errorBefore.includes("frame count"),
      `error-buffer initial error: ${errorBefore}`,
    );
    const lenBefore = h.exports.harmonics_last_error_len();
    const ptrBefore = h.exports.harmonics_last_error_ptr();
    check(ptrBefore !== h.scratchPtr, "error buffer aliases scratch buffer");
    if (bufPtr !== 0) {
      check(ptrBefore !== bufPtr, "error buffer aliases renderer buffer");
    }
    // Write inputs directly, without calling an export that clears the error.
    h.scratchView().fill(0xab);
    if (bufPtr !== 0) {
      const buf = r.f64(bufPtr, 2 * BLOCK);
      buf.fill(0.123456789);
      buf[0] = Number.NaN;
    }
    check(
      h.exports.harmonics_last_error_len() === lenBefore,
      "error length changed after writing inputs",
    );
    check(
      h.exports.harmonics_last_error_ptr() === ptrBefore,
      "error pointer changed after writing inputs",
    );
    check(
      h.lastError() === errorBefore,
      `error text changed after writing inputs: ${h.lastError()}`,
    );
    check(r.free() === 0, `error-buffer free: ${h.lastError()}`);
  }
}

{
  // Handles are per wasm instance: each wrapper drives only its own instance.
  const a = await newHost("two A");
  const b = await newHost("two B");
  const ra = a.newRenderer("set_amp", 48_000, 2);
  const rb = b.newRenderer("class_a_ss_amp", 44_100, 1);
  check(ra !== null, `two-instance A construction: ${a.lastError()}`);
  check(rb !== null, `two-instance B construction: ${b.lastError()}`);
  if (ra && rb) {
    check(ra.instance === a.instance, "wrapper A bound to another instance");
    check(rb.instance === b.instance, "wrapper B bound to another instance");
    const frames = 256;
    const ptrA = ra.bufferPtr();
    const ptrB = rb.bufferPtr();
    check(ptrA !== 0 && ptrB !== 0, "two-instance buffer pointers");
    if (ptrA !== 0 && ptrB !== 0) {
      loadSignal(ra, ptrA, 2, 0, frames);
      loadSignal(rb, ptrB, 1, 0, frames);
      check(ra.process(frames) === 0, `two-instance A render: ${a.lastError()}`);
      const outA = capture(ra, ptrA, 2, frames);
      check(rb.process(frames) === 0, `two-instance B render: ${b.lastError()}`);
      const outB = capture(rb, ptrB, 1, frames);
      // Processing B must not touch A's buffer.
      check(
        sameBits(outA, capture(ra, ptrA, 2, frames)),
        "instance B processing touched instance A buffer",
      );
      // Each wrapper matches a control built in its own instance.
      const ca = a.newRenderer("set_amp", 48_000, 2);
      const cb = b.newRenderer("class_a_ss_amp", 44_100, 1);
      check(ca !== null && cb !== null, "two-instance controls constructed");
      if (ca && cb) {
        const caPtr = ca.bufferPtr();
        const cbPtr = cb.bufferPtr();
        check(caPtr !== 0 && cbPtr !== 0, "two-instance control pointers");
        if (caPtr !== 0 && cbPtr !== 0) {
          loadSignal(ca, caPtr, 2, 0, frames);
          loadSignal(cb, cbPtr, 1, 0, frames);
          check(ca.process(frames) === 0, `two-instance A control: ${a.lastError()}`);
          check(cb.process(frames) === 0, `two-instance B control: ${b.lastError()}`);
          check(
            sameBits(outA, capture(ca, caPtr, 2, frames)),
            "wrapper A drive did not match instance A control",
          );
          check(
            sameBits(outB, capture(cb, cbPtr, 1, frames)),
            "wrapper B drive did not match instance B control",
          );
        }
        check(ca.free() === 0 && cb.free() === 0, "two-instance controls freed");
      }
    }
    check(ra.free() === 0 && rb.free() === 0, "two-instance renderers freed");
  }
}

{
  // Memory growth while a renderer is live detaches old views; rebuild them
  // and keep rendering bit-for-bit like an untouched control.
  const a = await newHost("grow");
  const b = await newHost("grow control");
  const ra = a.newRenderer("set_amp", 48_000, 2);
  const rb = b.newRenderer("set_amp", 48_000, 2);
  check(ra !== null, `grow construction: ${a.lastError()}`);
  check(rb !== null, `grow control construction: ${b.lastError()}`);
  if (ra && rb) {
    const frames = 256;
    const ptrA = ra.bufferPtr();
    const ptrB = rb.bufferPtr();
    check(ptrA !== 0 && ptrB !== 0, "grow buffer pointers");
    if (ptrA !== 0 && ptrB !== 0) {
      loadSignal(ra, ptrA, 2, 0, frames);
      loadSignal(rb, ptrB, 2, 0, frames);
      check(ra.process(frames) === 0, `grow prefix A: ${a.lastError()}`);
      check(rb.process(frames) === 0, `grow prefix control: ${b.lastError()}`);
      check(
        sameBits(
          capture(ra, ptrA, 2, frames),
          capture(rb, ptrB, 2, frames),
        ),
        "grow prefix differed from control",
      );
      const oldView = ra.f64(ptrA, 2 * BLOCK);
      const beforePages = a.pages();
      const previousPages = ra.instance.exports.memory.grow(1);
      check(
        previousPages === beforePages,
        `memory.grow returned ${previousPages} pages, expected ${beforePages}`,
      );
      check(
        a.pages() === beforePages + 1,
        `memory.grow did not grow: ${beforePages} -> ${a.pages()}`,
      );
      check(
        oldView.buffer.byteLength === 0,
        "old view was not detached by memory.grow",
      );
      // Rebuild scratch and buffer views on the grown instance.
      a.scratchView().fill(0);
      check(ra.bufferPtr() === ptrA, "buffer pointer moved after growth");
      loadSignal(ra, ptrA, 2, frames, frames);
      loadSignal(rb, ptrB, 2, frames, frames);
      check(ra.process(frames) === 0, `grow continuation: ${a.lastError()}`);
      check(rb.process(frames) === 0, `grow control continuation: ${b.lastError()}`);
      check(
        sameBits(
          capture(ra, ptrA, 2, frames),
          capture(rb, ptrB, 2, frames),
        ),
        "continuation after memory.grow differed from control",
      );
    }
    check(ra.free() === 0 && rb.free() === 0, "grow renderers freed");
  }
}

function readReference(refPath, expected) {
  const raw = readFileSync(refPath);
  if (raw.length !== expected * 8) {
    throw new Error(`${raw.length} bytes, expected ${expected * 8}`);
  }
  const view = new DataView(raw.buffer, raw.byteOffset, raw.byteLength);
  const out = new Float64Array(expected);
  for (let i = 0; i < expected; i++) {
    const value = view.getFloat64(i * 8, true);
    if (!Number.isFinite(value)) {
      throw new Error(`non-finite reference sample at ${i}`);
    }
    out[i] = value;
  }
  return out;
}

for (const system of SYSTEMS) {
  for (const rate of RATES) {
    for (const channels of CHANNELS) {
      const label = `${system} ${rate} Hz x${channels}`;
      const frames = rate; // one second
      const samples = frames * channels;
      const before = primary.pages();
      let t = performance.now();
      let r;
      try {
        r = primary.newRenderer(system, rate, channels);
      } catch (e) {
        console.error(
          `FAIL ${label}: trap during construction: ${e} (${primary.lastError()})`,
        );
        process.exit(1);
      }
      const buildMs = performance.now() - t;
      if (r === null) {
        check(false, `${label}: construction failed: ${primary.lastError()}`);
        continue;
      }
      const latency = r.latency();
      check(
        latency === EXPECTED_LATENCY,
        `${label}: latency ${latency}, expected ${EXPECTED_LATENCY} (${primary.lastError()})`,
      );

      const bufPtr = r.bufferPtr();
      if (bufPtr === 0) {
        check(false, `${label}: buffer pointer: ${primary.lastError()}`);
        r.free();
        continue;
      }

      const out = new Float64Array(samples);
      let renderMs = 0;
      let status = 0;
      try {
        for (let start = 0; start < frames; start += BLOCK) {
          const n = Math.min(BLOCK, frames - start);
          // Fresh view after any possible memory growth; planar at c * BLOCK.
          let buf = r.f64(bufPtr, channels * BLOCK);
          for (let c = 0; c < channels; c++) {
            for (let i = 0; i < n; i++) {
              buf[c * BLOCK + i] = signalSample(start + i, c);
            }
          }
          t = performance.now();
          status = r.process(n);
          renderMs += performance.now() - t;
          if (status !== 0) {
            check(false, `${label}: process at ${start}: ${primary.lastError()}`);
            break;
          }
          buf = r.f64(bufPtr, channels * BLOCK);
          for (let c = 0; c < channels; c++) {
            for (let i = 0; i < n; i++) {
              out[c * frames + start + i] = buf[c * BLOCK + i];
            }
          }
        }
      } catch (e) {
        console.error(
          `FAIL ${label}: trap during render: ${e} (${primary.lastError()})`,
        );
        process.exit(1);
      }
      check(samples > 0, label);

      let finite = true;
      let peak = 0;
      let energy = 0;
      for (const s of out) {
        if (!Number.isFinite(s)) finite = false;
        peak = Math.max(peak, Math.abs(s));
        energy += s * s;
      }
      check(finite, `${label}: non-finite output`);
      check(energy > 0, `${label}: silent output`);
      const peakPages = primary.pages();

      let referenceText = "";
      if (referenceDir) {
        const refPath = join(referenceDir, `${system}_${rate}_${channels}ch.f64`);
        if (!existsSync(refPath)) {
          check(false, `${label}: reference missing (${refPath})`);
          referenceText = `, reference missing (${refPath})`;
        } else {
          let ref = null;
          try {
            ref = readReference(refPath, samples);
          } catch (e) {
            check(false, `${label}: reference ${refPath}: ${e.message}`);
          }
          if (ref !== null) {
            let maxAbs = 0;
            let sumSq = 0;
            for (let i = 0; i < samples; i++) {
              const d = Math.abs(out[i] - ref[i]);
              if (d > maxAbs) maxAbs = d;
              sumSq += d * d;
            }
            const rms = Math.sqrt(sumSq / samples);
            check(
              Number.isFinite(maxAbs),
              `${label}: reference max abs diff is not finite: ${maxAbs}`,
            );
            check(
              Number.isFinite(rms),
              `${label}: reference rms diff is not finite: ${rms}`,
            );
            check(
              maxAbs <= REFERENCE_MAX_ABS_TOLERANCE,
              `${label}: reference max abs diff ${maxAbs} exceeds ${REFERENCE_MAX_ABS_TOLERANCE}`,
            );
            referenceText =
              `, ref max abs diff ${maxAbs.toExponential(3)}, rms diff ${rms.toExponential(3)}`;
          }
        }
      }

      const freeStatus = r.free();
      check(freeStatus === 0, `${label}: free: ${primary.lastError()}`);
      check(
        r.bufferPtr() === 0,
        `${label}: freed handle still has a buffer`,
      );
      check(
        r.process(1) === -1,
        `${label}: freed handle still processes`,
      );
      check(
        r.latency() < 0,
        `${label}: freed handle still has latency`,
      );

      console.log(
        `${label}: construct ${buildMs.toFixed(1)} ms, render 1 s ${renderMs.toFixed(1)} ms ` +
          `(${(1000 / renderMs).toFixed(1)}x real time), latency ${latency} frames, ` +
          `peak ${peak.toFixed(4)}, finite ${finite}, pages ${before} -> ${peakPages} ` +
          `(${((peakPages * PAGE) / 2 ** 20).toFixed(1)} MiB)${referenceText}`,
      );
    }
  }
}

console.log(failed ? "FAILED" : "ok");
process.exit(failed ? 1 : 0);
