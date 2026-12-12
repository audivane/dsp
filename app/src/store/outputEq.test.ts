// Multi-device output on the desktop: a follower added muted (and its first
// "Turn on", against current and older engines), and the EQ page's target
// (a follower's own EQ, bound to its output ID, guarded by a revision),
// against the mock daemon.

import { afterEach, describe, expect, it } from "vitest";
import { MockDaemon, MockTransport } from "../api/mock/mock";
import { DaemonError, ErrorCode } from "../api/transport";
import type { Call } from "../api/generated/Call";
import type { EqProfile, FollowerConfig } from "../api/types";
import { followerKey, followerLimitKey, followerRows } from "../lib/device/followers";
import { AppStore, clearStash } from "./store";

const until = async (pred: () => boolean, ms = 3000) => {
  const t = Date.now();
  while (!pred()) {
    if (Date.now() - t > ms) throw new Error("timed out");
    await new Promise((r) => setTimeout(r, 5));
  }
};

class SpyTransport extends MockTransport {
  calls: { method: string; params: unknown }[] = [];
  refuse = new Set<string>();
  /** The next call of each of these methods is refused (BAD_STATE). */
  failOnce = new Set<string>();
  /** Calls of these methods wait for the promise before they are delivered. */
  hold = new Map<string, Promise<void>>();
  override async call<T>(method: string, params?: unknown): Promise<T> {
    this.calls.push({ method, params });
    if (this.refuse.has(method)) throw new DaemonError(ErrorCode.INVALID_REQUEST, `unknown method "${method}"`);
    if (this.failOnce.delete(method)) throw new DaemonError(ErrorCode.BAD_STATE, "the device is busy");
    const gate = this.hold.get(method);
    if (gate) await gate;
    return super.call<T>(method, params);
  }
  of(method: string) {
    return this.calls.filter((c) => c.method === method).map((c) => c.params as Record<string, unknown>);
  }
}

const USB = "hw:CARD=USB,DEV=0";
const PCH = "hw:CARD=PCH,DEV=0";

let stores: AppStore[] = [];
async function setup(opts: { followers?: string[]; legacyFollowers?: boolean; daemon?: MockDaemon } = {}) {
  const daemon = opts.daemon ?? new MockDaemon({ followers: opts.followers, legacyFollowers: opts.legacyFollowers });
  const t = new SpyTransport(daemon, { request: 1, reply: 0, event: 0 });
  const s = new AppStore(t);
  stores.push(s);
  s.connect();
  await until(() => s.getState().conn === "up" && !!s.getState().config && !!s.getState().status && s.getState().volumeFresh);
  if (!opts.legacyFollowers && (opts.followers?.length ?? 0) > 0) await until(() => s.getState().outputEq !== null);
  return { s, t, daemon };
}

const follower = (daemon: MockDaemon, device: string): FollowerConfig | undefined => daemon.config.outputs.followers.find((f) => f.device === device);
const idOf = (daemon: MockDaemon, device: string): string => follower(daemon, device)!.output_id ?? "";
const gains = (eq: EqProfile | null | undefined) => eq?.bands.map((b) => b.gain_db);
/** Another client: straight to the daemon, past this window's transport. */
const other = (daemon: MockDaemon, call: unknown) => daemon.handle(call as Call);
const ownEq = (daemon: MockDaemon, device: string) => follower(daemon, device)!.chain_patch!.eq as EqProfile;
const held = () => {
  let release!: () => void;
  const gate = new Promise<void>((r) => (release = r));
  return { gate, release: () => release() };
};

afterEach(() => {
  for (const s of stores) s.disconnect();
  stores = [];
  clearStash();
});

