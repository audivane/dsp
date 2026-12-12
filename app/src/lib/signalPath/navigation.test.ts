// The Signal path's links and entry through the real store and the mock
// daemon: Main EQ targeting, the way back, a running blind test, and the
// connection epochs the view's live claims depend on.

import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { MockDaemon, MockTransport } from "../../api/mock/mock";
import { AppStore, clearStash } from "../../store/store";
import { canEnterPath, enterPath, followLink, noteView, pathMemory, rememberPath, resetPathMemory, showBack } from "./navigation";

const until = async (pred: () => boolean, ms = 3000) => {
  const t = Date.now();
  while (!pred()) {
    if (Date.now() - t > ms) throw new Error("timed out");
    await new Promise((r) => setTimeout(r, 5));
  }
};

/** Calls that only read. Anything else would be a write the view must never make. */
const READS = new Set(["get_config", "status", "list_streams", "now_playing", "list_presets", "list_devices", "get_output_eq", "list_overlays", "get_volume"]);

let stores: AppStore[] = [];
async function setup(withAb = false) {
  const daemon = new MockDaemon();
  daemon.config.ab = null;
  const s = new AppStore(new MockTransport(daemon, { request: 1, reply: 1, event: 1 }));
  stores.push(s);
  s.connect();
  await until(() => s.getState().conn === "up" && !!s.getState().config && !!s.getState().status);
  if (withAb) {
    await s.compareStage("dc");
    await s.whenIdle();
  }
  const calls: string[] = [];
  const call = s.transport.call.bind(s.transport);
  s.transport.call = ((method: string, params?: unknown) => {
    calls.push(method);
    return call(method, params);
  }) as typeof s.transport.call;
  return { s, daemon, calls };
}

beforeEach(() => resetPathMemory());
afterEach(() => {
  for (const s of stores) s.disconnect();
  stores = [];
  clearStash();
});

describe("signal path navigation", () => {
  it("Open Main EQ shows the main output even after a follower's EQ, and writes nothing", async () => {
    const { s, calls } = await setup(true);
    s.set({ view: "chain", eqTarget: "follower-1" });
    const ab = structuredClone(s.getState().config!.ab);
    followLink(s, { kind: "main_eq" });
    expect(s.getState().eqTarget).toBeNull();
    expect(s.getState().view).toBe("eq");
    await s.whenIdle();
    expect(calls.filter((m) => !READS.has(m))).toEqual([]);
    expect(s.getState().config!.ab).toEqual(ab);
  });

  it("other links keep the EQ page's device and offer the way back while the editor stays open", async () => {
    const { s } = await setup();
    s.set({ view: "chain", eqTarget: "follower-1" });
    rememberPath({ selected: "convolution" });
    followLink(s, { kind: "view", view: "conv" });
    expect(s.getState().eqTarget).toBe("follower-1");
    expect(showBack(s.getState())).toBe(true);
    expect(enterPath(s)).toBe(true);
    expect(s.getState().view).toBe("chain");
    expect(pathMemory()).toMatchObject({ selected: "convolution", refocus: true, returnTo: null });
    followLink(s, { kind: "view", view: "ups" });
    s.setView("limiter");
    noteView("limiter");
    s.setView("ups");
    expect(showBack(s.getState())).toBe(false);
  });

  it("cannot be entered during a blind test, which keeps running", async () => {
    const { s } = await setup(true);
    s.setView("ab");
    expect(await s.blindStart({ mode: "abx", trials: 5, feedback: "end" }, "A", "B")).toBeNull();
    expect(canEnterPath(s.getState())).toBe(false);
    expect(enterPath(s)).toBe(false);
    expect(s.getState().view).toBe("ab");
    expect(s.getState().blindRun?.phase).toBe("running");
    s.blindClose();
    expect(enterPath(s)).toBe(true);
  });

  it("marks config and status from before a reconnect until this connection reads them", async () => {
    const { s } = await setup();
    const st = () => s.getState();
    expect([st().configEpoch, st().statusEpoch]).toEqual([st().connEpoch, st().connEpoch]);
    s.onConnection("connecting");
    s.onConnection("up");
    expect(st().statusEpoch).not.toBe(st().connEpoch);
    expect(st().configEpoch).not.toBe(st().connEpoch);
    await until(() => st().statusEpoch === st().connEpoch && st().configEpoch === st().connEpoch);
  });
});
