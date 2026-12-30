// One I/O worker owns the engine's filesystem backend and picked File objects.
// Virtual `/` maps to OPFS `audivane/` (or an IndexedDB-backed fallback when
// navigator.storage.getDirectory() rejects, as WebKit did in S0). Picked music
// files are mounted read-only at `/music/<n>`.
//
// Any engine worker sends a request in a shared-memory slot (ioCtrl) and blocks
// in Atomics.wait; this worker runs the async op (or FileReaderSync for a
// picked File), writes the result into wasm memory, then stores state=2 and
// Atomics.notify wakes the caller.

import { installStemsDirectory, isStemsInstall } from "./stems-install";
import {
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
  E_ACCES,
  E_BADF,
  E_EXIST,
  E_INVAL,
  E_IO,
  E_ISDIR,
  E_NOENT,
  E_NOSPC,
  E_NOSYS,
  E_NOTDIR,
  E_NOTEMPTY,
  E_NOTSUP,
  E_ROFS,
  FT_DIRECTORY,
  FT_REGULAR_FILE,
  O_CREAT,
  O_DIRECTORY,
  O_EXCL,
  O_TRUNC,
  FDFLAG_APPEND,
  RIGHT_FD_WRITE,
  ALL_RIGHTS,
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
  OPS,
} from "./io-protocol";

declare const FileReaderSync: any;
const sw = self as unknown as {
  onmessage: ((ev: MessageEvent) => void) | null;
  postMessage(message: unknown, transfer?: Transferable[]): void;
};
const decoder = new TextDecoder();
const encoder = new TextEncoder();

interface FdFile {
  kind: "file";
  path: string;
  picked?: File;
  handle?: any;
  sync?: any;
  file?: any;
  offset: number;
  writable: boolean;
  size: number;
}
interface FdDir {
  kind: "dir";
  path: string;
  entries?: Array<{ name: string; kind: string }>;
}
type FdEntry = FdFile | FdDir;

const fds = new Map<number, FdEntry>();
fds.set(3, { kind: "dir", path: "/" });
let nextFd = 4;
let pickedFiles = new Map<string, File>();
let ioCtrlSab: SharedArrayBuffer | null = null;

const stats = {
  requests: 0,
  byOp: {} as Record<string, number>,
  pickedSlices: 0,
  pickedBytes: 0,
  errors: 0,
  opfsWriteFiles: 0,
  moveUsed: 0,
  moveFallback: 0,
  backend: "opfs",
  opfsError: "" as string,
  lastError: "",
};

function domErr(name: string, msg: string): any {
  const e: any = new Error(msg);
  e.name = name;
  return e;
}

function errnoFromError(e: any): number {
  if (e && typeof e.wasiErrno === "number") return e.wasiErrno;
  const name = e && e.name ? String(e.name) : "";
  switch (name) {
    case "NotFoundError":
      return E_NOENT;
    case "TypeMismatchError":
      return E_NOTDIR;
    case "InvalidModificationError":
      return E_NOTEMPTY;
    case "NoModificationAllowedError":
    case "NotAllowedError":
    case "SecurityError":
      return E_ACCES;
    case "QuotaExceededError":
      return E_NOSPC;
    case "InvalidStateError":
      return E_ISDIR;
    case "NotSupportedError":
      return E_NOTSUP;
    default:
      return E_IO;
  }
}

function normalizePath(basePath: string, rel: string): string {
  const combined = rel.startsWith("/") ? rel : (basePath === "/" ? "/" : basePath + "/") + rel;
  const parts: string[] = [];
  for (const seg of combined.split("/")) {
    if (!seg || seg === ".") continue;
    if (seg === "..") parts.pop();
    else parts.push(seg);
  }
  return "/" + parts.join("/");
}

function segments(path: string): string[] {
  return path === "/" ? [] : path.slice(1).split("/");
}

function isMusicPath(norm: string): boolean {
  return norm === "/music" || norm.startsWith("/music/");
}

const RENDER_ROOT = "/data/render";
const MAX_RENDER_BYTES = 256 * 1024 * 1024;

class MemFile {
  kind = "file";
  name: string;
  data: Uint8Array;
  mtime: number;
  parent: MemDir;
  constructor(parent: MemDir, name: string) {
    this.parent = parent;
    this.name = name;
    this.data = new Uint8Array(0);
    this.mtime = Date.now();
  }
  async getFile() {
    const data = this.data;
    return {
      size: data.length,
      lastModified: this.mtime,
      arrayBuffer: async () => data.slice().buffer,
      slice: (start: number, end: number) => {
        const s = Math.max(0, Math.min(start, data.length));
        const e = Math.max(s, Math.min(end, data.length));
        return {
          size: e - s,
          arrayBuffer: async () => data.slice(s, e).buffer,
        };
      },
    };
  }
  async getSize() {
    return this.data.length;
  }
  async readAt(offset: number, len: number) {
    return this.data.slice(offset, offset + len);
  }
  async writeAt(offset: number, bytes: Uint8Array) {
    const need = offset + bytes.length;
    if (need > this.parent.fileLimit) throw domErr("QuotaExceededError", "file too large");
    // Keep the view at the logical file length. Amortize sequential appends
    // while allowing the WAV writer to seek back and patch the header.
    const capacity = this.data.buffer.byteLength;
    if (need > capacity) {
      const grown = new Uint8Array(Math.min(this.parent.fileLimit, Math.max(need, 2 * capacity)));
      grown.set(this.data);
      this.data = grown.subarray(0, need);
    } else if (need > this.data.length) {
      this.data = new Uint8Array(this.data.buffer, 0, need);
    }
    this.data.set(bytes, offset);
    this.mtime = Date.now();
  }
  async truncate(size: number) {
    if (size > this.parent.fileLimit) throw domErr("QuotaExceededError", "file too large");
    const next = new Uint8Array(size);
    next.set(this.data.subarray(0, Math.min(size, this.data.length)));
    this.data = next;
    this.mtime = Date.now();
  }
  async createWritable(opts?: { keepExistingData?: boolean }) {
    let buf = opts?.keepExistingData ? this.data.slice() : new Uint8Array(0);
    let pos = 0;
    return {
      write: async (chunk: any) => {
        if (chunk && typeof chunk === "object" && "data" in chunk && !(chunk instanceof Uint8Array) && !(chunk instanceof ArrayBuffer)) {
          if (typeof chunk.position === "number") pos = chunk.position;
          chunk = chunk.data;
        }
        let bytes: Uint8Array;
        if (chunk instanceof Uint8Array) bytes = new Uint8Array(chunk);
        else if (chunk instanceof ArrayBuffer) bytes = new Uint8Array(chunk.slice(0));
        else bytes = new Uint8Array(chunk);
        const need = pos + bytes.length;
        if (need > buf.length) {
          const grown = new Uint8Array(need);
          grown.set(buf);
          buf = grown;
        }
        buf.set(bytes, pos);
        pos += bytes.length;
      },
      seek: async (offset: number) => {
        pos = offset;
      },
      truncate: async (size: number) => {
        const next = new Uint8Array(size);
        next.set(buf.subarray(0, Math.min(size, buf.length)));
        buf = next;
        if (pos > size) pos = size;
      },
      close: async () => {
        this.data = buf;
        this.mtime = Date.now();
      },
    };
  }
  async move(newParent: any, newName: string) {
    if (!(newParent instanceof MemDir)) throw domErr("NotSupportedError", "move across backends");
    this.parent.map.delete(this.name);
    this.parent = newParent;
    this.name = newName;
    newParent.map.set(newName, this);
  }
}