describe("adding a device", () => {
  it("adds it muted, following the main volume at the main level, and turns it on with one explicit action", async () => {
    const { s, t, daemon } = await setup();
    const main = daemon.volume.volume_db;
    s.addFollower(USB);
    await s.whenIdle();
    // `enabled: false` is explicit (an older engine would start it playing); nothing internal leaks.
    expect(t.of("set_follower")).toEqual([{ device: USB, enabled: false }]);
    expect(follower(daemon, USB)).toMatchObject({ enabled: false, follow_volume: true, volume_db: main, follow_ref_db: main });
    expect(follower(daemon, USB)!.output_id).toBeTruthy();
    expect(s.followerIsFresh(USB)).toBe(true);

    s.enableFollower(USB);
    await s.whenIdle();
    // Bound to the follower it was made for; the add itself carries no ID.
    expect(t.of("set_follower").at(-1)).toEqual({ device: USB, enabled: true, if_output_id: idOf(daemon, USB) });
    expect(follower(daemon, USB)).toMatchObject({ enabled: true, volume_db: main, follow_ref_db: main });
    expect(s.followerIsFresh(USB)).toBe(false);
  });

  it("captures the main level when the engine adds it, not when the button was pressed", async () => {
    const { s, t, daemon } = await setup();
    let release!: () => void;
    t.hold.set("set_follower", new Promise<void>((r) => (release = r)));
    s.addFollower(USB);
    await until(() => t.of("set_follower").length === 1);
    await t.call("set_volume", { volume_db: -30, balance_db: 0, muted: true });
    release();
    t.hold.delete("set_follower");
    await s.whenIdle();
    expect(follower(daemon, USB)).toMatchObject({ enabled: false, follow_volume: true, volume_db: -30, follow_ref_db: -30 });
  });

  it("on an older engine, a device louder than the main output asks first, through a refusal, a retry and a restart", async () => {
    const daemon = new MockDaemon({ legacyFollowers: true });
    const { s, t } = await setup({ daemon });
    s.addFollower(USB);
    await s.whenIdle();
    expect(t.of("set_follower")).toEqual([{ device: USB, enabled: false }]);
    // The old default (0 dB on its own volume), kept muted.
    expect(follower(daemon, USB)).toMatchObject({ enabled: false, volume_db: 0, follow_volume: false });
    expect(s.getState().outputEqCap).not.toBe(true);

    // Turn on asks instead of playing it at 0 dB.
    s.enableFollower(USB);
    await s.whenIdle();
    expect(t.of("set_follower").length).toBe(1);
    expect(s.getState().followerConfirm[USB]).toBeTruthy();

    // The engine refuses the choice: it stays muted and the next Turn on asks again.
    t.failOnce.add("set_follower");
    s.confirmFollowerOn(USB, "main");
    await s.whenIdle();
    expect(follower(daemon, USB)).toMatchObject({ enabled: false, volume_db: 0 });
    s.enableFollower(USB);
    await s.whenIdle();
    expect(t.of("set_follower").filter((p) => p.enabled === true && !("volume_db" in p))).toEqual([]);
    expect(s.getState().followerConfirm[USB]).toBeTruthy();

    // A new window (a restart of the app) knows nothing of the add, and still asks.
    s.disconnect();
    const again = await setup({ daemon });
    again.s.enableFollower(USB);
    await again.s.whenIdle();
    expect(again.t.of("set_follower")).toEqual([]);
    expect(again.s.getState().followerConfirm[USB]).toBeTruthy();

    const main = again.s.getState().status!.volume!.volume_db;
    again.s.confirmFollowerOn(USB, "main");
    await again.s.whenIdle();
    expect(again.t.of("set_follower")).toEqual([{ device: USB, enabled: true, follow_volume: true, volume_db: main }]);
    expect(follower(daemon, USB)).toMatchObject({ enabled: true, follow_volume: true, volume_db: main, follow_ref_db: main });
  });

  it("on an older engine, never raises a saved level, and does not play an independent device while the main output is muted", async () => {
    const { s, t, daemon } = await setup({ followers: ["USB", "PCH"], legacyFollowers: true });
    Object.assign(follower(daemon, USB)!, { volume_db: -30, enabled: false });
    Object.assign(follower(daemon, PCH)!, { volume_db: -5, enabled: false });
    await s.refreshConfig();
    // Quieter than the main output: it turns on at its own level.
    s.enableFollower(USB);
    await s.whenIdle();
    expect(t.of("set_follower").at(-1)).toEqual({ device: USB, enabled: true });
    expect(follower(daemon, USB)).toMatchObject({ enabled: true, volume_db: -30 });
    // Louder: an explicit choice keeps it.
    s.enableFollower(PCH);
    await s.whenIdle();
    s.confirmFollowerOn(PCH, "own");
    await s.whenIdle();
    expect(follower(daemon, PCH)).toMatchObject({ enabled: true, volume_db: -5, follow_volume: false });

    // The main output muted: an independent device asks, and only following is offered.
    await t.call("set_follower", { device: USB, enabled: false });
    await t.call("set_volume", { volume_db: -12, balance_db: 0, muted: true });
    await until(() => !!s.getState().status?.volume?.muted && s.getState().volumeFresh);
    await s.refreshConfig();
    const sent = t.of("set_follower").length;
    s.enableFollower(USB);
    await s.whenIdle();
    s.confirmFollowerOn(USB, "own");
    await s.whenIdle();
    expect(t.of("set_follower").length).toBe(sent);
    expect(s.getState().followerErrors[USB]).toMatch(/Unmute the main output first/);
    s.enableFollower(USB);
    await s.whenIdle();
    s.confirmFollowerOn(USB, "main");
    await s.whenIdle();
    // Following (the main mute reaches it) at no more than its saved level.
    expect(follower(daemon, USB)).toMatchObject({ enabled: true, follow_volume: true, volume_db: -30 });
  });

  it("a late edit of a removed or renamed device does not add it back", async () => {
    const { s, t, daemon } = await setup({ followers: ["USB", "PCH"] });
    follower(daemon, PCH)!.volume_db = -9;
    // Another client removes one and a replug renames the other; the cards
    // still on screen send edits under the old names.
    await t.call("set_follower", { device: USB, remove: true });
    const SPARE = "hw:CARD=USB48,DEV=0";
    await t.call("assign_devices", { assignments: [{ output: PCH, device: SPARE }] });
    await until(() => s.followers().length === 1 && s.followers()[0].device === SPARE);
    s.editFollower(USB, { trim_ms: 3 }, "drag");
    s.endFollowerDrag(USB);
    s.editFollower(PCH, { volume_db: 0 });
    await s.whenIdle();
    expect(daemon.config.outputs.followers.map((f) => f.device)).toEqual([SPARE]);
    expect(daemon.config.outputs.followers[0].volume_db).toBe(-9);
    expect(t.of("set_follower").filter((p) => !p.remove)).toEqual([]);
    expect(s.getState().followerDrafts).toEqual({});
  });
});

