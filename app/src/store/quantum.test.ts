import { afterEach, describe, expect, it } from "vitest";
import { MockDaemon, MockTransport } from "../api/mock/mock";
import { DaemonError, ErrorCode } from "../api/transport";
import { AppStore, clearStash } from "./store";

const until = async (pred: () => boolean, ms = 2000) => {
  const t = Date.now();
  while (!pred()) {
    if (Date.now() - t > ms) throw new Error("timed out");
    await new Promise((r) => setTimeout(r, 5));
  }
};

/** Refuses `set_config` once, as the engine does for a size over the CPU budget. */
class RefusingTransport extends MockTransport {
  refuseOnce = false;
  override async call<T>(method: string, params?: unknown): Promise<T> {
    if (method === "set_config" && this.refuseOnce) {
      this.refuseOnce = false;
      throw new DaemonError(ErrorCode.INVALID_PARAMS, "the chain does not fit the CPU budget at 192 kHz");
    }
    return super.call<T>(method, params);
  }
}

let stores: AppStore[] = [];
async function setup() {
  const t = new RefusingTransport(new MockDaemon());
  const s = new AppStore(t);
  stores.push(s);
  s.connect();
  await until(() => s.getState().conn === "up" && !!s.getState().config && !!s.getState().status);
  return { s, t };
}

afterEach(() => {
  for (const s of stores) s.disconnect();
  stores = [];
  clearStash();
});

describe("buffer size", () => {
  it("applies a size through set_config and keeps the rest of the config", async () => {
    const { s } = await setup();
    const before = s.getState().config!;
    expect(before.quantum).toBe(1024);
    expect(await s.setQuantum(256)).toBe(true);
    const after = s.getState().config!;
    expect(after.quantum).toBe(256);
    expect(after.device).toBe(before.device);
    expect(s.getState().status && (await s.call<{ quantum: number }>("status")).quantum).toBe(256);
  });

  it("keeps the previous size when the engine refuses", async () => {
    const { s, t } = await setup();
    expect(await s.setQuantum(512)).toBe(true);
    t.refuseOnce = true;
    let error: unknown = null;
    expect(await s.setQuantum(128, (e) => (error = e))).toBe(false);
    expect(error).toBeInstanceOf(DaemonError);
    expect(s.getState().config!.quantum).toBe(512);
  });

  it("sends nothing for a value the engine would refuse", async () => {
    const { s } = await setup();
    expect(await s.setQuantum(1000)).toBe(false);
    expect(await s.setQuantum(16384)).toBe(false);
    expect(s.getState().config!.quantum).toBe(1024);
  });

  it("the mock refuses an invalid quantum like the daemon", async () => {
    const { s } = await setup();
    const cur = await s.call<{ quantum: number }>("get_config");
    await expect(s.call("set_config", { ...cur, quantum: 1000 })).rejects.toThrow(/power of two/);
  });
});