class MemDir {
  kind = "directory";
  name: string;
  map = new Map<string, MemDir | MemFile>();
  constructor(name: string, readonly fileLimit = Infinity) {
    this.name = name;
  }
  async getDirectoryHandle(name: string, opts?: { create?: boolean }) {
    const e = this.map.get(name);
    if (e) {
      if (e.kind !== "directory") throw domErr("TypeMismatchError", "not a directory");
      return e as MemDir;
    }
    if (!opts || !opts.create) throw domErr("NotFoundError", "no such directory: " + name);
    const d = new MemDir(name, this.fileLimit);
    d.parent = this;
    this.map.set(name, d);
    return d;
  }
  async getFileHandle(name: string, opts?: { create?: boolean }) {
    const e = this.map.get(name);
    if (e) {
      if (e.kind !== "file") throw domErr("TypeMismatchError", "not a file");
      return e as MemFile;
    }
    if (!opts || !opts.create) throw domErr("NotFoundError", "no such file: " + name);
    const f = new MemFile(this, name);
    this.map.set(name, f);
    return f;
  }
  async removeEntry(name: string, opts?: { recursive?: boolean }) {
    const e = this.map.get(name);
    if (!e) throw domErr("NotFoundError", "no such entry");
    if (e.kind === "directory" && !opts?.recursive && (e as MemDir).map.size > 0) {
      throw domErr("InvalidModificationError", "directory not empty");
    }
    this.map.delete(name);
  }
  async *entries(): AsyncGenerator<[string, MemDir | MemFile]> {
    for (const [k, v] of this.map) yield [k, v];
  }
  async move(newParent: any, newName: string) {
    if (!(newParent instanceof MemDir)) throw domErr("NotSupportedError", "move across backends");
    this.parentDir().map.delete(this.name);
    this.name = newName;
    this.parent = newParent;
    newParent.map.set(newName, this);
  }
  parent: MemDir | null = null;
  private parentDir(): MemDir {
    if (!this.parent) throw domErr("NotSupportedError", "root cannot move");
    return this.parent;
  }
}

const IDB_NAME = "audivane-engine";
const IDB_STORE = "entries";
let idbDb: IDBDatabase | null = null;

function getDb(): Promise<IDBDatabase> {
  if (idbDb) return Promise.resolve(idbDb);
  return new Promise((resolve, reject) => {
    if (typeof indexedDB === "undefined") {
      reject(new Error("IndexedDB unavailable"));
      return;
    }
    const req = indexedDB.open(IDB_NAME, 1);
    req.onupgradeneeded = () => {
      const db = req.result;
      if (!db.objectStoreNames.contains(IDB_STORE)) db.createObjectStore(IDB_STORE);
    };
    req.onsuccess = () => {
      idbDb = req.result;
      resolve(idbDb);
    };
    req.onerror = () => reject(req.error ?? new Error("IndexedDB open failed"));
    req.onblocked = () => reject(new Error("IndexedDB open blocked"));
  });
}

async function idbGet(key: string): Promise<any | null> {
  const db = await getDb();
  return new Promise((resolve, reject) => {
    const tx = db.transaction(IDB_STORE, "readonly");
    const req = tx.objectStore(IDB_STORE).get(key);
    req.onsuccess = () => resolve(req.result ?? null);
    req.onerror = () => reject(req.error);
  });
}

async function idbPut(record: any): Promise<void> {
  const db = await getDb();
  return new Promise((resolve, reject) => {
    const tx = db.transaction(IDB_STORE, "readwrite");
    tx.objectStore(IDB_STORE).put(record, record.path);
    tx.oncomplete = () => resolve();
    tx.onerror = () => reject(tx.error);
    tx.onabort = () => reject(tx.error ?? domErr("AbortError", "IndexedDB put aborted"));
  });
}

async function idbDelete(key: string): Promise<void> {
  const db = await getDb();
  return new Promise((resolve, reject) => {
    const tx = db.transaction(IDB_STORE, "readwrite");
    tx.objectStore(IDB_STORE).delete(key);
    tx.oncomplete = () => resolve();
    tx.onerror = () => reject(tx.error);
  });
}

async function idbScan(prefix: string): Promise<Array<{ key: string; value: any }>> {
  const db = await getDb();
  return new Promise((resolve, reject) => {
    const tx = db.transaction(IDB_STORE, "readonly");
    const store = tx.objectStore(IDB_STORE);
    const range = typeof IDBKeyRange !== "undefined" ? IDBKeyRange.bound(prefix, prefix + "\uffff") : null;
    const out: Array<{ key: string; value: any }> = [];
    const req = store.openCursor(range);
    req.onsuccess = () => {
      const cursor = req.result;
      if (!cursor) {
        resolve(out);
        return;
      }
      out.push({ key: String(cursor.key), value: cursor.value });
      cursor.continue();
    };
    req.onerror = () => reject(req.error);
  });
}

function idbJoin(dirPath: string, name: string): string {
  return dirPath === "/" ? "/" + name : dirPath + "/" + name;
}

function toBytes(data: unknown): Uint8Array {
  if (data instanceof Uint8Array) return data;
  if (data instanceof ArrayBuffer) return new Uint8Array(data);
  if (ArrayBuffer.isView(data)) return new Uint8Array(data.buffer, data.byteOffset, data.byteLength);
  return new Uint8Array(0);
}