describe("a device's own EQ", () => {
  it("opens on the device, inherits read-only, and an own copy stays apart from the main EQ", async () => {
    const { s, t, daemon } = await setup({ followers: ["USB"] });
    const id = idOf(daemon, USB);
    const mainBefore = structuredClone(daemon.config.chain.eq);
    s.openOutputEq(id);
    expect(s.getState().eqTarget).toBe(id);
    expect(s.getState().view).toBe("eq");
    await until(() => s.outputEqEntry(id)?.mode === "inherit");
    expect(gains(s.eq())).toEqual(gains(mainBefore));
    expect(s.eqEditable()).toBe(false);

    // Inherited: edits go nowhere, the main EQ included.
    s.updateBand(0, { gain_db: 5 });
    s.beginEqDrag();
    s.updateBand(0, { gain_db: 6 }, "drag");
    s.endEqDrag();
    s.undo();
    await s.whenIdle();
    expect(t.of("set_eq")).toEqual([]);
    expect(t.of("set_output_eq")).toEqual([]);

    s.setOutputEqMode(id, "own");
    await s.whenIdle();
    expect(t.of("set_output_eq")[0]).toMatchObject({ output_id: id, mode: "own", profile: { bands: mainBefore!.bands } });
    expect(s.outputEqEntry(id)?.mode).toBe("own");

    s.updateBand(0, { gain_db: 4.5 });
    await s.whenIdle();
    expect(follower(daemon, USB)!.replace_eq).toBe(true);
    expect((follower(daemon, USB)!.chain_patch!.eq as EqProfile).bands[0].gain_db).toBe(4.5);
    expect(daemon.config.chain.eq).toEqual(mainBefore);
    expect(t.of("set_eq")).toEqual([]);

    // A main EQ change leaves the copy alone, even though it started identical.
    s.setEqTarget(null);
    s.updateBand(1, { gain_db: -9 });
    await s.whenIdle();
    expect(daemon.config.chain.eq!.bands[1].gain_db).toBe(-9);
    await s.refreshOutputEq();
    expect(s.outputEqEntry(id)!.profile!.bands[1].gain_db).toBe(mainBefore!.bands[1].gain_db);
  });

  it("returning to the main EQ keeps the device's other own settings (a calibration filter)", async () => {
    const { s, daemon } = await setup({ followers: ["USB"] });
    const id = idOf(daemon, USB);
    const conv = [{ name: "Room", enabled: true, ir_path: "/irs/sub.wav", gain_db: -3, calibration: true }];
    follower(daemon, USB)!.chain_patch = { convolution: conv };
    s.openOutputEq(id);
    await until(() => s.outputEqEntry(id) !== null);
    s.setOutputEqMode(id, "own");
    await s.whenIdle();
    expect(Object.keys(follower(daemon, USB)!.chain_patch!).sort()).toEqual(["convolution", "eq"]);
    s.setOutputEqMode(id, "inherit");
    await s.whenIdle();
    expect(follower(daemon, USB)!.chain_patch).toEqual({ convolution: conv });
    expect(follower(daemon, USB)!.replace_eq).toBe(false);
  });

  it("shows a partial override as custom, read-only until it is made own or returned", async () => {
    const { s, t, daemon } = await setup({ followers: ["USB"] });
    const id = idOf(daemon, USB);
    follower(daemon, USB)!.chain_patch = { eq: { preamp_db: -6 } };
    s.openOutputEq(id);
    await until(() => s.outputEqEntry(id)?.mode === "custom");
    expect(s.eq()!.preamp_db).toBe(-6);
    expect(s.eqEditable()).toBe(false);
    s.setManualPreamp(-2);
    s.importApoToEq("Filter 1: ON PK Fc 100 Hz Gain 3 dB Q 1", "x.txt");
    await s.whenIdle();
    expect(t.of("set_output_eq")).toEqual([]);
    expect(t.of("set_eq")).toEqual([]);
  });

  it("a stale revision is refused and shown, with no retry", async () => {
    const { s, t, daemon } = await setup({ followers: ["USB"] });
    const id = idOf(daemon, USB);
    s.openOutputEq(id);
    await until(() => s.outputEqEntry(id) !== null);
    s.setOutputEqMode(id, "own");
    await s.whenIdle();
    const sent = t.of("set_output_eq").length;
    // Another client changes the config; this window's read of it is held back.
    let release!: () => void;
    t.hold.set("get_output_eq", new Promise<void>((r) => (release = r)));
    await t.call("set_keep_dac_awake", { enabled: true });
    s.beginEqDrag();
    s.updateBand(0, { gain_db: 2 }, "drag");
    s.outputEqGesture(id).throttle.flush();
    await until(() => !!s.getState().outputEqErrors[id]);
    s.updateBand(0, { gain_db: 3 }, "drag");
    s.endEqDrag();
    t.hold.delete("get_output_eq");
    release();
    await s.whenIdle();
    await until(() => !s.outputEqRefresh);
    expect(t.of("set_output_eq").length).toBe(sent + 1);
    expect(s.getState().outputEqErrors[id]).toMatch(/changed elsewhere/);
    expect(s.getState().outputEqDrafts).toEqual({});
    expect((follower(daemon, USB)!.chain_patch!.eq as EqProfile).bands[0].gain_db).not.toBe(3);
  });

  it("a device removed mid-drag is not recreated and the drag never reaches the main EQ", async () => {
    const { s, t, daemon } = await setup({ followers: ["USB"] });
    const id = idOf(daemon, USB);
    const mainBefore = structuredClone(daemon.config.chain.eq);
    s.openOutputEq(id);
    await until(() => s.outputEqEntry(id) !== null);
    s.setOutputEqMode(id, "own");
    await s.whenIdle();
    s.beginEqDrag();
    s.updateBand(0, { gain_db: 1 }, "drag");
    await t.call("set_follower", { device: USB, remove: true });
    await until(() => s.outputEqEntry(id) === null && s.getState().outputEq !== null);
    s.updateBand(0, { gain_db: 2 }, "drag");
    s.endEqDrag();
    await s.whenIdle();
    expect(daemon.config.outputs.followers).toEqual([]);
    expect(daemon.config.chain.eq).toEqual(mainBefore);
    expect(t.of("set_eq")).toEqual([]);
    expect(s.getState().eqTarget).toBe(id);
    expect(s.eqEditable()).toBe(false);
  });

  it("a drag stays on the target it began on when the target changes", async () => {
    const { s, t, daemon } = await setup({ followers: ["USB"] });
    const id = idOf(daemon, USB);
    const mainBefore = structuredClone(daemon.config.chain.eq);
    s.openOutputEq(id);
    await until(() => s.outputEqEntry(id) !== null);
    s.setOutputEqMode(id, "own");
    await s.whenIdle();
    s.beginEqDrag();
    s.updateBand(0, { gain_db: 1.5 }, "drag");
    s.setEqTarget(null);
    s.updateBand(0, { gain_db: 2.5 }, "drag");
    s.editEq((eq) => eq && { ...eq, preamp_db: -20 }, "commit", false);
    s.endEqDrag();
    await s.whenIdle();
    expect(daemon.config.chain.eq).toEqual(mainBefore);
    expect(t.of("set_eq")).toEqual([]);
    expect((follower(daemon, USB)!.chain_patch!.eq as EqProfile).bands[0].gain_db).toBe(1.5);
  });

  it("keeps undo per target and main-only controls on the main output", async () => {
    const { s, daemon } = await setup({ followers: ["USB"] });
    const id = idOf(daemon, USB);
    s.updateBand(0, { gain_db: -1 });
    await s.whenIdle();
    s.openOutputEq(id);
    await until(() => s.outputEqEntry(id) !== null);
    expect(s.getState().canUndo).toBe(false);
    s.setOutputEqMode(id, "own");
    await s.whenIdle();
    const own0 = s.eq()!.bands[0].gain_db;
    s.updateBand(0, { gain_db: 7 });
    await s.whenIdle();
    expect(s.getState().canUndo).toBe(true);
    s.undo();
    await s.whenIdle();
    expect((follower(daemon, USB)!.chain_patch!.eq as EqProfile).bands[0].gain_db).toBe(own0);
    expect(daemon.config.chain.eq!.bands[0].gain_db).toBe(-1);

    // The sidebar's EQ power is the main output's, whatever the page shows.
    s.setEqEnabled(false);
    await s.whenIdle();
    expect(daemon.config.chain.eq).toBeNull();
    expect(follower(daemon, USB)!.chain_patch!.eq).not.toBeNull();
    s.setEqEnabled(true);
    await s.whenIdle();

    // Each target has its own history.
    s.setEqTarget(null);
    expect(s.getState().canUndo).toBe(true);
    s.setEqTarget(id);
    expect(s.getState().canUndo).toBe(false);
    expect(s.getState().canRedo).toBe(true);
  });

  it("edits follow the device's ID, so two renamed DACs cannot swap edits", async () => {
    const { s, daemon } = await setup({ followers: ["USB", "PCH"] });
    const usb = idOf(daemon, USB);
    const pch = idOf(daemon, PCH);
    s.openOutputEq(usb);
    await until(() => s.outputEqEntry(usb) !== null);
    s.setOutputEqMode(usb, "own");
    await s.whenIdle();
    // A replug swaps their ALSA names.
    const SPARE = "hw:CARD=USB48,DEV=0";
    await s.call("assign_devices", { assignments: [{ output: USB, device: SPARE }] });
    await s.call("assign_devices", { assignments: [{ output: PCH, device: USB }] });
    await s.call("assign_devices", { assignments: [{ output: SPARE, device: PCH }] });
    await s.whenIdle();
    await until(() => s.outputEqEntry(usb)?.device === PCH);
    s.updateBand(0, { gain_db: 8 });
    await s.whenIdle();
    const usbNow = daemon.config.outputs.followers.find((f) => f.output_id === usb)!;
    const pchNow = daemon.config.outputs.followers.find((f) => f.output_id === pch)!;
    expect(usbNow.device).toBe(PCH);
    expect((usbNow.chain_patch!.eq as EqProfile).bands[0].gain_db).toBe(8);
    expect(pchNow.chain_patch).toBeUndefined();
  });

  it("reads the state again after an engine restart and keeps the target by ID", async () => {
    const { s, daemon } = await setup({ followers: ["USB"] });
    const id = idOf(daemon, USB);
    s.openOutputEq(id);
    await until(() => s.outputEqEntry(id) !== null);
    s.setOutputEqMode(id, "own");
    await s.whenIdle();
    const before = s.getState().outputEq!.revision;
    daemon.restartEngine();
    await until(() => s.getState().conn !== "up");
    await until(() => s.getState().conn === "up" && s.getState().outputEq !== null && s.getState().outputEq!.revision !== before);
    expect(s.getState().eqTarget).toBe(id);
    s.updateBand(0, { gain_db: -3 });
    await s.whenIdle();
    expect((follower(daemon, USB)!.chain_patch!.eq as EqProfile).bands[0].gain_db).toBe(-3);
    expect(s.getState().outputEqErrors).toEqual({});
  });

  it("an engine without per-device EQ offers no target", async () => {
    const { s, t } = await setup({ followers: ["USB"], legacyFollowers: true });
    await s.refreshOutputEq();
    expect(s.getState().outputEqCap).toBe(false);
    expect(s.outputEqKnown()).toBe(false);
    expect(t.of("get_output_eq").length).toBeLessThanOrEqual(1);
  });
});

