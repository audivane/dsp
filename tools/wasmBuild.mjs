// Shared boilerplate for the browser-wasm build scripts
// (tools/build-engine-wasm, tools/build-harmonics-wasm): running cargo
// through scratchpad/tools/rigpace, the dirty-tree refusal, toolchain and
// path facts, path remapping, wasm custom-section stripping, the private
// path scan and atomic artifact writes. Each script keeps its own
// remap list, placeholders and manifest shape.

import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { chmodSync, existsSync, realpathSync, renameSync, statSync, writeFileSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { brotliCompressSync, constants as zlibConstants } from "node:zlib";

/** The checkout root one level above tools/ (the script's own directory). */
export function repoRoot(metaUrl) {
  return realpathSync(path.resolve(path.dirname(fileURLToPath(metaUrl)), ".."));
}

export function sha256Hex(bytes) {
  return createHash("sha256").update(bytes).digest("hex");
}

export function brotliSize(bytes) {
  return brotliCompressSync(bytes, { params: { [zlibConstants.BROTLI_PARAM_QUALITY]: 11 } }).length;
}

/** Write via a temp sibling and rename, so a reader never sees half a file. */
export function writeArtifact(filePath, contents, { chmod = false } = {}) {
  const tempPath = `${filePath}.tmp-${process.pid}`;
  writeFileSync(tempPath, contents);
  if (chmod) chmodSync(tempPath, 0o644);
  renameSync(tempPath, filePath);
}

/** Use the Audivane workspace launcher when available in a sibling scratchpad. */
export function createWasmBuild({ tool, repo }) {
  const rigpacePath = path.resolve(repo, "..", "scratchpad", "tools", "rigpace");

  function fail(message) {
    console.error(`${tool}: ${message}`);
    process.exit(1);
  }

  function runCapture(command, commandArgs, options = {}) {
    const result = spawnSync(command, commandArgs, {
      cwd: repo,
      encoding: "utf8",
      ...options,
    });
    if (result.error) fail(`${command}: ${result.error.message}`);
    return result;
  }

  function runChecked(label, command, commandArgs, envExtra = {}) {
    let cmd = command;
    let cmdArgs = commandArgs;
    let spawnEnv = { ...process.env, ...envExtra };
    const launcher = process.env.RIGPACE_UNIT
      ? undefined
      : statSync(rigpacePath, { throwIfNoEntry: false });
    if (launcher?.isFile() && (launcher.mode & 0o111) !== 0) {
      // Keep build-specific variables inside the reservation.
      const envArgs = Object.entries(envExtra).map(([key, value]) => `${key}=${value}`);
      console.log(`[rigpace] ${label}`);
      cmdArgs = ["env", ...envArgs, command, ...commandArgs];
      cmd = rigpacePath;
      spawnEnv = { ...process.env };
    }
    const result = spawnSync(cmd, cmdArgs, {
      cwd: repo,
      stdio: "inherit",
      env: spawnEnv,
    });
    if (result.error) fail(`${label}: ${result.error.message}`);
    if (result.status !== 0) fail(`${label} failed (exit ${result.status})`);
  }

  /**
   * Dirty tree refusal. The manifest records the flag so a --allow-dirty
   * artifact can never be mistaken for one built from committed sources.
   */
  function checkDirtyTree(allowDirty) {
    const statusResult = runCapture("git", ["status", "--porcelain"]);
    if (statusResult.status !== 0) fail("git status failed");
    const dirty = statusResult.stdout.trim().length > 0;
    if (dirty && !allowDirty) {
      console.error(statusResult.stdout.replace(/\s+$/, ""));
      fail("working tree is dirty (use --allow-dirty to build anyway)");
    }
    if (dirty) {
      console.warn("warning: building from a dirty tree; manifest will be marked dirty");
    }
    return dirty;
  }

  function gitCommit() {
    const headResult = runCapture("git", ["rev-parse", "HEAD"]);
    if (headResult.status !== 0) fail("git rev-parse HEAD failed");
    return headResult.stdout.trim();
  }

  function gitShortSha() {
    const shortResult = runCapture("git", ["rev-parse", "--short", "HEAD"]);
    if (shortResult.status !== 0) fail("git rev-parse --short HEAD failed");
    return shortResult.stdout.trim();
  }

  /** `rustc -vV` and the sysroot, for the pinned toolchain when one is given. */
  function rustcInfo(toolchain) {
    const rustcArgs = toolchain ? [`+${toolchain}`] : [];
    const rustcVvResult = runCapture("rustc", [...rustcArgs, "-vV"]);
    if (rustcVvResult.status !== 0) fail(`rustc ${toolchain ? `+${toolchain} ` : ""}-vV failed`);
    const rustcVv = rustcVvResult.stdout.trimEnd();
    const sysrootResult = runCapture("rustc", [...rustcArgs, "--print", "sysroot"]);
    if (sysrootResult.status !== 0) fail(`rustc ${toolchain ? `+${toolchain} ` : ""}--print sysroot failed`);
    let sysroot = sysrootResult.stdout.trim();
    if (existsSync(sysroot)) sysroot = realpathSync(sysroot);
    return { rustcVv, sysroot };
  }

  /** Home, HOME and CARGO_HOME (the last canonicalized when it exists). */
  function homePaths() {
    const home = os.homedir();
    const envHome = process.env.HOME || "";
    let cargoHome = process.env.CARGO_HOME || path.join(home, ".cargo");
    if (existsSync(cargoHome)) cargoHome = realpathSync(cargoHome);
    return { home, envHome, cargoHome };
  }

  return { fail, runCapture, runChecked, checkDirtyTree, gitCommit, gitShortSha, rustcInfo, homePaths };
}

/**
 * `--remap-path-prefix` flags for `remaps` (from, to pairs, in the given
 * order: rustc applies the last matching remap), after `prefixFlags`.
 */
export function buildRustflags(fail, remaps, prefixFlags = []) {
  const seenRemaps = new Set();
  const rustflags = [...prefixFlags];
  for (const [from, to] of remaps) {
    if (!from || seenRemaps.has(from)) continue;
    if (/\s/.test(from)) fail(`path contains whitespace, cannot remap: ${from}`);
    seenRemaps.add(from);
    rustflags.push(`--remap-path-prefix=${from}=${to}`);
  }
  return { rustflags, rustflagsText: rustflags.join(" ") };
}

/**
 * The flags with every build-machine path replaced by its placeholder,
 * for the published manifest.
 */
export function toPublicRustflags(rustflags, placeholders) {
  return rustflags
    .map((flag) => {
      const prefix = "--remap-path-prefix=";
      if (!flag.startsWith(prefix)) return flag;
      const rest = flag.slice(prefix.length);
      const cut = rest.lastIndexOf("=");
      let from = rest.slice(0, cut);
      const to = rest.slice(cut + 1);
      for (const [real, name] of placeholders) {
        if (real && (from === real || from.startsWith(`${real}/`))) {
          from = name + from.slice(real.length);
          break;
        }
      }
      return `${prefix}${from}=${to}`;
    })
    .join(" ");
}

function decodeU32(fail, bytes, offset) {
  let value = 0;
  let shift = 0;
  for (let i = 0; i < 5; i++) {
    if (offset >= bytes.length) fail("truncated wasm LEB128");
    const byte = bytes[offset++];
    value |= (byte & 0x7f) << shift;
    if ((byte & 0x80) === 0) return { value: value >>> 0, next: offset };
    shift += 7;
  }
  fail("invalid wasm LEB128");
}

/** The module without its custom sections: `{ bytes, custom }`. */
export function stripCustomSections(fail, bytes, { requireSections = false } = {}) {
  if (
    bytes.length < 8 ||
    bytes[0] !== 0x00 ||
    bytes[1] !== 0x61 ||
    bytes[2] !== 0x73 ||
    bytes[3] !== 0x6d ||
    bytes[4] !== 0x01 ||
    bytes[5] !== 0x00 ||
    bytes[6] !== 0x00 ||
    bytes[7] !== 0x00
  ) {
    fail("input is not a wasm 1.0 module");
  }
  const chunks = [bytes.subarray(0, 8)];
  let offset = 8;
  let custom = 0;
  let nonCustom = 0;
  while (offset < bytes.length) {
    const start = offset;
    const id = bytes[offset++];
    const size = decodeU32(fail, bytes, offset);
    offset = size.next;
    const end = offset + size.value;
    if (end > bytes.length) fail("truncated wasm section");
    if (id === 0) {
      custom++;
    } else {
      nonCustom++;
      chunks.push(bytes.subarray(start, end));
    }
    offset = end;
  }
  if (requireSections && nonCustom === 0) fail("wasm module has no sections");
  return { bytes: Buffer.concat(chunks), custom };
}

/** Private-path needles and a scan over final artifact bytes. */
export function makeNeedles() {
  const needles = [];
  function addNeedle(label, value) {
    if (!value) return;
    if (needles.some((n) => n.value === value)) return;
    needles.push({ label, value, bytes: Buffer.from(value, "utf8") });
  }
  function scan(bytes) {
    const matches = [];
    for (const needle of needles) {
      let from = 0;
      let count = 0;
      let first = -1;
      for (;;) {
        const at = bytes.indexOf(needle.bytes, from);
        if (at < 0) break;
        if (first < 0) first = at;
        count++;
        from = at + 1;
      }
      if (count > 0) matches.push({ label: needle.label, count, first });
    }
    return matches;
  }
  return { needles, addNeedle, scan };
}