class IdbDir {
  kind = "directory";
  name: string;
  path: string;
  constructor(name: string, path: string) {
    this.name = name;
    this.path = path;
  }
  async getDirectoryHandle(name: string, opts?: { create?: boolean }): Promise<IdbDir> {
    const path = idbJoin(this.path, name);
    const rec = await idbGet(path);
    if (rec) {
      if (rec.kind !== "directory") throw domErr("TypeMismatchError", "not a directory");
      return new IdbDir(name, path);
    }
    if (!opts?.create) throw domErr("NotFoundError", "no such directory: " + name);
    await idbPut({ path, kind: "directory", mtime: Date.now() });
    return new IdbDir(name, path);
  }
  async getFileHandle(name: string, opts?: { create?: boolean }): Promise<IdbFile> {
    const path = idbJoin(this.path, name);
    const rec = await idbGet(path);
    if (rec) {
      if (rec.kind !== "file") throw domErr("TypeMismatchError", "not a file");
      return new IdbFile(name, path);
    }
    if (!opts?.create) throw domErr("NotFoundError", "no such file: " + name);
    await idbPut({ path, kind: "file", data: new Uint8Array(0), mtime: Date.now() });
    return new IdbFile(name, path);
  }
  async removeEntry(name: string, opts?: { recursive?: boolean }): Promise<void> {
    const path = idbJoin(this.path, name);
    const rec = await idbGet(path);
    if (!rec) throw domErr("NotFoundError", "no such entry");
    if (rec.kind === "directory") {
      const prefix = path + "/";
      const children = (await idbScan(prefix)).filter((e) => e.key.startsWith(prefix));
      if (children.length > 0 && !opts?.recursive) {
        throw domErr("InvalidModificationError", "directory not empty");
      }
      if (opts?.recursive) {
        for (const child of children) await idbDelete(child.key);
      }
    }
    await idbDelete(path);
  }
  async *entries(): AsyncGenerator<[string, IdbDir | IdbFile]> {
    const prefix = this.path === "/" ? "/" : this.path + "/";
    const all = await idbScan(prefix);
    const entries: Array<[string, IdbDir | IdbFile]> = [];
    for (const { key, value } of all) {
      if (key === this.path || !key.startsWith(prefix)) continue;
      const rest = key.slice(prefix.length);
      if (!rest || rest.includes("/")) continue;
      entries.push([
        rest,
        value.kind === "directory" ? new IdbDir(rest, key) : new IdbFile(rest, key),
      ]);
    }
    entries.sort((a, b) => (a[0] < b[0] ? -1 : a[0] > b[0] ? 1 : 0));
    for (const e of entries) yield e;
  }
  async move(newParent: any, newName: string): Promise<void> {
    if (!(newParent instanceof IdbDir)) throw domErr("NotSupportedError", "move across backends");
    const oldPrefix = this.path + "/";
    const newPath = idbJoin(newParent.path, newName);
    const newPrefix = newPath + "/";
    const all = await idbScan(this.path);
    for (const { key, value } of all) {
      if (key === this.path) {
        await idbPut({ ...value, path: newPath });
      } else if (key.startsWith(oldPrefix)) {
        await idbPut({ ...value, path: newPrefix + key.slice(oldPrefix.length) });
      }
      await idbDelete(key);
    }
    this.path = newPath;
    this.name = newName;
  }
}

class IdbFile {
  kind = "file";
  name: string;
  path: string;
  constructor(name: string, path: string) {
    this.name = name;
    this.path = path;
  }
  private async loadRec(): Promise<any> {
    const rec = await idbGet(this.path);
    if (!rec) throw domErr("NotFoundError", "no such file: " + this.name);
    return rec;
  }
  async getFile() {
    const rec = await this.loadRec();
    const data = toBytes(rec.data);
    return {
      size: data.byteLength,
      lastModified: rec.mtime ?? 0,
      arrayBuffer: async () => data.slice().buffer,
      slice: (start: number, end: number) => {
        const s = Math.max(0, Math.min(start, data.byteLength));
        const e = Math.max(s, Math.min(end, data.byteLength));
        return {
          size: e - s,
          arrayBuffer: async () => data.slice(s, e).buffer,
        };
      },
    };
  }
  async getSize() {
    const rec = await this.loadRec();
    return toBytes(rec.data).byteLength;
  }
  async readAt(offset: number, len: number) {
    const rec = await this.loadRec();
    return toBytes(rec.data).slice(offset, offset + len);
  }
  async writeAt(offset: number, bytes: Uint8Array) {
    const rec = await this.loadRec();
    let data = toBytes(rec.data);
    const need = offset + bytes.length;
    if (need > data.length) {
      const grown = new Uint8Array(need);
      grown.set(data);
      data = grown;
    } else {
      data = data.slice();
    }
    data.set(bytes, offset);
    await idbPut({ path: this.path, kind: "file", data, mtime: Date.now() });
  }
  async truncate(size: number) {
    const rec = await this.loadRec();
    const data = toBytes(rec.data);
    const next = new Uint8Array(size);
    next.set(data.subarray(0, Math.min(size, data.length)));
    await idbPut({ path: this.path, kind: "file", data: next, mtime: Date.now() });
  }
  async createWritable(opts?: { keepExistingData?: boolean }) {
    const rec = await this.loadRec();
    let buf = opts?.keepExistingData ? toBytes(rec.data).slice() : new Uint8Array(0);
    let pos = 0;
    return {
      write: async (chunk: any) => {
        if (chunk && typeof chunk === "object" && "data" in chunk && !(chunk instanceof Uint8Array) && !(chunk instanceof ArrayBuffer)) {
          if (typeof chunk.position === "number") pos = chunk.position;
          chunk = chunk.data;
        }
        const bytes = chunk instanceof Uint8Array ? new Uint8Array(chunk) : chunk instanceof ArrayBuffer ? new Uint8Array(chunk.slice(0)) : new Uint8Array(chunk);
        const need = pos + bytes.length;
        if (need > buf.length) {
          const grown = new Uint8Array(need);
          grown.set(buf);
          buf = grown;
        }
        buf.set(bytes, pos);
        pos += bytes.length;
      },
      seek: async (offset: number) => {
        pos = offset;
      },
      truncate: async (size: number) => {
        const next = new Uint8Array(size);
        next.set(buf.subarray(0, Math.min(size, buf.length)));
        buf = next;
        if (pos > size) pos = size;
      },
      close: async () => {
        await idbPut({ path: this.path, kind: "file", data: buf, mtime: Date.now() });
      },
    };
  }
  async move(newParent: any, newName: string) {
    if (!(newParent instanceof IdbDir)) throw domErr("NotSupportedError", "move across backends");
    const rec = await this.loadRec();
    const newPath = idbJoin(newParent.path, newName);
    await idbPut({ ...rec, path: newPath });
    await idbDelete(this.path);
    this.path = newPath;
    this.name = newName;
  }
}

const rootPromise = (async (): Promise<any> => {
  try {
    const storage = typeof navigator !== "undefined" ? navigator.storage : undefined;
    if (!storage || typeof storage.getDirectory !== "function") {
      throw domErr("NotSupportedError", "navigator.storage.getDirectory missing");
    }
    const opfsRoot = await storage.getDirectory();
    const appRoot = await opfsRoot.getDirectoryHandle("audivane", { create: true });
    stats.backend = "opfs";
    return appRoot;
  } catch (e: any) {
    stats.opfsError = String((e && e.name) || "") + ": " + String((e && e.message) || e);
    try {
      await getDb();
      const rootRec = await idbGet("/");
      if (!rootRec) await idbPut({ path: "/", kind: "directory", mtime: Date.now() });
      stats.backend = "idb";
      return new IdbDir("", "/");
    } catch (idbErr: any) {
      stats.opfsError += "; idb: " + String((idbErr && idbErr.message) || idbErr);
      stats.backend = "memory-fallback";
      return new MemDir("");
    }
  }
})();

const bootPromise = (async () => {
  const root = await rootPromise;
  for (const dir of ["config", "state", "data", "run"]) {
    try {
      await root.getDirectoryHandle(dir, { create: true });
    } catch {
      /* reported by the op that needs it */
    }
  }
  return root;
})();

async function rootDir(): Promise<any> {
  return await bootPromise;
}

// Jobs are private to this worker, including on OPFS and IndexedDB. They
// cannot leave persistent uploads or locked output files on a page crash.
const renderRoot = new MemDir("render", MAX_RENDER_BYTES);

