// Minimal hand-written WASI preview1 host for wasm32-wasip1-threads.
// Threads: wasi.thread-spawn posts to the page main thread spawner over a MessagePort.
// Clock: performance.timeOrigin + performance.now() in integer nanoseconds.
// Files: path/fd calls go through one I/O worker using shared-memory request slots
//        and Atomics.wait on the calling thread.
// Preopen fd 3 is `/`; picked music files are read-only at `/music/<n>`.

import {
  IO_MAX_SLOTS,
  IO_SLOT_STRIDE,
  IO_FREE_WORD,
  S_STATE,
  S_OP,
  S_ARGS,
  S_ERRNO,
  S_R0,
  S_R1,
  S_R2,
  E_SUCCESS,
  E_BADF,
  E_INVAL,
  E_NOENT,
  E_NOSYS,
  E_NOTSUP,
  FT_CHAR_DEVICE,
  FT_DIRECTORY,
  OP_FD_READ,
  OP_FD_WRITE,
  OP_FD_CLOSE,
  OP_FD_SEEK,
  OP_FD_FDSTAT_GET,
  OP_FD_FILESTAT_GET,
  OP_FD_READDIR,
  OP_PATH_OPEN,
  OP_PATH_FILESTAT_GET,
  OP_PATH_CREATE_DIRECTORY,
  OP_PATH_REMOVE_DIRECTORY,
  OP_PATH_UNLINK_FILE,
  OP_PATH_RENAME,
  OP_FD_SYNC,
  OP_FD_FILESTAT_SET_SIZE,
} from "./io-protocol";

export class ProcExit extends Error {
  code: number;
  constructor(code: number) {
    super(`proc_exit(${code})`);
    this.code = code;
  }
}

export interface IoResult {
  errno: number;
  r0: number;
  r1: number;
  r2: number;
}

export class IoClient {
  private ctrl: Int32Array;
  private port: MessagePort;
  constructor(port: MessagePort, ioCtrlSab: SharedArrayBuffer) {
    this.port = port;
    this.ctrl = new Int32Array(ioCtrlSab);
  }

  call(op: number, args: number[], memory: WebAssembly.Memory): IoResult {
    const ctrl = this.ctrl;
    let slot = -1;
    for (;;) {
      for (let s = 0; s < IO_MAX_SLOTS; s++) {
        if (Atomics.compareExchange(ctrl, s * IO_SLOT_STRIDE, 0, 1) === 0) {
          slot = s;
          break;
        }
      }
      if (slot >= 0) break;
      const free = Atomics.load(ctrl, IO_FREE_WORD);
      Atomics.wait(ctrl, IO_FREE_WORD, free, 1000);
    }
    const base = slot * IO_SLOT_STRIDE;
    Atomics.store(ctrl, base + S_OP, op);
    for (let i = 0; i < 9; i++) {
      Atomics.store(ctrl, base + S_ARGS + i, (args[i] ?? 0) | 0);
    }
    Atomics.store(ctrl, base + S_STATE, 1);
    this.port.postMessage({ slot, sab: memory.buffer });
    for (;;) {
      const st = Atomics.load(ctrl, base + S_STATE);
      if (st === 2) break;
      Atomics.wait(ctrl, base + S_STATE, 1, 1000);
    }
    const result: IoResult = {
      errno: Atomics.load(ctrl, base + S_ERRNO),
      r0: Atomics.load(ctrl, base + S_R0),
      r1: Atomics.load(ctrl, base + S_R1),
      r2: Atomics.load(ctrl, base + S_R2),
    };
    Atomics.store(ctrl, base + S_STATE, 0);
    Atomics.store(ctrl, base, 0);
    return result;
  }
}

export interface WasiCtx {
  memory: WebAssembly.Memory;
  io: IoClient;
  controlPort: MessagePort;
  tidCtrl: Int32Array;
  env: string;
}

