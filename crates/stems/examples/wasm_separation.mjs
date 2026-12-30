// Run crates/stems/examples/wasm_separation.rs under Node's node:wasi and
// compare its raw f32 output with the same native run (max abs difference).
//
// usage:
//   node wasm_separation.mjs --wasm <file.wasm> --native <bin>
//        --work <dir> --mode fixture|model [--model-dir <dir>]
//        [--layout four|six] [--block 1024]
import { spawnSync } from "node:child_process";
import { existsSync, mkdirSync, readFileSync, rmSync } from "node:fs";
import path from "node:path";
import { WASI } from "node:wasi";

function parseArgs() {
  const a = process.argv.slice(2);
  const o = { mode: "fixture", layout: "four", block: "1024" };
  for (let i = 0; i < a.length; i++) {
    const k = a[i];
    if (k === "--wasm") o.wasm = path.resolve(a[++i]);
    else if (k === "--native") o.native = path.resolve(a[++i]);
    else if (k === "--work") o.work = path.resolve(a[++i]);
    else if (k === "--mode") o.mode = a[++i];
    else if (k === "--model-dir") o.modelDir = path.resolve(a[++i]);
    else if (k === "--layout") o.layout = a[++i];
    else if (k === "--block") o.block = a[++i];
    else throw new Error(`unknown argument ${k}`);
  }
  if (!o.wasm || !o.native || !o.work) {
    throw new Error("--wasm, --native and --work are required");
  }
  if (o.mode === "model" && !o.modelDir) {
    throw new Error("--model-dir is required in model mode");
  }
  return o;
}

const opt = parseArgs();
const wasmWork = path.join(opt.work, "wasm");
const nativeWork = path.join(opt.work, "native");
for (const d of [wasmWork, nativeWork]) {
  rmSync(d, { recursive: true, force: true });
  mkdirSync(d, { recursive: true });
}

const extra = opt.mode === "model" ? [opt.layout, opt.block] : [];
const guestArgs = opt.mode === "model"
  ? ["wasm_separation", "model", "/model", "/work", "/work/out.f32", ...extra]
  : ["wasm_separation", "fixture", "/work", "/work/out.f32"];
const nativeArgs = opt.mode === "model"
  ? ["model", opt.modelDir, nativeWork, path.join(nativeWork, "out.f32"), ...extra]
  : ["fixture", nativeWork, path.join(nativeWork, "out.f32")];

const preopens = { "/work": wasmWork };
if (opt.mode === "model") preopens["/model"] = opt.modelDir;
const wasi = new WASI({
  version: "preview1",
  args: guestArgs,
  env: {},
  preopens,
  returnOnExit: true,
});
const mod = new WebAssembly.Module(readFileSync(opt.wasm));
// Node has no audivane host: one CPU (single-threaded under node:wasi) and no
// WebAssembly.Memory limit reported.
const imports = {
  wasi_snapshot_preview1: wasi.wasiImport,
  audivane: { cpus: () => 1, memory_max_bytes: () => 0n },
};
const inst = new WebAssembly.Instance(mod, imports);
const wasmExit = wasi.start(inst);
console.log(`wasm exit=${wasmExit ?? 0}`);

const nativeRun = spawnSync(opt.native, nativeArgs, { encoding: "utf8" });
if (nativeRun.stderr) process.stderr.write(nativeRun.stderr);
if (nativeRun.stdout) process.stdout.write(nativeRun.stdout);
if (nativeRun.status !== 0) {
  throw new Error(`native run exited ${nativeRun.status}`);
}

const wasmFile = path.join(wasmWork, "out.f32");
const nativeFile = path.join(nativeWork, "out.f32");
if (!existsSync(wasmFile) || !existsSync(nativeFile)) {
  throw new Error("missing output file");
}
const wb = readFileSync(wasmFile);
const nb = readFileSync(nativeFile);
const wv = new Float32Array(wb.buffer, wb.byteOffset, wb.byteLength / 4);
const nv = new Float32Array(nb.buffer, nb.byteOffset, nb.byteLength / 4);
let maxAbs = 0;
let maxRef = 0;
const n = Math.min(wv.length, nv.length);
for (let i = 0; i < n; i++) {
  const d = Math.abs(wv[i] - nv[i]);
  if (d > maxAbs) maxAbs = d;
  if (Math.abs(nv[i]) > maxRef) maxRef = Math.abs(nv[i]);
}
const summary = {
  mode: opt.mode,
  wasm_bytes: wb.length,
  native_bytes: nb.length,
  values_equal_len: wv.length === nv.length,
  values: wv.length,
  max_abs_diff: maxAbs,
  max_abs_native: maxRef,
  bit_identical: wb.length === nb.length && wb.equals(nb),
};
console.log(JSON.stringify(summary));
if (!summary.values_equal_len) {
  throw new Error(`output lengths differ: wasm ${wv.length}, native ${nv.length}`);
}