async function getDirByPath(path: string, create: boolean): Promise<any> {
  const render = path === RENDER_ROOT || path.startsWith(RENDER_ROOT + "/");
  const segs = segments(path);
  let dir = render ? renderRoot : await rootDir();
  for (let i = render ? 2 : 0; i < segs.length; i++) {
    dir = await dir.getDirectoryHandle(segs[i], { create });
  }
  return dir;
}

async function getParentAndName(path: string): Promise<{ parent: any; name: string; parentPath: string }> {
  const segs = segments(path);
  if (segs.length === 0) throw Object.assign(new Error("root"), { wasiErrno: E_INVAL });
  const name = segs[segs.length - 1];
  const parentPath = segs.length === 1 ? "/" : "/" + segs.slice(0, -1).join("/");
  const parent = await getDirByPath(parentPath, false);
  return { parent, name, parentPath };
}

async function trySyncHandle(handle: any): Promise<any | null> {
  if (!handle || typeof handle.createSyncAccessHandle !== "function") return null;
  try {
    return await handle.createSyncAccessHandle();
  } catch {
    return null;
  }
}

async function handleSize(handle: any): Promise<number> {
  if (handle && typeof handle.getSize === "function") return await handle.getSize();
  const f = await handle.getFile();
  return f.size;
}

async function handleReadAt(handle: any, offset: number, length: number): Promise<Uint8Array> {
  if (handle && typeof handle.readAt === "function") {
    const r = await handle.readAt(offset, length);
    return toBytes(r);
  }
  const f = await handle.getFile();
  const s = Math.max(0, Math.min(offset, f.size));
  const e = Math.max(s, Math.min(offset + length, f.size));
  if (e <= s) return new Uint8Array(0);
  return new Uint8Array(await f.slice(s, e).arrayBuffer());
}

async function handleWriteAt(handle: any, offset: number, bytes: Uint8Array): Promise<void> {
  if (handle && typeof handle.writeAt === "function") {
    await handle.writeAt(offset, bytes);
    return;
  }
  const w = await handle.createWritable({ keepExistingData: true });
  try {
    if (typeof w.seek === "function") {
      await w.seek(offset);
      await w.write(bytes);
    } else {
      await w.write({ type: "write", position: offset, data: bytes });
    }
  } finally {
    await w.close();
  }
}

async function handleTruncate(handle: any, sync: any | null, size: number): Promise<void> {
  if (sync) {
    sync.truncate(size);
    return;
  }
  if (handle && typeof handle.truncate === "function") {
    await handle.truncate(size);
    return;
  }
  const w = await handle.createWritable({ keepExistingData: true });
  try {
    await w.truncate(size);
  } finally {
    await w.close();
  }
}

function syncWriteAll(sync: any, offset: number, bytes: Uint8Array): void {
  let written = 0;
  while (written < bytes.length) {
    const n = sync.write(bytes.subarray(written), { at: offset + written });
    if (!n || n <= 0) throw domErr("QuotaExceededError", "short write");
    written += n;
  }
}

function syncReadInto(sync: any, offset: number, maxLen: number, dst: Uint8Array, dstOffset: number): number {
  let done = 0;
  const scratch = new Uint8Array(Math.min(64 * 1024, maxLen));
  while (done < maxLen) {
    const want = Math.min(scratch.length, maxLen - done);
    const view = want === scratch.length ? scratch : scratch.subarray(0, want);
    const n = sync.read(view, { at: offset + done });
    if (!n || n <= 0) break;
    dst.set(view.subarray(0, n), dstOffset + done);
    done += n;
  }
  return done;
}

async function writeHandleWhole(handle: any, bytes: Uint8Array): Promise<void> {
  const sync = await trySyncHandle(handle);
  if (sync) {
    try {
      sync.truncate(0);
      syncWriteAll(sync, 0, bytes);
      sync.flush();
    } finally {
      sync.close();
    }
    return;
  }
  if (typeof handle.truncate === "function" && typeof handle.writeAt === "function") {
    await handle.truncate(0);
    const CHUNK = 4 * 1024 * 1024;
    for (let off = 0; off < bytes.length; off += CHUNK) {
      await handle.writeAt(off, bytes.subarray(off, Math.min(bytes.length, off + CHUNK)));
    }
    return;
  }
  const w = await handle.createWritable();
  try {
    const CHUNK = 4 * 1024 * 1024;
    for (let off = 0; off < bytes.length; off += CHUNK) {
      const chunk = bytes.subarray(off, Math.min(bytes.length, off + CHUNK));
      await w.write(chunk.slice());
    }
  } finally {
    await w.close();
  }
  stats.opfsWriteFiles++;
}

async function copyFileHandle(srcFile: any, dstHandle: any): Promise<void> {
  const sync = await trySyncHandle(dstHandle);
  const CHUNK = 4 * 1024 * 1024;
  if (sync) {
    try {
      let off = 0;
      while (off < srcFile.size) {
        const end = Math.min(srcFile.size, off + CHUNK);
        const bytes = new Uint8Array(await srcFile.slice(off, end).arrayBuffer());
        syncWriteAll(sync, off, bytes);
        off = end;
      }
      sync.flush();
    } finally {
      sync.close();
    }
    return;
  }
  if (typeof dstHandle.writeAt === "function") {
    let off = 0;
    while (off < srcFile.size) {
      const end = Math.min(srcFile.size, off + CHUNK);
      const bytes = new Uint8Array(await srcFile.slice(off, end).arrayBuffer());
      await dstHandle.writeAt(off, bytes);
      off = end;
    }
    return;
  }
  const w = await dstHandle.createWritable();
  try {
    let off = 0;
    while (off < srcFile.size) {
      const end = Math.min(srcFile.size, off + CHUNK);
      const bytes = new Uint8Array(await srcFile.slice(off, end).arrayBuffer());
      await w.write(bytes);
      off = end;
    }
  } finally {
    await w.close();
  }
}

function writeFilestat(dv: DataView, u8: Uint8Array, ptr: number, filetype: number, size: bigint, mtimeMs: number) {
  for (let i = 0; i < 64; i++) u8[ptr + i] = 0;
  const t = BigInt(Math.max(0, Math.floor(mtimeMs * 1000))) * 1000n;
  dv.setBigUint64(ptr + 0, 0n, true);
  dv.setBigUint64(ptr + 8, 0n, true);
  u8[ptr + 16] = filetype;
  dv.setBigUint64(ptr + 24, 1n, true);
  dv.setBigUint64(ptr + 32, size, true);
  dv.setBigUint64(ptr + 40, t, true);
  dv.setBigUint64(ptr + 48, t, true);
  dv.setBigUint64(ptr + 56, t, true);
}

