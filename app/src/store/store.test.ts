import { afterEach, describe, expect, it, vi } from "vitest";
import { MockDaemon, MockTransport, type MockLatency } from "../api/mock/mock";
import { DaemonError, ErrorCode } from "../api/transport";
import { profilePeakGainDb } from "../lib/eq/eqmath";
import { AppStore, clearStash } from "./store";

const until = async (pred: () => boolean, ms = 2000) => {
  const t = Date.now();
  while (!pred()) {
    if (Date.now() - t > ms) throw new Error("timed out");
    await new Promise((r) => setTimeout(r, 5));
  }
};
const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));

/** Records every call the store makes. */
class SpyTransport extends MockTransport {
  calls: { method: string; params: unknown }[] = [];
  refuse = new Set<string>();
  /** Calls of these methods wait for the promise before they are delivered. */
  hold = new Map<string, Promise<void>>();
  /** Calls of these methods run now; their reply waits for the promise. */
  holdReply = new Map<string, Promise<void>>();
  /** The next call of each of these methods times out. */
  timeoutOnce = new Set<string>();
  override async call<T>(method: string, params?: unknown): Promise<T> {
    this.calls.push({ method, params });
    if (this.refuse.has(method)) throw new DaemonError(ErrorCode.INVALID_REQUEST, `unknown method "${method}"`);
    if (this.timeoutOnce.delete(method)) throw new DaemonError(ErrorCode.TIMEOUT, "The engine did not answer in time.");
    const gate = this.hold.get(method);
    if (gate) await gate;
    const replyGate = this.holdReply.get(method);
    const result = await super.call<T>(method, params);
    if (replyGate) await replyGate;
    return result;
  }
  count(method: string) {
    return this.calls.filter((c) => c.method === method).length;
  }
}

let stores: AppStore[] = [];
async function setup(opts: { refuse?: string[]; latency?: MockLatency } = {}) {
  const daemon = new MockDaemon();
  const t = new SpyTransport(daemon, opts.latency);
  for (const m of opts.refuse ?? []) t.refuse.add(m);
  const s = new AppStore(t);
  stores.push(s);
  s.connect();
  await until(() => s.getState().conn === "up" && !!s.getState().config && !!s.getState().status);
  await until(() => s.getState().caps.presets !== null && s.getState().caps.devices !== null);
  return { s, t, daemon };
}

afterEach(() => {
  for (const s of stores) s.disconnect();
  stores = [];
  // Remembered settings (last preset, rate targets, limiter mode) live in
  // memory when localStorage is unavailable: start each test without them.
  clearStash();
});

