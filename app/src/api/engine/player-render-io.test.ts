import { afterEach, expect, it, vi } from "vitest";
import {
  E_BADF, E_NOSPC, E_SUCCESS, IO_CTRL_WORDS, O_CREAT, O_EXCL, OP_FD_CLOSE,
  OP_FD_FILESTAT_SET_SIZE, OP_FD_SEEK, OP_FD_WRITE, OP_PATH_OPEN,
  RIGHT_FD_WRITE, S_ARGS, S_ERRNO, S_OP, S_STATE,
} from "./io-protocol";

afterEach(() => {
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

it("keeps renders off persistent storage and releases abandoned descriptors by job", async () => {
  // The persistent directory accepts only boot-time lookups. Drive the real
  // worker via its host messages and a single WASI shared-memory slot.
  const directory = vi.fn(async () => ({}));
  vi.stubGlobal("navigator", { storage: { getDirectory: async () => ({
    getDirectoryHandle: async () => ({ getDirectoryHandle: directory }),
  }) } });
  type Reply = { type: string; ok?: boolean; data?: ArrayBuffer; backend?: string };
  const worker = { onmessage: (_event: { data: unknown }) => {}, postMessage: (_reply: Reply) => {} };
  vi.stubGlobal("self", worker);
  await import("./io-worker");
  function host(type: string, path?: string, data?: ArrayBuffer) {
    return new Promise<Reply>((resolve, reject) => {
      worker.postMessage = (r) => r.ok === false ? reject(r) : resolve(r);
      worker.onmessage({ data: { type, path, data, recursive: true, ioCtrl: ctrl.buffer } });
    });
  }
  const ctrl = new Int32Array(new SharedArrayBuffer(IO_CTRL_WORDS * 4));
  expect((await host("init")).backend).toBe("opfs");
  directory.mockClear();
  const port = { onmessage: (_event: { data: unknown }) => {} };
  worker.onmessage({ data: { type: "port", port } });
  const chunk = 4096;
  const sab = new SharedArrayBuffer(chunk + 256);
  const memory = new Uint8Array(sab);
  const view = new DataView(sab);
  async function op(code: number, ...args: number[]) {
    ctrl.fill(0);
    ctrl[S_OP] = code;
    ctrl.set(args, S_ARGS);
    port.onmessage({ data: { slot: 0, sab } });
    await new Promise<void>((resolve) => setImmediate(resolve));
    expect(ctrl[S_STATE]).toBe(2);
    return ctrl[S_ERRNO];
  }
  async function output(dir: string) {
    await host("host-write", dir + "/settings.json", new ArrayBuffer(2));
    const path = dir + "/output.wav";
    memory.set(new TextEncoder().encode(path), 64);
    expect(await op(OP_PATH_OPEN, 3, 64, path.length, O_CREAT | O_EXCL, RIGHT_FD_WRITE, 0, 0, 16)).toBe(E_SUCCESS);
    return view.getUint32(16, true);
  }
  const first = "/data/render/" + "1".repeat(32);
  const second = "/data/render/" + "2".repeat(32);
  const fd = await output(first);
  const other = await output(second);
  expect(await op(OP_FD_FILESTAT_SET_SIZE, fd, 256 * 1024 * 1024 + 1, 0)).toBe(E_NOSPC);

  view.setUint32(0, 256, true);
  view.setUint32(4, chunk, true);
  const set = vi.spyOn(Uint8Array.prototype, "set");
  for (let i = 0; i < 65; ++i) {
    memory.fill(i, 256);
    expect(await op(OP_FD_WRITE, fd, 0, 1, 16)).toBe(E_SUCCESS);
  }
  // Growth copies existing contents once per doubling, not once per write.
  expect(set.mock.calls.filter(([src]) => src.length > chunk).length).toBeLessThan(8);
  set.mockRestore();
  expect(await op(OP_FD_SEEK, fd, 4, 0, 0, 16)).toBe(E_SUCCESS);
  view.setUint32(4, 1, true);
  memory[256] = 99;
  expect(await op(OP_FD_WRITE, fd, 0, 1, 16)).toBe(E_SUCCESS);
  const bytes = new Uint8Array((await host("host-read", first + "/output.wav")).data!);
  expect(bytes.length).toBe(chunk * 65);
  expect([bytes[4], bytes[chunk], bytes.at(-1)]).toEqual([99, 1, 64]);
  await host("host-remove", first);
  expect(await op(OP_FD_WRITE, fd, 0, 1, 16)).toBe(E_BADF);
  expect((await host("host-read", first + "/settings.json")).data).toBeNull();
  expect(await op(OP_FD_WRITE, other, 0, 1, 16)).toBe(E_SUCCESS);
  expect(await op(OP_FD_CLOSE, other)).toBe(E_SUCCESS);
  await host("host-remove", second);
  expect(directory).not.toHaveBeenCalled();
});