async function statPath(norm: string): Promise<{ filetype: number; size: bigint; mtimeMs: number } | null> {
  const pf = pickedFiles.get(norm);
  if (pf) return { filetype: FT_REGULAR_FILE, size: BigInt(pf.size), mtimeMs: pf.lastModified };
  if (norm === "/music") return { filetype: FT_DIRECTORY, size: 0n, mtimeMs: 0 };
  if (norm.startsWith("/music/")) return null;
  if (norm === "/") return { filetype: FT_DIRECTORY, size: 0n, mtimeMs: 0 };
  try {
    const { parent, name } = await getParentAndName(norm);
    try {
      const fh = await parent.getFileHandle(name);
      const f = await fh.getFile();
      return { filetype: FT_REGULAR_FILE, size: BigInt(f.size), mtimeMs: f.lastModified };
    } catch (e: any) {
      if (e && e.name === "TypeMismatchError") {
        return { filetype: FT_DIRECTORY, size: 0n, mtimeMs: 0 };
      }
      try {
        await parent.getDirectoryHandle(name);
        return { filetype: FT_DIRECTORY, size: 0n, mtimeMs: 0 };
      } catch (e2: any) {
        if (e2 && e2.name === "TypeMismatchError") {
          const fh = await parent.getFileHandle(name);
          const f = await fh.getFile();
          return { filetype: FT_REGULAR_FILE, size: BigInt(f.size), mtimeMs: f.lastModified };
        }
        return null;
      }
    }
  } catch {
    return null;
  }
}

function basePathOf(fd: number): string | null {
  if (fd === 3) return "/";
  const e = fds.get(fd);
  if (!e) return null;
  return e.path;
}

async function entrySize(entry: FdFile): Promise<number> {
  if (entry.picked) return entry.picked.size;
  if (entry.sync) return entry.sync.getSize();
  if (entry.handle) return await handleSize(entry.handle);
  return entry.size;
}

interface OpResult {
  errno: number;
  r0?: number;
  r1?: number;
  r2?: number;
}