describe("edits bound to a follower's ID", () => {
  it("an edit in flight when another client removes the device is refused, not replayed, and adds nothing", async () => {
    const { s, t, daemon } = await setup({ followers: ["USB"] });
    const id = idOf(daemon, USB);
    const h = held();
    t.hold.set("set_follower", h.gate);
    s.editFollower(USB, { trim_ms: 3 }, "commit", id);
    await until(() => t.of("set_follower").length === 1);
    s.removeFollower(USB, id);
    other(daemon, { method: "set_follower", params: { device: USB, remove: true } });
    t.hold.delete("set_follower");
    h.release();
    await s.whenIdle();
    expect(daemon.config.outputs.followers).toEqual([]);
    const sent = t.of("set_follower");
    expect(sent[0]).toEqual({ device: USB, trim_ms: 3, if_output_id: id });
    // The queued removal of the same ID is dropped once the ID is known gone; nothing is resent.
    expect(sent.filter((p) => p.trim_ms === 3).length).toBe(1);
    expect(sent.every((p) => p.if_output_id === id)).toBe(true);
    expect(s.getState().followerDrafts).toEqual({});
  });

  it("an edit for a device that was removed and added again never lands on the new one, and the new one's edits are not merged with it", async () => {
    const { s, t, daemon } = await setup({ followers: ["USB"] });
    const old = idOf(daemon, USB);
    const h = held();
    t.hold.set("set_follower", h.gate);
    s.editFollower(USB, { trim_ms: 3 }, "commit", old);
    await until(() => t.of("set_follower").length === 1);
    // Queued behind it, still for the old follower.
    s.editFollower(USB, { trim_ms: 4 }, "commit", old);
    other(daemon, { method: "set_follower", params: { device: USB, remove: true } });
    other(daemon, { method: "set_follower", params: { device: USB } });
    const fresh = idOf(daemon, USB);
    expect(fresh).not.toBe(old);
    await until(() => s.followers()[0]?.output_id === fresh);
    // The card now shows the new follower: its edit is its own job.
    s.editFollower(USB, { volume_db: -20 }, "commit", fresh);
    t.hold.delete("set_follower");
    h.release();
    await s.whenIdle();
    expect(follower(daemon, USB)).toMatchObject({ output_id: fresh, trim_ms: 0, volume_db: -20, enabled: false });
    const sent = t.of("set_follower");
    expect(sent.filter((p) => p.if_output_id === old)).toEqual([{ device: USB, trim_ms: 3, if_output_id: old }]);
    expect(sent.filter((p) => p.if_output_id === fresh)).toEqual([{ device: USB, volume_db: -20, if_output_id: fresh }]);
  });

  it("a card left from a replaced follower turns nothing on", async () => {
    const { s, t, daemon } = await setup({ followers: ["USB"] });
    const old = idOf(daemon, USB);
    other(daemon, { method: "set_follower", params: { device: USB, remove: true } });
    other(daemon, { method: "set_follower", params: { device: USB } });
    await until(() => s.followers()[0]?.output_id !== old && !!s.followers()[0]);
    s.enableFollower(USB, old);
    s.editFollower(USB, { enabled: true }, "commit", old);
    await s.whenIdle();
    expect(follower(daemon, USB)!.enabled).toBe(false);
    expect(t.of("set_follower").filter((p) => p.enabled === true)).toEqual([]);
  });
});

