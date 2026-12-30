import { afterEach, expect, it, vi } from "vitest";
import { preparePlayerStems } from "./player-stems";

afterEach(() => {
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

function fixture() {
  const files = new Map<string, Uint8Array>();
  const host = {
    readHostFile: vi.fn(async (key: string) => files.get(key) ?? null),
    writeHostFile: vi.fn(async (key: string, data: ArrayBuffer | Uint8Array) => {
      files.set(key, new Uint8Array(data));
    }),
  };
  vi.stubGlobal("document", { baseURI: "https://example.org/dsp/" });
  const request = vi.fn(async (_url: URL, _opts: RequestInit) => new Response(new Uint8Array(24)));
  vi.stubGlobal("fetch", request);
  return { host, request, controller: new AbortController() };
}

it("rejects corrupt local and remote payloads before committing a model", async () => {
  const { host, request, controller } = fixture();
  host.readHostFile.mockResolvedValue(new Uint8Array(1));
  await expect(preparePlayerStems(host, "quality", controller.signal)).rejects.toThrow("verification");
  expect(request.mock.calls[0][0].href).toBe("https://example.org/dsp/stems/v1/quality/weights.bin");
  expect(request.mock.calls[0][1]).toMatchObject({ mode: "same-origin", redirect: "error" });
  expect(host.writeHostFile).not.toHaveBeenCalled();
});

it("cancels pending model loads before any network access", async () => {
  const { host, request, controller } = fixture();
  controller.abort();
  await expect(preparePlayerStems(host, "small", controller.signal)).rejects.toMatchObject({ name: "AbortError" });
  expect(request).not.toHaveBeenCalled();
});
