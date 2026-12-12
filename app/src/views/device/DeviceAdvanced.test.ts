import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { afterEach, expect, it, vi } from "vitest";
import { MockDaemon, MockTransport } from "../../api/mock/mock";
import { AppStore, type AppState } from "../../store/store";
import { DeviceAdvanced } from "./DeviceAdvanced";
import { FollowersPanel } from "./FollowersPanel";
import { followerAdviceKey } from "./followerAdvice";

const fixture = vi.hoisted(() => ({ store: null as AppStore | null }));
vi.mock("../../store/store", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../store/store")>()),
  store: () => fixture.store,
  useApp: (select: (s: AppState) => unknown) => select(fixture.store!.getState()),
}));

afterEach(() => vi.unstubAllGlobals());

function setup(legacyFollowers = false) {
  const d = new MockDaemon({ followers: ["USB", "SPK", "PCH"], legacyFollowers });
  const app = fixture.store = new AppStore(new MockTransport(d));
  vi.stubGlobal("localStorage", { getItem: (key: string) => key === "avdsp-device-advanced" ? "1" : null });
  app.set({ conn: "up", config: d.config, status: d.status(), devices: d.listDevices() });
  return d;
}

const advanced = (extraOutputs: boolean, advice?: number) => renderToStaticMarkup(createElement(DeviceAdvanced, { extraOutputs, advice, ref: null }));
const panel = (advice?: number) => renderToStaticMarkup(createElement(FollowersPanel, { advice, showLimit: () => {} }));

it("keeps the limit independent of the buffer control and hides it on unsupported systems", () => {
  const d = setup();
  expect(advanced(false)).not.toContain("Maximum extra outputs");
  expect(advanced(false)).toContain("Buffer size");
  Reflect.deleteProperty(d.config, "quantum");
  expect(advanced(true)).toContain("Maximum extra outputs");
});

it("shows the fixed count on older engines and offers no unsupported edit", () => {
  setup(true);
  expect(advanced(true)).not.toContain("Maximum extra outputs");
  expect(panel()).toContain("3 of 3 in use");
  expect(panel()).toContain("Update the engine to change the limit");
});

it("shows parked devices immediately, even before the new status arrives", () => {
  const d = setup();
  d.handle({ method: "set_max_followers", params: { max_followers: 0 } });
  const html = panel();
  expect(html).toContain("0 of 0 in use · 3 parked");
  expect(html).toContain("return muted");
  expect(html).toContain("Change limit in Advanced");
  expect(html).toMatch(/aria-label="Play on Hi-res USB DAC"[^>]*disabled/);
  expect(html).not.toMatch(/In sync|Main device delayed|Varispeed tops out|Volume of/);
});

it("shows a suggestion below current usage in Also play on, including zero, without applying it", () => {
  const d = setup();
  expect(panel()).not.toContain("CPU budget");
  expect(panel(3)).not.toContain("CPU budget");
  const html = panel(0);
  expect(html).toContain("A limit of 0 (main only) may avoid dropouts");
  expect(html).toContain("Review in Advanced");
  expect(html).not.toContain("Change limit in Advanced");
  expect(advanced(true, 1)).toContain("Use 1");
  expect(d.config.outputs.max_followers).toBe(3);
});

it("asks again only when something the estimate depends on changes", () => {
  const d = setup();
  const key = followerAdviceKey(d.config);
  const f = d.config.outputs.followers[0];
  Object.assign(f, { volume_db: -30, enabled: false, trim_ms: 4 });
  d.handle({ method: "set_volume", params: { volume_db: -20, balance_db: 0, muted: false } });
  expect(followerAdviceKey(d.config)).toBe(key);
  f.chain_patch = { eq: null };
  expect(followerAdviceKey(d.config)).not.toBe(key);
  const patched = followerAdviceKey(d.config);
  // DSP off prices clock correction only.
  expect(followerAdviceKey({ ...d.config, dsp_enabled: !d.config.dsp_enabled })).not.toBe(patched);
  d.handle({ method: "set_max_followers", params: { max_followers: 2 } });
  expect(followerAdviceKey(d.config)).not.toBe(patched);
});