async function doOp(op: number, args: number[], dv: DataView, u8: Uint8Array, sab: SharedArrayBuffer): Promise<OpResult> {
  const readStr = (ptr: number, len: number) => decoder.decode(new Uint8Array(sab, ptr, len).slice());
  const iovecs = (ptr: number, count: number): Array<[number, number]> => {
    const out: Array<[number, number]> = [];
    for (let i = 0; i < count; i++) {
      out.push([dv.getUint32(ptr + i * 8, true), dv.getUint32(ptr + i * 8 + 4, true)]);
    }
    return out;
  };

  switch (op) {
    case OP_PATH_OPEN: {
      const fd = args[0] | 0;
      const pathPtr = args[1] | 0;
      const pathLen = args[2] | 0;
      const oflags = args[3] | 0;
      const rightsBase = args[4] >>> 0;
      const fdflags = args[6] | 0;
      const outFdPtr = args[7] | 0;
      const base = basePathOf(fd);
      if (base === null) return { errno: E_BADF };
      const baseEntry = fds.get(fd);
      if (fd !== 3 && baseEntry && baseEntry.kind !== "dir") return { errno: E_NOTDIR };
      const rel = readStr(pathPtr, pathLen);
      const norm = normalizePath(base, rel);
      const writable = (rightsBase & RIGHT_FD_WRITE) !== 0;
      const creat = (oflags & O_CREAT) !== 0;
      const excl = (oflags & O_EXCL) !== 0;
      const trunc = (oflags & O_TRUNC) !== 0;
      const wantDir = (oflags & O_DIRECTORY) !== 0 || rel.endsWith("/");

      if (isMusicPath(norm)) {
        if (norm === "/music" && wantDir) {
          const newFd = nextFd++;
          fds.set(newFd, { kind: "dir", path: "/music" });
          dv.setUint32(outFdPtr, newFd, true);
          return { errno: E_SUCCESS };
        }
        if (wantDir) return { errno: E_NOENT };
        const pf = pickedFiles.get(norm);
        if (!pf) return { errno: E_NOENT };
        if (writable || trunc || creat) return { errno: E_ROFS };
        const newFd = nextFd++;
        fds.set(newFd, { kind: "file", path: norm, picked: pf, offset: 0, writable: false, size: pf.size });
        dv.setUint32(outFdPtr, newFd, true);
        return { errno: E_SUCCESS };
      }

      if (norm === "/") {
        if (!wantDir) return { errno: E_ISDIR };
        const newFd = nextFd++;
        fds.set(newFd, { kind: "dir", path: "/" });
        dv.setUint32(outFdPtr, newFd, true);
        return { errno: E_SUCCESS };
      }

      if (wantDir) {
        try {
          try {
            await getDirByPath(norm, false);
          } catch (e) {
            if (!creat) throw e;
            const { parent, name } = await getParentAndName(norm);
            await parent.getDirectoryHandle(name, { create: true });
          }
          const newFd = nextFd++;
          fds.set(newFd, { kind: "dir", path: norm });
          dv.setUint32(outFdPtr, newFd, true);
          return { errno: E_SUCCESS };
        } catch (e) {
          return { errno: errnoFromError(e) };
        }
      }

      try {
        const { parent, name } = await getParentAndName(norm);
        let handle: any = null;
        if (creat) {
          if (excl) {
            let exists = false;
            try {
              await parent.getFileHandle(name);
              exists = true;
            } catch (_e) {
              /* absent */
            }
            if (exists) return { errno: E_EXIST };
          }
          handle = await parent.getFileHandle(name, { create: true });
        } else {
          try {
            handle = await parent.getFileHandle(name);
          } catch (e: any) {
            if (e && e.name === "TypeMismatchError") return { errno: E_ISDIR };
            throw e;
          }
        }
        const newFd = nextFd++;
        if (writable) {
          const sync = await trySyncHandle(handle);
          if (sync) {
            if (trunc) sync.truncate(0);
            const size = sync.getSize();
            const offset = fdflags & FDFLAG_APPEND ? size : 0;
            fds.set(newFd, { kind: "file", path: norm, handle, sync, offset, writable: true, size });
          } else {
            if (trunc) await handleTruncate(handle, null, 0);
            const size = await handleSize(handle);
            const offset = fdflags & FDFLAG_APPEND ? size : 0;
            fds.set(newFd, { kind: "file", path: norm, handle, offset, writable: true, size });
          }
        } else {
          const file = await handle.getFile();
          fds.set(newFd, {
            kind: "file",
            path: norm,
            handle,
            file,
            offset: 0,
            writable: false,
            size: file.size,
          });
        }
        dv.setUint32(outFdPtr, newFd, true);
        return { errno: E_SUCCESS };
      } catch (e) {
        return { errno: errnoFromError(e) };
      }
    }

    case OP_PATH_FILESTAT_GET: {
      const fd = args[0] | 0;
      const pathPtr = args[2] | 0;
      const pathLen = args[3] | 0;
      const statPtr = args[4] | 0;
      const base = basePathOf(fd);
      if (base === null) return { errno: E_BADF };
      const norm = normalizePath(base, readStr(pathPtr, pathLen));
      const st = await statPath(norm);
      if (!st) return { errno: E_NOENT };
      writeFilestat(dv, u8, statPtr, st.filetype, st.size, st.mtimeMs);
      return { errno: E_SUCCESS };
    }

    case OP_PATH_CREATE_DIRECTORY: {
      const fd = args[0] | 0;
      const pathPtr = args[1] | 0;
      const pathLen = args[2] | 0;
      const base = basePathOf(fd);
      if (base === null) return { errno: E_BADF };
      const norm = normalizePath(base, readStr(pathPtr, pathLen));
      if (isMusicPath(norm)) return { errno: E_ROFS };
      try {
        const { parent, name } = await getParentAndName(norm);
        await parent.getDirectoryHandle(name, { create: true });
        return { errno: E_SUCCESS };
      } catch (e) {
        return { errno: errnoFromError(e) };
      }
    }

    case OP_PATH_REMOVE_DIRECTORY: {
      const fd = args[0] | 0;
      const pathPtr = args[1] | 0;
      const pathLen = args[2] | 0;
      const base = basePathOf(fd);
      if (base === null) return { errno: E_BADF };
      const norm = normalizePath(base, readStr(pathPtr, pathLen));
      if (isMusicPath(norm)) return { errno: E_ROFS };
      try {
        const { parent, name } = await getParentAndName(norm);
        await parent.getDirectoryHandle(name);
        await parent.removeEntry(name);
        return { errno: E_SUCCESS };
      } catch (e) {
        return { errno: errnoFromError(e) };
      }
    }

    case OP_PATH_UNLINK_FILE: {
      const fd = args[0] | 0;
      const pathPtr = args[1] | 0;
      const pathLen = args[2] | 0;
      const base = basePathOf(fd);
      if (base === null) return { errno: E_BADF };
      const norm = normalizePath(base, readStr(pathPtr, pathLen));
      if (isMusicPath(norm)) return { errno: E_ROFS };
      try {
        const { parent, name } = await getParentAndName(norm);
        try {
          await parent.getFileHandle(name);
        } catch (e: any) {
          if (e && e.name === "TypeMismatchError") return { errno: E_ISDIR };
          throw e;
        }
        await parent.removeEntry(name);
        return { errno: E_SUCCESS };
      } catch (e) {
        return { errno: errnoFromError(e) };
      }
    }

    case OP_PATH_RENAME: {
      const oldFd = args[0] | 0;
      const oldPtr = args[1] | 0;
      const oldLen = args[2] | 0;
      const newFd = args[3] | 0;
      const newPtr = args[4] | 0;
      const newLen = args[5] | 0;
      const oldBase = basePathOf(oldFd);
      const newBase = basePathOf(newFd);
      if (oldBase === null || newBase === null) return { errno: E_BADF };
      const oldNorm = normalizePath(oldBase, readStr(oldPtr, oldLen));
      const newNorm = normalizePath(newBase, readStr(newPtr, newLen));
      if (isMusicPath(oldNorm) || isMusicPath(newNorm)) return { errno: E_ROFS };
      if (oldNorm === newNorm) return { errno: E_SUCCESS };
      try {
        const oldLoc = await getParentAndName(oldNorm);
        const newLoc = await getParentAndName(newNorm);
        let oldHandle: any = null;
        let oldIsDir = false;
        try {
          oldHandle = await oldLoc.parent.getFileHandle(oldLoc.name);
        } catch (e: any) {
          if (e && e.name === "TypeMismatchError") {
            oldHandle = await oldLoc.parent.getDirectoryHandle(oldLoc.name);
            oldIsDir = true;
          } else {
            throw e;
          }
        }
        const install = oldIsDir && isStemsInstall(oldNorm, newNorm);
        // IdbDir.move deletes entries individually, so it cannot publish a
        // model atomically. Use the manifest-last path there too.
        if (oldHandle && typeof oldHandle.move === "function" && !(install && oldHandle instanceof IdbDir)) {
          try {
            await oldHandle.move(newLoc.parent, newLoc.name);
            stats.moveUsed++;
            return { errno: E_SUCCESS };
          } catch (e) {
            if (oldIsDir && (e as Error).name !== "NotSupportedError") throw e;
          }
        }
        if (install) {
          await installStemsDirectory(oldLoc.parent, oldHandle, oldLoc.name, newLoc.name, copyFileHandle);
          stats.moveFallback++;
          return { errno: E_SUCCESS };
        }
        if (oldIsDir) return { errno: E_NOTSUP };
        const file = await oldHandle.getFile();
        const newHandle = await newLoc.parent.getFileHandle(newLoc.name, { create: true });
        await copyFileHandle(file, newHandle);
        await oldLoc.parent.removeEntry(oldLoc.name);
        stats.moveFallback++;
        return { errno: E_SUCCESS };
      } catch (e) {
        return { errno: errnoFromError(e) };
      }
    }

    case OP_FD_READ: {
      const fd = args[0] | 0;
      const iovsPtr = args[1] | 0;
      const iovsLen = args[2] | 0;
      const nreadPtr = args[3] | 0;
      const entry = fds.get(fd);
      if (!entry || entry.kind !== "file") return { errno: E_BADF };
      const iovs = iovecs(iovsPtr, iovsLen);
      let total = 0;
      if (entry.picked) {
        const fr = new FileReaderSync();
        const SLICE = 64 * 1024;
        outer: for (const [p, l] of iovs) {
          if (l === 0) continue;
          let written = 0;
          while (written < l) {
            const start = entry.offset;
            if (start >= entry.picked.size) break outer;
            const want = Math.min(SLICE, l - written, entry.picked.size - start);
            const end = start + want;
            const ab = fr.readAsArrayBuffer(entry.picked.slice(start, end));
            const chunk = new Uint8Array(ab);
            u8.set(chunk, p + written);
            entry.offset += chunk.length;
            total += chunk.length;
            written += chunk.length;
            stats.pickedSlices++;
            stats.pickedBytes += chunk.length;
            if (chunk.length < want) break outer;
          }
        }
      } else if (entry.sync) {
        for (const [p, l] of iovs) {
          if (l === 0) continue;
          const n = syncReadInto(entry.sync, entry.offset, l, u8, p);
          entry.offset += n;
          total += n;
          if (n < l) break;
        }
      } else if (entry.handle) {
        for (const [p, l] of iovs) {
          if (l === 0) continue;
          const bytes = await handleReadAt(entry.handle, entry.offset, l);
          if (bytes.length === 0) break;
          u8.set(bytes, p);
          entry.offset += bytes.length;
          total += bytes.length;
          if (bytes.length < l) break;
        }
      }
      dv.setUint32(nreadPtr, total, true);
      return { errno: E_SUCCESS, r0: total };
    }

    case OP_FD_WRITE: {
      const fd = args[0] | 0;
      const iovsPtr = args[1] | 0;
      const iovsLen = args[2] | 0;
      const nwrittenPtr = args[3] | 0;
      const entry = fds.get(fd);
      if (!entry || entry.kind !== "file") return { errno: E_BADF };
      if (!entry.writable || !entry.handle) return { errno: E_BADF };
      const iovs = iovecs(iovsPtr, iovsLen);
      const total = iovs.reduce((a, [, l]) => a + l, 0);
      const bytes = new Uint8Array(total);
      let at = 0;
      for (const [p, l] of iovs) {
        bytes.set(u8.subarray(p, p + l), at);
        at += l;
      }
      if (entry.sync) {
        syncWriteAll(entry.sync, entry.offset, bytes);
      } else {
        await handleWriteAt(entry.handle, entry.offset, bytes);
      }
      entry.offset += total;
      entry.file = undefined;
      entry.size = Math.max(entry.size, entry.offset);
      dv.setUint32(nwrittenPtr, total, true);
      return { errno: E_SUCCESS, r0: total };
    }

    case OP_FD_CLOSE: {
      const fd = args[0] | 0;
      const entry = fds.get(fd);
      if (entry && entry.kind === "file" && entry.sync) {
        try {
          entry.sync.flush();
        } catch {
          /* best effort */
        }
        try {
          entry.sync.close();
        } catch {
          /* already closed */
        }
      }
      if (fds.has(fd) && fd > 3) fds.delete(fd);
      return { errno: E_SUCCESS };
    }

    case OP_FD_SYNC: {
      const fd = args[0] | 0;
      const entry = fds.get(fd);
      if (!entry || entry.kind !== "file") return { errno: E_BADF };
      if (entry.sync) {
        try {
          entry.sync.flush();
        } catch {
          return { errno: E_IO };
        }
      }
      return { errno: E_SUCCESS };
    }

    case OP_FD_FILESTAT_SET_SIZE: {
      const fd = args[0] | 0;
      const lo = args[1] >>> 0;
      const hi = args[2] >>> 0;
      const sizeBig = (BigInt(hi) << 32n) | BigInt(lo);
      if (sizeBig > BigInt(Number.MAX_SAFE_INTEGER)) return { errno: E_INVAL };
      const size = Number(sizeBig);
      const entry = fds.get(fd);
      if (!entry || entry.kind !== "file") return { errno: E_BADF };
      if (!entry.writable || !entry.handle) return { errno: E_BADF };
      await handleTruncate(entry.handle, entry.sync, size);
      entry.size = size;
      entry.file = undefined;
      return { errno: E_SUCCESS };
    }

    case OP_FD_SEEK: {
      const fd = args[0] | 0;
      const lo = args[1] >>> 0;
      const hi = args[2] >>> 0;
      const whence = args[3] | 0;
      const outPtr = args[4] | 0;
      const entry = fds.get(fd);
      if (!entry || entry.kind !== "file") return { errno: E_BADF };
      let off = (BigInt(hi) << 32n) | BigInt(lo);
      if (off >= 1n << 63n) off -= 1n << 64n;
      let target = Number(off);
      if (whence === 1) target += entry.offset;
      else if (whence === 2) target += await entrySize(entry);
      else if (whence !== 0) return { errno: E_INVAL };
      if (target < 0) return { errno: E_INVAL };
      entry.offset = target;
      dv.setBigUint64(outPtr, BigInt(target), true);
      return { errno: E_SUCCESS, r0: target };
    }

    case OP_FD_FDSTAT_GET: {
      const fd = args[0] | 0;
      const ptr = args[1] | 0;
      const entry = fds.get(fd);
      if (!entry) return { errno: E_BADF };
      for (let i = 0; i < 24; i++) u8[ptr + i] = 0;
      u8[ptr] = entry.kind === "dir" ? FT_DIRECTORY : FT_REGULAR_FILE;
      dv.setUint16(ptr + 2, 0, true);
      dv.setBigUint64(ptr + 8, BigInt(ALL_RIGHTS), true);
      dv.setBigUint64(ptr + 16, BigInt(ALL_RIGHTS), true);
      return { errno: E_SUCCESS };
    }

    case OP_FD_FILESTAT_GET: {
      const fd = args[0] | 0;
      const ptr = args[1] | 0;
      const entry = fds.get(fd);
      if (!entry) return { errno: E_BADF };
      if (entry.kind === "dir") {
        writeFilestat(dv, u8, ptr, FT_DIRECTORY, 0n, 0);
      } else {
        let mtime = 0;
        if (entry.picked) mtime = entry.picked.lastModified;
        else if (entry.file) mtime = entry.file.lastModified ?? 0;
        else if (entry.handle && typeof entry.handle.getFile === "function") {
          try {
            const f = await entry.handle.getFile();
            mtime = f.lastModified ?? 0;
          } catch {
            mtime = 0;
          }
        }
        const size = BigInt(await entrySize(entry));
        writeFilestat(dv, u8, ptr, FT_REGULAR_FILE, size, mtime);
      }
      return { errno: E_SUCCESS };
    }

    case OP_FD_READDIR: {
      const fd = args[0] | 0;
      const bufPtr = args[1] | 0;
      const bufLen = args[2] | 0;
      const cookieLo = args[3] >>> 0;
      const bufusedPtr = args[5] | 0;
      const entry = fds.get(fd);
      if (!entry || entry.kind !== "dir") return { errno: E_NOTDIR };
      if (!entry.entries) {
        const list: Array<{ name: string; kind: string }> = [];
        if (entry.path === "/music") {
          for (const key of pickedFiles.keys()) {
            const name = key.slice("/music/".length);
            if (name) list.push({ name, kind: "file" });
          }
        } else {
          const dir = await getDirByPath(entry.path, false);
          for await (const [name, handle] of dir.entries()) {
            list.push({ name, kind: handle.kind });
          }
        }
        list.sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0));
        entry.entries = list;
      }
      let off = 0;
      let idx = Number(cookieLo);
      const list = entry.entries;
      while (idx < list.length) {
        const nameBytes = encoder.encode(list[idx].name);
        const need = 24 + nameBytes.length;
        if (off + need > bufLen) break;
        const base = bufPtr + off;
        dv.setBigUint64(base, BigInt(idx + 1), true);
        dv.setBigUint64(base + 8, 0n, true);
        dv.setUint32(base + 16, nameBytes.length, true);
        u8[base + 20] = list[idx].kind === "directory" ? FT_DIRECTORY : FT_REGULAR_FILE;
        u8[base + 21] = 0;
        u8[base + 22] = 0;
        u8[base + 23] = 0;
        u8.set(nameBytes, base + 24);
        off += need;
        idx++;
      }
      dv.setUint32(bufusedPtr, off, true);
      return { errno: E_SUCCESS, r0: off };
    }

    default:
      return { errno: E_NOSYS };
  }
}