async function ownSetup() {
  const env = await setup({ followers: ["USB"] });
  const id = idOf(env.daemon, USB);
  env.s.openOutputEq(id);
  await until(() => env.s.outputEqEntry(id) !== null);
  env.s.setOutputEqMode(id, "own");
  await env.s.whenIdle();
  return { ...env, id };
}

describe("a device's own EQ against changes elsewhere", () => {

  it("a multi-write drag builds each write on the last accepted one and undoes as one step", async () => {
    const { s, t, daemon, id } = await ownSetup();
    const before = ownEq(daemon, USB).bands[1].gain_db;
    const writes = t.of("set_output_eq").length;
    s.beginEqDrag();
    for (const g of [1, 2, 3]) {
      s.updateBand(1, { gain_db: g }, "drag");
      s.outputEqGesture(id).throttle.flush();
      await until(() => t.of("set_output_eq").length === writes + g && !s.queue.waiting(`output-eq:${id}`));
      await s.queue.drained();
    }
    s.endEqDrag();
    await s.whenIdle();
    expect(t.of("set_output_eq").length).toBe(writes + 3);
    expect(ownEq(daemon, USB).bands[1].gain_db).toBe(3);
    expect(s.getState().outputEqErrors).toEqual({});
    expect(s.getState().outputEqDrafts).toEqual({});
    s.undo();
    await s.whenIdle();
    expect(ownEq(daemon, USB).bands[1].gain_db).toBe(before);
  });

  it("a band deleted elsewhere during a drag, with a read before the next write, refuses the write instead of moving another band", async () => {
    const { s, t, daemon, id } = await ownSetup();
    s.beginEqDrag();
    s.updateBand(1, { gain_db: 1 }, "drag");
    s.outputEqGesture(id).throttle.flush();
    await s.queue.drained();
    // Another client deletes band 0; this window reads the new state before its next write.
    const theirs = structuredClone(ownEq(daemon, USB));
    theirs.bands.splice(0, 1);
    other(daemon, { method: "set_output_eq", params: { output_id: id, revision: daemon.outputEqState().revision, mode: "own", profile: theirs } });
    await s.refreshOutputEq();
    const writes = t.of("set_output_eq").length;
    s.updateBand(1, { gain_db: 5 }, "drag");
    s.outputEqGesture(id).throttle.flush();
    await until(() => !!s.getState().outputEqErrors[id]);
    s.updateBand(1, { gain_db: 6 }, "drag");
    s.endEqDrag();
    await s.whenIdle();
    await until(() => !s.outputEqRefresh);
    expect(t.of("set_output_eq").length).toBe(writes + 1);
    expect(ownEq(daemon, USB).bands.map((b) => b.gain_db)).toEqual(theirs.bands.map((b) => b.gain_db));
    expect(s.getState().outputEqDrafts).toEqual({});
    // Its undo steps were for a state that is gone.
    expect(s.getState().canUndo).toBe(false);
    s.undo();
    await s.whenIdle();
    expect(t.of("set_output_eq").length).toBe(writes + 1);
  });

  it("a mode change waiting in the queue keeps the revision it was chosen on", async () => {
    const { s, t, daemon } = await setup({ followers: ["USB"] });
    const id = idOf(daemon, USB);
    s.openOutputEq(id);
    await until(() => s.outputEqEntry(id)?.mode === "inherit");
    const h = held();
    t.hold.set("set_follower", h.gate);
    s.editFollower(USB, { trim_ms: 1 }, "commit", id);
    await until(() => t.of("set_follower").length === 1);
    s.setOutputEqMode(id, "own");
    // The main EQ changes elsewhere, and this window reads it, before the mode change goes out.
    const main = structuredClone(daemon.config.chain.eq!);
    main.bands[0].gain_db = -11;
    other(daemon, { method: "set_eq", params: main });
    await s.refreshOutputEq();
    t.hold.delete("set_follower");
    h.release();
    await s.whenIdle();
    await until(() => !s.outputEqRefresh);
    expect(t.of("set_output_eq").length).toBe(1);
    expect(follower(daemon, USB)!.chain_patch?.eq).toBeUndefined();
    expect(s.getState().outputEqErrors[id]).toMatch(/changed elsewhere/);
  });

  it("undo history ends at a change made elsewhere and at a reconnect", async () => {
    const { s, t, daemon, id } = await ownSetup();
    s.updateBand(0, { gain_db: 2 });
    await s.whenIdle();
    expect(s.getState().canUndo).toBe(true);
    const theirs = structuredClone(ownEq(daemon, USB));
    theirs.bands[0].gain_db = -4;
    other(daemon, { method: "set_output_eq", params: { output_id: id, revision: daemon.outputEqState().revision, mode: "own", profile: theirs } });
    await s.refreshOutputEq();
    expect(s.getState().canUndo).toBe(false);
    const writes = t.of("set_output_eq").length;
    s.undo();
    await s.whenIdle();
    expect(t.of("set_output_eq").length).toBe(writes);
    expect(ownEq(daemon, USB).bands[0].gain_db).toBe(-4);

    s.updateBand(0, { gain_db: 3 });
    await s.whenIdle();
    expect(s.getState().canUndo).toBe(true);
    daemon.restartEngine();
    await until(() => s.getState().conn !== "up");
    await until(() => s.getState().conn === "up" && s.getState().outputEq !== null);
    expect(s.getState().canUndo).toBe(false);
    expect(ownEq(daemon, USB).bands[0].gain_db).toBe(3);
  });
});

