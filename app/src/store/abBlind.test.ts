// Blind tests through the store, against the mock daemon: the mask, the
// real side behind each button, the result and its export, and the ways a
// run is abandoned.

import { afterEach, describe, expect, it } from "vitest";
import { MockDaemon, MockTransport } from "../api/mock/mock";
import { AppStore, clearStash } from "./store";

const until = async (pred: () => boolean, ms = 3000) => {
  const t = Date.now();
  while (!pred()) {
    if (Date.now() - t > ms) throw new Error("timed out");
    await new Promise((r) => setTimeout(r, 5));
  }
};

let stores: AppStore[] = [];
async function setup() {
  const daemon = new MockDaemon();
  daemon.config.ab = null;
  const s = new AppStore(new MockTransport(daemon, { request: 1, reply: 1, event: 1 }));
  stores.push(s);
  s.connect();
  await until(() => s.getState().conn === "up" && !!s.getState().config && !!s.getState().status);
  await s.compareStage("dc");
  await s.whenIdle();
  return { s, daemon };
}

afterEach(() => {
  for (const s of stores) s.disconnect();
  stores = [];
  clearStash();
});

describe("blind test", () => {

  it("a run is abandoned, never scored, when the view, the sides or A/B change", async () => {
    const { s, daemon } = await setup();
    await s.blindStart({ mode: "abx", trials: 5, feedback: "each" }, "A", "B");
    await s.blindPlay("a");
    s.blindAnswer("A");
    s.setView("eq");
    expect(s.getState().blindRun?.phase).toBe("abandoned");
    expect(s.getState().blindRun?.reason).toMatch(/left/);
    await until(() => s.getState().status?.ab?.blind === false);
    const e = s.blindExport()!;
    expect([e.outcome, e.result, e.trials.length]).toEqual(["abandoned", null, 1]);
    s.blindClose();

    s.setView("ab");
    await s.blindStart({ mode: "abx", trials: 5, feedback: "end" }, "A", "B");
    await until(() => !!s.getState().status?.ab?.blind);
    await s.setAbHeadroom({ mode: "fixed", db: 2 });
    await until(() => s.getState().blindRun?.phase === "abandoned");
    expect(daemon.abBlind).toBe(false);
    s.blindClose();

    await s.blindStart({ mode: "abx", trials: 5, feedback: "end" }, "A", "B");
    await until(() => !!s.getState().status?.ab?.blind);
    await s.setAbSource("off");
    await until(() => s.getState().blindRun?.phase === "abandoned");
    expect(s.getState().blindRun?.reason).toMatch(/A\/B was turned off/);
  });

  it("the level measurement is refused while the mask is set", async () => {
    const { s } = await setup();
    await s.blindStart({ mode: "abx", trials: 5, feedback: "end" }, "A", "B");
    expect(await s.abMeasure("start")).toMatch(/blind test/);
  });
});