async function hostWriteFile(path: string, data: ArrayBuffer | Uint8Array): Promise<void> {
  const norm = normalizePath("/", path);
  if (isMusicPath(norm)) throw domErr("NotAllowedError", "music files are read-only");
  const { parentPath, name } = await (async () => {
    const segs = segments(norm);
    if (segs.length === 0) throw domErr("InvalidModificationError", "root is a directory");
    return { parentPath: segs.length === 1 ? "/" : "/" + segs.slice(0, -1).join("/"), name: segs[segs.length - 1] };
  })();
  // Host uploads may create nested job and library directories on a fresh
  // origin. WASI mkdir still requires the immediate parent to exist.
  const parent = await getDirByPath(parentPath, true);
  const handle = await parent.getFileHandle(name, { create: true });
  const bytes = data instanceof Uint8Array ? data : new Uint8Array(data);
  // Host writes transfer a private buffer. Keep that buffer for the upload.
  if (handle instanceof MemFile && data instanceof ArrayBuffer && norm.startsWith(RENDER_ROOT + "/")) {
    if (bytes.length > MAX_RENDER_BYTES) throw domErr("QuotaExceededError", "file too large");
    handle.data = bytes;
    handle.mtime = Date.now();
  } else {
    await writeHandleWhole(handle, bytes);
  }
  // Drop any cached dir listings in open fds.
  for (const e of fds.values()) if (e.kind === "dir") e.entries = undefined;
}