describe("store", () => {

  it("save refuses an existing name without overwrite (BAD_STATE), like the daemon", async () => {
    const { t } = await setup();
    await expect(t.call("save_preset", { name: "Flat", overwrite: false })).rejects.toMatchObject({ code: ErrorCode.BAD_STATE });
    const info = await t.call<{ name: string; bands: number }>("save_preset", { name: "Flat", overwrite: true });
    expect(info).toMatchObject({ name: "Flat", bands: 7 });
  });

  it("sends volume and A/B changes while an upsampler edit is pending", async () => {
    const { s, t, daemon } = await setup();
    await s.setAbSource("flat");

    let release!: () => void;
    t.hold.set("set_upsampler", new Promise<void>((r) => (release = r)));
    const first = s.setUpsampler({ target: { ratio: 2 } });
    await until(() => t.count("set_upsampler") === 1);
    const second = s.setUpsampler({ target: { ratio: 4 } });

    const level = { volume_db: -31, balance_db: -4, muted: true };
    try {
      expect(s.setVolume(level)).toBe(true);
      await until(() => daemon.volume.volume_db === level.volume_db);
      await s.abSelect("b");
      expect(t.count("set_volume_guarded")).toBe(1);
      expect(t.count("ab_select")).toBe(1);
      expect(s.getState().status?.ab?.current).toBe("b");
      expect(t.count("set_upsampler")).toBe(1);
      expect(s.getState().upsBuilding).not.toBeNull();
    } finally {
      t.hold.delete("set_upsampler");
      release();
    }

    expect(await Promise.all([first, second])).toEqual([true, true]);
    await s.whenIdle();
    expect(t.count("set_upsampler")).toBe(2);
    expect(s.upsampler()?.target).toEqual({ ratio: 4 });
    expect(s.volume()).toMatchObject(level);
    expect(s.getState().config?.volume).toMatchObject(level);
    expect(s.getState().status?.ab?.current).toBe("b");
  });

  it("a set_volume dispatched before a restart and delivered after it is refused", async () => {
    const { s, t, daemon } = await setup();
    const view = s.volumeView()!;
    const gesture = s.beginVolumeGesture(view)!;
    const status = s.getState().status!;
    let release!: () => void;
    t.hold.set("set_volume_guarded", new Promise<void>((r) => (release = r)));
    s.setVolume({ volume_db: 0, balance_db: -2, muted: false }, "drag", gesture);
    await until(() => t.count("set_volume_guarded") > 0);
    daemon.volume = { ...daemon.volume, volume_db: -30, muted: true };
    if (daemon.config.volume) daemon.config.volume = { ...daemon.config.volume, volume_db: -30, muted: true };
    daemon.restartEngine();
    await until(() => s.getState().conn === "down");
    await until(() => s.getState().conn === "up" && s.volume()?.volume_db === -30);
    expect(s.beginVolumeGesture(view)).toBeNull();
    expect(s.setVolume({ volume_db: 0 }, "commit", gesture)).toBe(false);
    s.applyStatus(status, view.epoch);
    expect(s.volume()?.volume_db).toBe(-30);
    // The old request now reaches the replacement daemon.
    t.hold.delete("set_volume_guarded");
    release();
    await s.whenIdle();
    expect(t.count("set_volume_guarded")).toBe(1);
    expect(daemon.volume).toMatchObject({ volume_db: -30, balance_db: 0, muted: true });
    expect(daemon.config.volume).toMatchObject({ volume_db: -30, balance_db: 0, muted: true });
    expect(s.volume()).toMatchObject({ volume_db: -30, muted: true });
  });

  it("rejects an older volume revision in both status reads and writes", async () => {
    const { s, t, daemon } = await setup();
    const view = s.volumeView()!;
    const status = s.getState().status!;
    const nextDb = view.level.volume_db - 1;
    s.setVolume({ volume_db: nextDb });
    await s.whenIdle();
    const volume = s.getState().status!.volume;
    expect(volume?.volume_db).toBe(nextDb);

    s.applyStatus(status, view.epoch);
    expect(s.getState().status?.volume).toEqual(volume);

    s.setVolume({ volume_db: nextDb - 1 }, "commit", s.beginVolumeGesture(view));
    await s.whenIdle();
    await until(() => s.getState().volumeFresh);
    expect(t.count("set_volume_guarded")).toBe(2);
    expect(daemon.volume.volume_db).toBe(nextDb);
    expect(s.volume()?.volume_db).toBe(nextDb);
  });

  it("a secondary tray store writes volume without touching the main store's draft or subscriptions", async () => {
    const { s: main, daemon } = await setup();
    const t = new SpyTransport(daemon);
    const spectrum = vi.spyOn(t, "setSpectrumEnabled");
    const overlays = vi.spyOn(t, "listOverlays");
    const tray = new AppStore(t, { secondary: true });
    stores.push(tray);
    tray.connect();
    await until(() => tray.getState().volumeFresh);

    const startDb = main.volume()!.volume_db;
    main.setVolume({ volume_db: startDb - 1 }, "drag");
    expect(tray.volume()?.volume_db).toBe(startDb);
    await main.whenIdle();
    await until(() => tray.volume()?.volume_db === startDb - 1);

    tray.volumeKey("down", 1);
    await tray.whenIdle();
    expect(daemon.volume.volume_db).toBe(startDb - 2);
    expect(main.volume()?.volume_db).toBe(startDb - 1);
    expect(t.count("list_presets")).toBe(0);
    expect(t.count("list_devices")).toBe(0);
    expect(overlays).not.toHaveBeenCalled();
    expect(spectrum).not.toHaveBeenCalled();
  });

  it("every app volume write is a compare-and-set on the status it came from", async () => {
    const { s, t } = await setup();
    const v0 = s.getState().status!.volume!;
    s.setVolume({ volume_db: -13 }, "drag");
    s.setVolume({ volume_db: -14 });
    await s.whenIdle();
    const sends = t.calls.filter((c) => c.method === "set_volume_guarded").map((c) => c.params as Record<string, unknown>);
    expect(sends.length).toBeGreaterThan(0);
    for (const p of sends) {
      expect(p.if_instance).toBe(v0.instance);
      expect(typeof p.if_revision).toBe("number");
    }
    // The first step from the status's revision, the next from its echo.
    expect(sends[0].if_revision).toBe(v0.revision);
    if (sends.length > 1) expect(sends[1].if_revision).toBeGreaterThan(v0.revision!);
  });

  it("a daemon without instance and revision gets no volume writes", async () => {
    const daemon = new MockDaemon();
    daemon.legacyVolume = true;
    const t = new SpyTransport(daemon);
    const s = new AppStore(t);
    stores.push(s);
    s.connect();
    await until(() => s.getState().conn === "up" && !!s.getState().status?.volume);
    expect(s.volume()).toBeNull();
    s.setVolume({ volume_db: -20 });
    s.setVolume({ muted: true });
    await sleep(100);
    expect(t.count("set_volume_guarded")).toBe(0);
    // And it does not keep re-reading the status for a revision.
    const reads = t.count("status");
    await sleep(300);
    expect(t.count("status")).toBeLessThanOrEqual(reads + 1);
  });

  it("floors auto-preamp cleanly so peak EQ response never exceeds 0 dB", async () => {
    const { s } = await setup();
    s.setManualPreamp(0);
    await s.whenIdle();
    const eqBoosted = s.eq()!;
    expect(profilePeakGainDb(eqBoosted, s.graphRate())).toBeGreaterThan(1);

    s.setAutoPreamp(true);
    await s.whenIdle();
    const eqFixed = s.eq()!;
    expect(profilePeakGainDb(eqFixed, s.graphRate())).toBeLessThanOrEqual(0);
  });

  it("drains EQ drag edits as one undo step and settles the draft on release", async () => {
    const { s, t, daemon } = await setup();
    const before = s.eq()!.bands.slice(0, 2).map((band) => band.gain_db);
    const next = before.map((gain) => gain + 1);
    const firstCall = t.calls.length;
    s.beginEqDrag();
    s.updateBand(0, { gain_db: next[0] }, "drag");
    s.updateBand(1, { gain_db: next[1] }, "drag");
    await s.whenIdle();
    expect(t.calls.slice(firstCall).map(({ method }) => method)).toEqual(["get_config", "set_eq"]);
    expect(daemon.config.chain.eq?.bands.slice(0, 2).map((band) => band.gain_db)).toEqual(next);
    expect(s.getState().eqDraft).not.toBeNull();

    s.endEqDrag();
    await s.whenIdle();
    expect(s.getState().eqDraft).toBeNull();
    s.undo();
    await s.whenIdle();
    expect(s.eq()?.bands.slice(0, 2).map((band) => band.gain_db)).toEqual(before);
    expect(s.getState().canUndo).toBe(false);
    expect(s.getState().canRedo).toBe(true);

    s.afterPresetLoad();
    expect(s.getState().canRedo).toBe(false);
  });

});