describe("a renamed follower", () => {
  it("drops an edit queued under its old name but keeps taking edits under the new one", async () => {
    const { s, t, daemon } = await setup({ followers: ["USB"] });
    const id = idOf(daemon, USB);
    const SPARE = "hw:CARD=USB48,DEV=0";
    const h = held();
    t.hold.set("set_follower", h.gate);
    s.editFollower(USB, { trim_ms: 2 }, "commit", id);
    await until(() => t.of("set_follower").length === 1);
    other(daemon, { method: "assign_devices", params: { assignments: [{ output: USB, device: SPARE }] } });
    await until(() => s.followers()[0]?.device === SPARE);
    t.hold.delete("set_follower");
    h.release();
    await s.whenIdle();
    expect(follower(daemon, SPARE)).toMatchObject({ output_id: id, trim_ms: 0 });
    s.editFollower(SPARE, { trim_ms: 4 }, "commit", id);
    await s.whenIdle();
    expect(follower(daemon, SPARE)).toMatchObject({ output_id: id, trim_ms: 4 });
    expect(t.of("set_follower").at(-1)).toEqual({ device: SPARE, trim_ms: 4, if_output_id: id });
  });
});

describe("gestures against changes elsewhere", () => {
  it("a drag is bound at pointer-down: a band deleted elsewhere before the first move refuses the move", async () => {
    const { s, t, daemon, id } = await ownSetup();
    const shown = s.eq()!.bands.length;
    s.beginEqDrag();
    const theirs = structuredClone(ownEq(daemon, USB));
    theirs.bands.splice(0, 1);
    other(daemon, { method: "set_output_eq", params: { output_id: id, revision: daemon.outputEqState().revision, mode: "own", profile: theirs } });
    await s.refreshOutputEq();
    // The page keeps showing what the held handle belongs to.
    expect(s.eq()!.bands.length).toBe(shown);
    const writes = t.of("set_output_eq").length;
    s.updateBand(1, { gain_db: 5 }, "drag");
    s.outputEqGesture(id).throttle.flush();
    await until(() => !!s.getState().outputEqErrors[id]);
    s.endEqDrag();
    await s.whenIdle();
    await until(() => !s.outputEqRefresh);
    expect(t.of("set_output_eq").length).toBe(writes + 1);
    expect(gains(ownEq(daemon, USB))).toEqual(gains(theirs));
    expect(s.getState().canUndo).toBe(false);
  });

  it("a change elsewhere after a drag's accepted write ends its undo when the drag is released without another move", async () => {
    const { s, t, daemon, id } = await ownSetup();
    s.beginEqDrag();
    s.updateBand(1, { gain_db: 2 }, "drag");
    s.outputEqGesture(id).throttle.flush();
    await until(() => ownEq(daemon, USB).bands[1].gain_db === 2);
    await s.queue.drained();
    const theirs = structuredClone(ownEq(daemon, USB));
    theirs.bands.splice(0, 1);
    other(daemon, { method: "set_output_eq", params: { output_id: id, revision: daemon.outputEqState().revision, mode: "own", profile: theirs } });
    s.endEqDrag();
    await s.whenIdle();
    await until(() => !s.outputEqRefresh);
    expect(s.getState().canUndo).toBe(false);
    const writes = t.of("set_output_eq").length;
    s.undo();
    await s.whenIdle();
    expect(t.of("set_output_eq").length).toBe(writes);
    expect(gains(ownEq(daemon, USB))).toEqual(gains(theirs));
  });

  it("on an older engine, turn on waits for the device's queued, failed or dragged volume change and decides on what the engine holds", async () => {
    const { s, t, daemon } = await setup({ followers: ["USB"], legacyFollowers: true });
    await t.call("set_volume", { volume_db: -40, balance_db: 0, muted: false });
    Object.assign(follower(daemon, USB)!, { volume_db: -50, enabled: false });
    await s.refreshConfig();
    const turnedOn = () => t.of("set_follower").filter((p) => p.enabled === true);

    // Raised to 0 dB, in flight when Turn on is pressed: it asks instead of playing at 0 dB.
    const h = held();
    t.hold.set("set_follower", h.gate);
    s.editFollower(USB, { volume_db: 0 });
    await until(() => t.of("set_follower").length === 1);
    s.enableFollower(USB);
    t.hold.delete("set_follower");
    h.release();
    await s.whenIdle();
    expect(s.getState().followerConfirm[USB]).toMatchObject({ volume_db: 0, main_db: -40 });

    // Changed elsewhere after the question: the answer is not applied, the question is asked again.
    await t.call("set_follower", { device: USB, volume_db: -10 });
    s.confirmFollowerOn(USB, "own");
    await s.whenIdle();
    expect(s.getState().followerConfirm[USB]).toMatchObject({ volume_db: -10 });
    s.confirmFollowerOn(USB, "cancel");

    // A lowering the engine refused: still at -10 dB, so it asks again.
    t.failOnce.add("set_follower");
    s.editFollower(USB, { volume_db: -60 });
    s.enableFollower(USB);
    await s.whenIdle();
    expect(follower(daemon, USB)!.volume_db).toBe(-10);
    expect(s.getState().followerConfirm[USB]).toMatchObject({ volume_db: -10 });
    s.confirmFollowerOn(USB, "cancel");

    // Mid-drag: nothing is decided until it ends.
    s.editFollower(USB, { volume_db: -60 }, "drag");
    s.enableFollower(USB);
    await s.whenIdle();
    expect(s.getState().followerErrors[USB]).toMatch(/still being changed/);
    s.endFollowerDrag(USB);
    await s.whenIdle();
    expect(turnedOn()).toEqual([]);
    expect(follower(daemon, USB)).toMatchObject({ enabled: false, volume_db: -60 });
  });

  it("a slider held on a card whose device is replaced by a same-name follower changes nothing on the new one", async () => {
    const { s, t, daemon } = await setup({ followers: ["USB"] });
    const old = idOf(daemon, USB);
    const before = structuredClone(follower(daemon, USB)!);
    // Pointer down and a move on the old card's volume slider.
    s.editFollower(USB, { volume_db: -20 }, "drag", old);
    other(daemon, { method: "set_follower", params: { device: USB, remove: true } });
    other(daemon, { method: "set_follower", params: { device: USB } });
    const fresh = idOf(daemon, USB);
    await until(() => s.followers()[0]?.output_id === fresh);
    // Nothing of the old card's gesture shows on the new follower.
    expect(s.getState().followerDrafts).toEqual({});
    expect(s.followerBusy(USB)).toBe(false);
    // The old slider keeps moving, then its cleanup ends the gesture.
    s.editFollower(USB, { volume_db: -5 }, "drag", old);
    s.endFollowerDrag(USB);
    await s.whenIdle();
    expect(follower(daemon, USB)).toMatchObject({ output_id: fresh, volume_db: daemon.volume.volume_db, enabled: false });
    expect(t.of("set_follower").filter((p) => p.if_output_id === fresh)).toEqual([]);
    // The panel gives the new follower a new card.
    expect(followerKey({ ...before, output_id: old })).not.toBe(followerKey(follower(daemon, USB)!));
  });
});