async function hostReadFile(path: string): Promise<ArrayBuffer | null> {
  const norm = normalizePath("/", path);
  if (isMusicPath(norm)) return null;
  try {
    const { parent, name } = await getParentAndName(norm);
    const handle = await parent.getFileHandle(name);
    const file = await handle.getFile();
    const render = /^\/data\/render\/[0-9a-f]{32}\/output\.wav$/.test(norm);
    if (file.size > (render ? MAX_RENDER_BYTES : 64 * 1024 * 1024)) throw domErr("RangeError", "file too large");
    return await file.arrayBuffer();
  } catch (e: any) {
    if (e && e.name === "NotFoundError") return null;
    throw e;
  }
}

async function hostRemovePath(path: string, recursive: boolean): Promise<void> {
  const norm = normalizePath("/", path);
  if (isMusicPath(norm)) throw domErr("NotAllowedError", "music files are read-only");
  if (recursive && /^\/data\/render\/[0-9a-f]{32}$/.test(norm)) {
    // A crashed engine cannot send FD_CLOSE. Release only this job's memory
    // descriptors, leaving open music files and other jobs untouched.
    for (const [fd, entry] of fds) {
      if (entry.path === norm || entry.path.startsWith(norm + "/")) fds.delete(fd);
    }
  }
  try {
    const { parent, name } = await getParentAndName(norm);
    await parent.removeEntry(name, { recursive });
  } catch (e: any) {
    if (e && e.name === "NotFoundError") return;
    throw e;
  }
  for (const e of fds.values()) if (e.kind === "dir") e.entries = undefined;
}

async function hostListDir(path: string): Promise<Array<{ name: string; kind: string }>> {
  const norm = normalizePath("/", path);
  const dir = await getDirByPath(norm, false);
  const list: Array<{ name: string; kind: string }> = [];
  for await (const [name, handle] of dir.entries()) {
    list.push({ name, kind: handle.kind });
  }
  list.sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0));
  return list;
}

function errorText(e: any): string {
  return String((e && e.message) || e);
}

async function handleRequest(_port: MessagePort, msg: any) {
  const { slot, sab } = msg;
  if (!ioCtrlSab) return;
  const ctrl = new Int32Array(ioCtrlSab);
  const base = slot * IO_SLOT_STRIDE;
  const op = Atomics.load(ctrl, base + S_OP);
  const args: number[] = [];
  for (let i = 0; i < 9; i++) args.push(Atomics.load(ctrl, base + S_ARGS + i));
  stats.requests++;
  const name = OPS[op] ?? String(op);
  stats.byOp[name] = (stats.byOp[name] ?? 0) + 1;
  const dv = new DataView(sab);
  const u8 = new Uint8Array(sab);
  let res: OpResult;
  try {
    await bootPromise;
    res = await doOp(op, args, dv, u8, sab);
  } catch (e: any) {
    res = { errno: errnoFromError(e) };
    stats.errors++;
    stats.lastError = `${name}: ${errorText(e)}`;
  }
  Atomics.store(ctrl, base + S_ERRNO, res.errno | 0);
  Atomics.store(ctrl, base + S_R0, (res.r0 ?? 0) | 0);
  Atomics.store(ctrl, base + S_R1, (res.r1 ?? 0) | 0);
  Atomics.store(ctrl, base + S_R2, (res.r2 ?? 0) | 0);
  Atomics.store(ctrl, base + S_STATE, 2);
  Atomics.notify(ctrl, base + S_STATE, 1);
  Atomics.add(ctrl, IO_FREE_WORD, 1);
  Atomics.notify(ctrl, IO_FREE_WORD, 1);
}

let chain: Promise<void> = Promise.resolve();
function enqueue(port: MessagePort, msg: any) {
  chain = chain
    .then(() => handleRequest(port, msg))
    .catch((e) => {
      console.error("io-worker handler failed", e);
    });
}

async function handleHostMessage(msg: any): Promise<void> {
  if (msg.type === "init") {
    ioCtrlSab = msg.ioCtrl as SharedArrayBuffer;
    try {
      await bootPromise;
      sw.postMessage({ type: "ready", backend: stats.backend, opfsError: stats.opfsError });
    } catch (e: any) {
      sw.postMessage({ type: "ready", backend: stats.backend, opfsError: stats.opfsError, error: errorText(e) });
    }
    return;
  }
  if (msg.type === "port") {
    const port = msg.port as MessagePort;
    port.onmessage = (pev) => enqueue(port, pev.data);
    return;
  }
  if (msg.type === "picked") {
    const path = String(msg.path);
    pickedFiles.set(path, msg.file as File);
    sw.postMessage({ type: "picked-ack", path, size: msg.file.size });
    return;
  }
  if (msg.type === "music-set") {
    const files = Array.isArray(msg.files) ? (msg.files as File[]) : [];
    pickedFiles = new Map(files.map((f, i) => [`/music/${i}`, f] as [string, File]));
    const paths = [...pickedFiles.keys()];
    sw.postMessage({ type: "ack", id: msg.id, ok: true, paths });
    return;
  }
  if (msg.type === "host-write") {
    try {
      await bootPromise;
      await hostWriteFile(String(msg.path), msg.data);
      sw.postMessage({ type: "ack", id: msg.id, ok: true });
    } catch (e: any) {
      sw.postMessage({ type: "ack", id: msg.id, ok: false, error: errorText(e) });
    }
    return;
  }
  if (msg.type === "host-read") {
    try {
      await bootPromise;
      const data = await hostReadFile(String(msg.path));
      sw.postMessage({ type: "ack", id: msg.id, ok: true, data }, data ? [data] : undefined);
    } catch (e: any) {
      sw.postMessage({ type: "ack", id: msg.id, ok: false, error: errorText(e) });
    }
    return;
  }
  if (msg.type === "host-remove") {
    try {
      await bootPromise;
      await hostRemovePath(String(msg.path), Boolean(msg.recursive));
      sw.postMessage({ type: "ack", id: msg.id, ok: true });
    } catch (e: any) {
      sw.postMessage({ type: "ack", id: msg.id, ok: false, error: errorText(e) });
    }
    return;
  }
  if (msg.type === "host-list") {
    try {
      await bootPromise;
      const entries = await hostListDir(String(msg.path));
      sw.postMessage({ type: "ack", id: msg.id, ok: true, entries });
    } catch (e: any) {
      sw.postMessage({ type: "ack", id: msg.id, ok: false, error: errorText(e) });
    }
    return;
  }
  if (msg.type === "get-stats") {
    sw.postMessage({ type: "stats", stats: JSON.parse(JSON.stringify(stats)) });
  }
}

sw.onmessage = (ev: MessageEvent) => {
  const msg = ev.data;
  if (!msg) return;
  void handleHostMessage(msg);
};