export function createWasiImports(ctx: WasiCtx): { wasi: Record<string, unknown>; wasi_snapshot_preview1: Record<string, unknown> } {
  const memory = ctx.memory;
  const io = ctx.io;
  const controlPort = ctx.controlPort;
  const tidCtrl = ctx.tidCtrl;
  const envStr = ctx.env ?? "";
  const decoder = new TextDecoder();
  const encoder = new TextEncoder();
  const dummyWait = new Int32Array(new SharedArrayBuffer(4));

  // Cache views; shared memory views stay valid, but memory can grow, so
  // refresh when the buffer identity or length changes.
  let cachedBuf: ArrayBufferLike | null = null;
  let cachedU8: Uint8Array | null = null;
  let cachedDV: DataView | null = null;
  function buf(): ArrayBufferLike {
    return memory.buffer;
  }
  function u8(): Uint8Array {
    const b = buf();
    if (b !== cachedBuf || !cachedU8 || cachedU8.byteLength !== (b as ArrayBufferLike).byteLength) {
      cachedBuf = b;
      cachedU8 = new Uint8Array(b as ArrayBufferLike);
      cachedDV = new DataView(b as ArrayBufferLike);
    }
    return cachedU8!;
  }
  function dv(): DataView {
    u8();
    return cachedDV!;
  }

  function nowNs(): bigint {
    // Split to keep full integer precision: timeOrigin is ~1.7e12 ms, adding
    // now() first would quantize fractional ms to ~256 ns.
    const origin = performance.timeOrigin;
    const originWhole = Math.floor(origin);
    const originFracNs = Math.round((origin - originWhole) * 1e6);
    const now = performance.now();
    const nowWholeMs = Math.floor(now);
    const nowFracNs = Math.round((now - nowWholeMs) * 1e6);
    return BigInt(originWhole) * 1000000n + BigInt(originFracNs) + BigInt(nowWholeMs) * 1000000n + BigInt(nowFracNs);
  }

  function writeU32(ptr: number, v: number) {
    dv().setUint32(ptr, v >>> 0, true);
  }

  function writeIovs(ptr: number, count: number): Array<[number, number]> {
    const d = dv();
    const out: Array<[number, number]> = [];
    for (let i = 0; i < count; i++) {
      const p = d.getUint32(ptr + i * 8, true);
      const l = d.getUint32(ptr + i * 8 + 4, true);
      out.push([p, l]);
    }
    return out;
  }

  function wasiImports(): Record<string, unknown> {
    return {
      args_sizes_get(argcPtr: number, bufSizePtr: number): number {
        writeU32(argcPtr, 0);
        writeU32(bufSizePtr, 0);
        return E_SUCCESS;
      },
      args_get(_argv: number, _buf: number): number {
        return E_SUCCESS;
      },
      environ_sizes_get(countPtr: number, bufSizePtr: number): number {
        const bytes = encoder.encode(envStr);
        const count = envStr.length > 0 ? 1 : 0;
        writeU32(countPtr, count);
        writeU32(bufSizePtr, count > 0 ? bytes.length + 1 : 0);
        return E_SUCCESS;
      },
      environ_get(environPtr: number, bufPtr: number): number {
        if (envStr.length === 0) return E_SUCCESS;
        const bytes = encoder.encode(envStr);
        writeU32(environPtr, bufPtr);
        const view = u8();
        view.set(bytes, bufPtr);
        view[bufPtr + bytes.length] = 0;
        return E_SUCCESS;
      },
      clock_res_get(_id: number, resPtr: number): number {
        dv().setBigUint64(resPtr, 1000n, true);
        return E_SUCCESS;
      },
      // Realtime (0), monotonic (1) and process/thread clocks all share the
      // page's performance.timeOrigin + performance.now() timeline.
      clock_time_get(_id: number, _precision: bigint, timePtr: number): number {
        dv().setBigUint64(timePtr, nowNs(), true);
        return E_SUCCESS;
      },
      random_get(bufPtr: number, len: number): number {
        const view = u8();
        const maxChunk = 65536;
        for (let off = 0; off < len; off += maxChunk) {
          const n = Math.min(maxChunk, len - off);
          const tmp = new Uint8Array(n);
          crypto.getRandomValues(tmp);
          view.set(tmp, bufPtr + off);
        }
        return E_SUCCESS;
      },
      sched_yield(): number {
        Atomics.wait(dummyWait, 0, 0, 0);
        return E_SUCCESS;
      },
      proc_exit(code: number): never {
        throw new ProcExit(code | 0);
      },
      fd_prestat_get(fd: number, ptr: number): number {
        if (fd !== 3) return E_BADF;
        const view = u8();
        view[ptr] = 0; // preopentype::dir
        view[ptr + 1] = 0;
        view[ptr + 2] = 0;
        view[ptr + 3] = 0;
        dv().setUint32(ptr + 4, 1, true); // "/" length
        return E_SUCCESS;
      },
      fd_prestat_dir_name(fd: number, ptr: number, len: number): number {
        if (fd !== 3) return E_BADF;
        if (len < 1) return E_INVAL;
        u8()[ptr] = 0x2f; // '/'
        return E_SUCCESS;
      },
      fd_fdstat_get(fd: number, ptr: number): number {
        if (fd <= 3) {
          const d = dv();
          const view = u8();
          view[ptr] = fd === 3 ? FT_DIRECTORY : FT_CHAR_DEVICE;
          view[ptr + 1] = 0;
          d.setUint16(ptr + 2, 0, true);
          d.setBigUint64(ptr + 8, BigInt(0x1fffffff), true);
          d.setBigUint64(ptr + 16, BigInt(0x1fffffff), true);
          return E_SUCCESS;
        }
        return io.call(OP_FD_FDSTAT_GET, [fd, ptr], memory).errno;
      },
      fd_fdstat_set_flags(_fd: number, _flags: number): number {
        return E_SUCCESS;
      },
      fd_fdstat_set_rights(_fd: number, _rightsBase: bigint, _rightsInheriting: bigint): number {
        return E_SUCCESS;
      },
      fd_filestat_get(fd: number, ptr: number): number {
        if (fd <= 2) {
          const d = dv();
          const view = u8();
          for (let i = 0; i < 64; i++) view[ptr + i] = 0;
          view[ptr + 16] = FT_CHAR_DEVICE;
          d.setBigUint64(ptr + 24, 1n, true);
          return E_SUCCESS;
        }
        return io.call(OP_FD_FILESTAT_GET, [fd, ptr], memory).errno;
      },
      fd_filestat_set_size(fd: number, size: bigint): number {
        const lo = Number(size & 0xffffffffn) >>> 0;
        const hi = Number((size >> 32n) & 0xffffffffn) >>> 0;
        return io.call(OP_FD_FILESTAT_SET_SIZE, [fd, lo, hi], memory).errno;
      },
      fd_filestat_set_times(_fd: number, _atim: bigint, _mtim: bigint, _fstflags: number): number {
        return E_SUCCESS;
      },
      fd_write(fd: number, iovsPtr: number, iovsLen: number, nwrittenPtr: number): number {
        const iovs = writeIovs(iovsPtr, iovsLen);
        if (fd === 1 || fd === 2) {
          const view = u8();
          let total = 0;
          let bytes: Uint8Array;
          if (iovs.length === 1) {
            const [p, l] = iovs[0];
            bytes = view.slice(p, p + l);
            total = l;
          } else {
            total = iovs.reduce((a, [, l]) => a + l, 0);
            bytes = new Uint8Array(total);
            let off = 0;
            for (const [p, l] of iovs) {
              bytes.set(view.subarray(p, p + l), off);
              off += l;
            }
          }
          const text = decoder.decode(bytes);
          controlPort.postMessage({ type: fd === 1 ? "stdout" : "stderr", text });
          writeU32(nwrittenPtr, total);
          return E_SUCCESS;
        }
        const r = io.call(OP_FD_WRITE, [fd, iovsPtr, iovsLen, nwrittenPtr], memory);
        return r.errno;
      },
      fd_read(fd: number, iovsPtr: number, iovsLen: number, nreadPtr: number): number {
        if (fd === 0) {
          writeU32(nreadPtr, 0);
          return E_SUCCESS;
        }
        return io.call(OP_FD_READ, [fd, iovsPtr, iovsLen, nreadPtr], memory).errno;
      },
      fd_close(fd: number): number {
        if (fd <= 3) return E_SUCCESS;
        return io.call(OP_FD_CLOSE, [fd], memory).errno;
      },
      fd_seek(fd: number, offset: bigint, whence: number, outPtr: number): number {
        const lo = Number(offset & 0xffffffffn) >>> 0;
        const hi = Number((offset >> 32n) & 0xffffffffn) >>> 0;
        return io.call(OP_FD_SEEK, [fd, lo, hi, whence, outPtr], memory).errno;
      },
      fd_tell(fd: number, outPtr: number): number {
        return io.call(OP_FD_SEEK, [fd, 0, 0, 1, outPtr], memory).errno;
      },
      fd_readdir(fd: number, bufPtr: number, bufLen: number, cookie: bigint, bufusedPtr: number): number {
        const lo = Number(cookie & 0xffffffffn) >>> 0;
        const hi = Number((cookie >> 32n) & 0xffffffffn) >>> 0;
        return io.call(OP_FD_READDIR, [fd, bufPtr, bufLen, lo, hi, bufusedPtr], memory).errno;
      },
      path_open(
        fd: number,
        _dirflags: number,
        pathPtr: number,
        pathLen: number,
        oflags: number,
        rightsBase: bigint,
        rightsInh: bigint,
        fdflags: number,
        openedFdPtr: number,
      ): number {
        const rb = Number(rightsBase & 0xffffffffn) >>> 0;
        const ri = Number(rightsInh & 0xffffffffn) >>> 0;
        return io.call(
          OP_PATH_OPEN,
          [fd, pathPtr, pathLen, oflags, rb, ri, fdflags, openedFdPtr],
          memory,
        ).errno;
      },
      path_filestat_get(fd: number, flags: number, pathPtr: number, pathLen: number, statPtr: number): number {
        return io.call(OP_PATH_FILESTAT_GET, [fd, flags, pathPtr, pathLen, statPtr], memory).errno;
      },
      path_filestat_set_times(
        _fd: number,
        _flags: number,
        _pathPtr: number,
        _pathLen: number,
        _atim: bigint,
        _mtim: bigint,
        _fstflags: number,
      ): number {
        return E_SUCCESS;
      },
      path_create_directory(fd: number, pathPtr: number, pathLen: number): number {
        return io.call(OP_PATH_CREATE_DIRECTORY, [fd, pathPtr, pathLen], memory).errno;
      },
      path_remove_directory(fd: number, pathPtr: number, pathLen: number): number {
        return io.call(OP_PATH_REMOVE_DIRECTORY, [fd, pathPtr, pathLen], memory).errno;
      },
      path_unlink_file(fd: number, pathPtr: number, pathLen: number): number {
        return io.call(OP_PATH_UNLINK_FILE, [fd, pathPtr, pathLen], memory).errno;
      },
      path_rename(
        oldFd: number,
        oldPathPtr: number,
        oldPathLen: number,
        newFd: number,
        newPathPtr: number,
        newPathLen: number,
      ): number {
        return io.call(
          OP_PATH_RENAME,
          [oldFd, oldPathPtr, oldPathLen, newFd, newPathPtr, newPathLen],
          memory,
        ).errno;
      },
      fd_advise(_fd: number, _offset: bigint, _len: bigint, _advice: number): number {
        return E_SUCCESS;
      },
      fd_allocate(_fd: number, _offset: bigint, _len: bigint): number {
        return E_SUCCESS;
      },
      fd_datasync(fd: number): number {
        if (fd <= 2) return E_SUCCESS;
        return io.call(OP_FD_SYNC, [fd], memory).errno;
      },
      fd_sync(fd: number): number {
        if (fd <= 2) return E_SUCCESS;
        return io.call(OP_FD_SYNC, [fd], memory).errno;
      },
      fd_renumber(_from: number, _to: number): number {
        return E_NOSYS;
      },
      path_symlink(
        _oldPathPtr: number,
        _oldPathLen: number,
        _fd: number,
        _newPathPtr: number,
        _newPathLen: number,
      ): number {
        return E_NOTSUP;
      },
      path_readlink(
        _fd: number,
        _pathPtr: number,
        _pathLen: number,
        _bufPtr: number,
        _bufLen: number,
        _bufusedPtr: number,
      ): number {
        return E_NOTSUP;
      },
      path_link(
        _oldFd: number,
        _oldFlags: number,
        _oldPathPtr: number,
        _oldPathLen: number,
        _newFd: number,
        _newPathPtr: number,
        _newPathLen: number,
      ): number {
        return E_NOTSUP;
      },
      poll_oneoff(inPtr: number, outPtr: number, nsubs: number, neventsPtr: number): number {
        const d = dv();
        let minWaitMs: number | null = null;
        const now = nowNs();
        const subs: Array<{ index: number; userdata: bigint; type: number; waitMs: number }> = [];
        for (let i = 0; i < nsubs; i++) {
          const base = inPtr + i * 48;
          const userdata = d.getBigUint64(base, true);
          const type = d.getUint8(base + 8);
          if (type === 0) {
            const timeout = d.getBigUint64(base + 24, true);
            const flags = d.getUint16(base + 40, true);
            let waitMs: number;
            if (flags & 1) {
              const deltaNs = timeout > now ? timeout - now : 0n;
              waitMs = Number(deltaNs / 1000000n);
            } else {
              waitMs = Number(timeout / 1000000n);
            }
            subs.push({ index: i, userdata, type, waitMs });
            if (minWaitMs === null || waitMs < minWaitMs) minWaitMs = waitMs;
          } else {
            subs.push({ index: i, userdata, type, waitMs: 0 });
            if (minWaitMs === null || 0 < minWaitMs) minWaitMs = 0;
          }
        }
        if (minWaitMs !== null && minWaitMs > 0) {
          Atomics.wait(dummyWait, 0, 0, minWaitMs);
        }
        let count = 0;
        for (const s of subs) {
          if (s.type === 0 && s.waitMs > (minWaitMs ?? 0)) continue;
          const ev = outPtr + count * 32;
          d.setBigUint64(ev, s.userdata, true);
          d.setUint16(ev + 8, s.type === 0 ? 0 : E_NOSYS, true);
          d.setUint8(ev + 10, s.type);
          d.setBigUint64(ev + 16, 0n, true);
          d.setUint16(ev + 24, 0, true);
          count++;
        }
        writeU32(neventsPtr, count);
        return E_SUCCESS;
      },
      sock_accept(_fd: number, _flags: number, _out: number): number {
        return E_NOENT;
      },
    };
  }

  function threadSpawn(startArg: number): number {
    const tid = Atomics.add(tidCtrl, 0, 1);
    controlPort.postMessage({ type: "spawn", tid, arg: startArg });
    return tid;
  }

  return {
    wasi: { "thread-spawn": threadSpawn },
    wasi_snapshot_preview1: wasiImports(),
  };
}