describe("maximum extra outputs", () => {
  it("ends a held drag on remote parking and shows the saved level when the same ID returns", async () => {
    const { s, t, daemon } = await setup({ followers: ["USB", "PCH"] });
    const id = idOf(daemon, PCH);
    s.editFollower(PCH, { volume_db: -20 }, "drag", id);
    await s.whenIdle(); // The first write landed, but the pointer is still down.
    expect(s.getState().followerDrafts[PCH]).toEqual({ volume_db: -20 });
    s.editFollower(USB, { trim_ms: 2 }, "drag");
    s.setFollowerConfirm(PCH, { volume_db: -20, main_db: -30, follows: false, muted: false });
    other(daemon, { method: "set_max_followers", params: { max_followers: 1 } });
    expect(s.getState().followerConfirm[PCH]).toBeUndefined();
    expect(s.getState().followerDrafts).toEqual({ [USB]: { trim_ms: 2 } });
    expect(s.followerDragging.has(USB)).toBe(true);
    expect(s.followerDragging.has(PCH)).toBe(false);
    // Late slider callbacks from the unmounting card cannot restart the edit.
    s.editFollower(PCH, { volume_db: -8 }, "drag", id);
    s.endFollowerDrag(PCH);
    other(daemon, { method: "set_follower", params: { device: PCH, volume_db: -38 } });
    other(daemon, { method: "set_max_followers", params: { max_followers: 2 } });
    const row = () => followerRows(s.followers(), s.getState().status?.outputs.followers, s.getState().followerDrafts, 2)[1];
    expect(row()).toMatchObject({ level: -38, config: { enabled: false, output_id: id } });
    s.endFollowerDrag(USB);
    s.enableFollower(PCH, id);
    await s.whenIdle();
    expect(follower(daemon, USB)?.trim_ms).toBe(2);
    expect(follower(daemon, PCH)).toMatchObject({ volume_db: -38, enabled: true });
    expect(row().level).toBe(follower(daemon, PCH)!.volume_db);
    expect(t.of("set_follower").filter((p) => p.device === PCH)).toEqual([
      { device: PCH, if_output_id: id, volume_db: -20 },
      { device: PCH, if_output_id: id, enabled: true },
    ]);
  });

  it("discards queued and throttled edits across a park and return without losing removal or unmute", async () => {
    const { s, t, daemon } = await setup({ followers: ["USB", "PCH"] });
    const h = held();
    void s.queue.run(() => h.gate);
    const id = idOf(daemon, PCH);
    const spare = "hw:CARD=SPK,DEV=0";
    // One edit waits separately and another is next to the future unmute.
    s.editFollower(PCH, { volume_db: -12 }, "commit", id);
    s.editFollower(USB, { trim_ms: 2 }, "drag");
    s.removeFollower(USB);
    s.addFollower(spare);
    s.editFollower(PCH, { trim_ms: 3 }, "drag", id);
    s.followerThrottle(PCH).flush();
    s.editFollower(PCH, { volume_db: -4 }, "drag", id);
    expect(s.followerThrottles.get(PCH)?.pending).toBe(true);
    other(daemon, { method: "set_max_followers", params: { max_followers: 0 } });
    expect(s.followerPending.has(PCH)).toBe(false);
    expect(s.followerThrottle(PCH).pending).toBe(false);
    s.endFollowerDrag(PCH); // Wheel cleanup on unmount.
    other(daemon, { method: "set_follower", params: { device: PCH, volume_db: -42, trim_ms: 5 } });
    other(daemon, { method: "set_max_followers", params: { max_followers: 2 } });
    s.enableFollower(PCH, id);
    h.release();
    await s.whenIdle();
    expect(t.of("set_follower")).toEqual([
      { device: USB, if_output_id: expect.any(String), remove: true },
      { device: spare, enabled: false },
      { device: PCH, if_output_id: id, enabled: true },
    ]);
    expect(follower(daemon, PCH)).toMatchObject({ volume_db: -42, trim_ms: 5, enabled: true });
  });

  it("uses only the targeted setter and checks the confirmed list again before sending", async () => {
    const { s, daemon, t } = await setup({ followers: ["USB", "PCH"] });
    const key = () => followerLimitKey(s.getState().config!.outputs);
    const shown = key();
    const errors: unknown[] = [];
    const apply = (n: number, confirmed = key()) => s.setMaxFollowers(n, confirmed, (e) => errors.push(e));
    other(daemon, { method: "set_follower", params: { device: USB, remove: true } });
    expect(await apply(0, shown)).toBe(false);
    expect(String(errors[0])).toMatch(/list changed/);
    expect(await apply(-1)).toBe(false);
    expect(await apply(0)).toBe(true);
    expect(s.getState().config?.outputs.max_followers).toBe(0);
    s.enableFollower(PCH);
    await s.whenIdle();
    expect(t.of("set_follower")).toEqual([]);
    t.refuse.add("set_max_followers");
    expect(await apply(4)).toBe(false);
    expect(String(errors.at(-1))).toMatch(/Update the engine/);
    expect(t.of("set_max_followers")).toEqual([{ max_followers: 0 }, { max_followers: 4 }]);
    expect(t.of("set_config")).toEqual([]);
    expect(daemon.config.quantum).toBe(1024);
  });

  it("leaves engines without a limit field alone", async () => {
    const { s, t, daemon } = await setup({ legacyFollowers: true });
    expect(daemon.config.outputs.max_followers).toBeUndefined();
    expect(await s.setMaxFollowers(4, followerLimitKey(daemon.config.outputs), () => {})).toBe(false);
    expect(t.of("set_max_followers")).toEqual([]);
  });
});

