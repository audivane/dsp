import { expect, it, vi } from "vitest";
import { stemsMethods } from "../../store/slices/stems";
import { uploadStemModelFolder } from "./files";
import type { EngineHost } from "./host";
import { installStemsDirectory, isStemsInstall } from "./stems-install";

const stageName = ".import-0-123";
const manifest = "stems-model.json";

it("limits copy publication to WASI model installs", () => {
  const stage = "/data/stems/" + stageName;
  expect(isStemsInstall(stage, "/data/stems/model-1")).toBe(true);
  expect(isStemsInstall(stage, "/data/stems/.hidden")).toBe(false);
  expect(isStemsInstall(stage, "/data/stems/model/nested")).toBe(false);
  expect(isStemsInstall("/data/stems/original", "/data/stems/model")).toBe(false);
  expect(isStemsInstall(stage, "/data/files/model")).toBe(false);
});

function fixture(existing = false) {
  const events: string[] = [];
  const dest = {
    getDirectoryHandle: async () => dest,
    getFileHandle: async (name: string) => {
      events.push(name);
      return {};
    },
  };
  const parent = {
    getDirectoryHandle: async (_name: string, opts?: { create: boolean }) => {
      if (!opts?.create && !existing) throw new DOMException("missing", "NotFoundError");
      return dest;
    },
    removeEntry: async (name: string) => events.push("remove " + name),
  };
  const file = { kind: "file", getFile: async () => new File(["record"], manifest) };
  const nested = { kind: "directory", async *entries() { yield ["graph", file]; } };
  const stage = {
    getFileHandle: async () => file,
    async *entries() {
      yield [manifest, file];
      yield ["split", nested];
    },
  };
  type Dir = Parameters<typeof installStemsDirectory>[0];
  const install = (copy = async () => { events.push("copied"); }) =>
    installStemsDirectory(parent as unknown as Dir, stage as unknown as Dir, stageName, "model", copy);
  return { install, events };
}

it("copies nested graphs before publishing and only then removes the stage", async () => {
  const { install, events } = fixture();
  await install();
  expect(events).toEqual(["graph", "copied", manifest, "copied", "remove " + stageName]);
});

it("rolls back only its own destination on copy failure", async () => {
  const { install, events } = fixture();
  await expect(install(async () => { throw Error("quota"); })).rejects.toThrow("quota");
  expect(events).toEqual(["graph", "remove model"]);
  const occupied = fixture(true);
  await expect(occupied.install()).rejects.toThrow("already exists");
  expect(occupied.events).toEqual([]);
});

it("removes a partial upload on write failure", async () => {
  const writeHostFile = vi.fn().mockResolvedValueOnce(undefined).mockRejectedValueOnce(Error("full"));
  const removeHostPath = vi.fn().mockResolvedValue(undefined);
  const host = { writeHostFile, removeHostPath } as unknown as EngineHost;
  await expect(uploadStemModelFolder(host, [new File([], "a"), new File([], "b")])).rejects.toThrow("full");
  const dir = writeHostFile.mock.calls[0][0].slice(0, -2);
  expect(dir).toMatch(/^\/data\/stems-import\/[^/]+$/);
  expect(removeHostPath).toHaveBeenCalledWith(dir, true);
});

function storeFixture() {
  const removeHostPath = vi.fn().mockResolvedValue(undefined);
  const picked = "/data/stems-import/owned";
  let listener: (() => void) | undefined;
  const store = {
    ...stemsMethods,
    transport: { kind: "engine", host: { removeHostPath }, pickStemsModel: async () => picked },
    state: { transport: "engine", status: { stems: { import: { n: 1, state: "done" } } } },
    subscribe(fn: () => void) { listener = fn; return () => { listener = undefined; }; },
    call: vi.fn().mockResolvedValue({ import: 2 }),
    set: vi.fn(),
  };
  return { store, picked, removeHostPath, update(n: number, state: string) {
    store.state.status.stems.import = { n, state };
    listener?.();
  } };
}

it.each(["done", "failed"])("releases only the finished upload on %s", async (state) => {
  const { store, picked, removeHostPath, update } = storeFixture();
  await store.importStemsModel();
  update(2, "running");
  expect(removeHostPath).not.toHaveBeenCalled();
  update(2, state);
  update(2, state);
  expect(removeHostPath).toHaveBeenCalledExactlyOnceWith(picked, true);
});

it("handles completion before acknowledgement and refuses to delete caller paths", async () => {
  const { store, picked, removeHostPath, update } = storeFixture();
  update(2, "done");
  await store.importStemsModel();
  expect(removeHostPath).toHaveBeenCalledExactlyOnceWith(picked, true);
  removeHostPath.mockClear();
  await store.importStemsModel("/data/stems-import/original");
  expect(removeHostPath).not.toHaveBeenCalled();
  store.call.mockRejectedValueOnce(Error("refused"));
  await store.importStemsModel();
  expect(removeHostPath).toHaveBeenCalledExactlyOnceWith(picked, true);
});