describe("APO import", () => {
  const peak = "Filter 1: ON PK Fc 1000 Hz Gain 3 dB Q 1";
  const left = `Channel: L\nPreamp: -2 dB\n${peak}`;
  const right = `Channel: R\nPreamp: -2 dB\n${peak.replace("ON", "OFF")}`;
  const tone = "Filter 1: ON LSC Fc 140 Hz Gain 2 dB Q 0.48";

  it.each([
    [left, "left", "right", true],
    [right, "right", "left", false],
  ] as const)("opens the populated side for %s", async (text, side, otherSide, enabled) => {
    const { s, daemon } = await setup();
    s.importApoToEq(text, "side.txt");
    await s.whenIdle();
    expect(daemon.config.chain.eq).toMatchObject({
      bands: [],
      [side]: { preamp_db: -2, bands: [{ gain_db: 3, enabled }] },
      [otherSide]: { bands: [] },
    });
    expect(s.getState()).toMatchObject({ eqMode: side, selectedBand: 0, toast: { text: "Imported 1 filter from side.txt" } });
  });

  it("counts all three sections and prefers linked bands", async () => {
    const { s } = await setup();
    s.importApoToEq(`${left}\n${right}\nChannel: all\nPreamp: -5 dB\n${peak}`, "all.txt");
    await s.whenIdle();
    expect(s.eq()?.preamp_db).toBe(-5);
    expect(s.getState()).toMatchObject({ eqMode: "linked", selectedBand: 0, toast: { text: "Imported 3 filters from all.txt" } });
  });

  it("opens tone alone with no band selected", async () => {
    const { s } = await setup();
    s.importApoToEq(tone, "tone.txt");
    await s.whenIdle();
    expect(s.eq()?.tone?.bass_db).toBe(2);
    expect(s.getState()).toMatchObject({ eqMode: "linked", selectedBand: -1, toast: { text: "Imported tone controls from tone.txt" } });
  });

  it.each([
    [left, "left", 0, { left: { preamp_db: -2, bands: [{ gain_db: 3, enabled: true }] }, right: { bands: [] } }],
    [right, "right", 0, { right: { preamp_db: -2, bands: [{ gain_db: 3, enabled: false }] }, left: { bands: [] } }],
    [tone, "linked", -1, { tone: { bass_db: 2 } }],
  ] as const)("stores and loads a Main EQ preset from %s", async (text, eqMode, selectedBand, expected) => {
    const { s, t, daemon } = await setup({ followers: ["USB"] });
    const id = idOf(daemon, USB);
    s.openOutputEq(id);
    await until(() => s.outputEqEntry(id) !== null);
    s.setOutputEqMode(id, "own");
    await s.whenIdle();
    const before = structuredClone(ownEq(daemon, USB));
    t.calls = [];

    await s.importApoPreset(text, "side.txt");
    await s.whenIdle();
    expect(t.of("import_apo")).toEqual([{ name: "side", text }]);
    expect(t.of("load_preset")).toEqual([{ name: "side", part: "eq" }]);
    expect(s.presetsOf("eq")).toContainEqual(expect.objectContaining({ name: "side", bands: text === tone ? 0 : 1 }));
    expect(s.activePreset("eq")).toBe("side");
    expect(s.getState()).toMatchObject({ eqTarget: null, view: "eq", eqMode, selectedBand });
    expect(s.eq()).toMatchObject({ bands: [], ...expected });
    expect(daemon.config.chain.eq).toEqual(s.eq());
    expect(t.of("set_output_eq")).toEqual([]);
    expect(ownEq(daemon, USB)).toEqual(before);
  });

  it.each(["", "Preamp: -3 dB", "Channel: R\nPreamp: -2 dB"])("rejects %j before writing", async (text) => {
    const { s, t } = await setup();
    s.importApoToEq(text, "empty.txt");
    expect(s.getState().toast?.text).toBe("No filters found in empty.txt.");
    s.dismissToast();
    await s.importApoPreset(text, "empty.txt");
    await s.whenIdle();
    expect(s.getState().toast?.text).toBe("No filters found in empty.txt.");
    expect(t.of("set_eq")).toEqual([]);
    expect(t.of("import_apo")).toEqual([]);
  });

  it("honors a captured own EQ and sends legacy preset imports to main", async () => {
    const { s, daemon } = await setup({ followers: ["USB"] });
    const id = idOf(daemon, USB);
    s.openOutputEq(id);
    await until(() => s.outputEqEntry(id) !== null);
    s.setOutputEqMode(id, "own");
    await s.whenIdle();
    const main = daemon.config.chain.eq;
    s.setEqTarget(null);
    s.importApoToEq(right, "right.txt", id);
    await s.whenIdle();
    expect(s.getState()).toMatchObject({ eqTarget: id, eqMode: "right" });
    expect(daemon.config.chain.eq).toEqual(main);
    expect(ownEq(daemon, USB).right?.bands[0].enabled).toBe(false);

    s.set({ caps: { ...s.getState().caps, presets: false } });
    await s.importApoPreset(left, "left.txt");
    await s.whenIdle();
    expect(s.getState()).toMatchObject({ eqTarget: null, eqMode: "left" });
    expect(daemon.config.chain.eq?.left?.bands[0].gain_db).toBe(3);
    expect(ownEq(daemon, USB).right?.bands[0].enabled).toBe(false);
  });
});
