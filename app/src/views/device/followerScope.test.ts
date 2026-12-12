import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { expect, it, vi } from "vitest";
import type { CalibrationConfig, FollowerConfig, FollowerState, FollowerStatus } from "../../api/types";
import { MockDaemon, MockTransport } from "../../api/mock/mock";
import { AppStore, type AppState } from "../../store/store";
import type { FollowerRow } from "../../lib/device/followers";
import { FollowersPanel } from "./FollowersPanel";
import { calibrationOffLabel, followerPending, followerScopeChip, mainScopeLine, type ScopeContext } from "./followerScope";

const fixture = vi.hoisted(() => ({ store: null as AppStore | null }));
vi.mock("../../store/store", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../store/store")>()),
  store: () => fixture.store,
  useApp: (select: (s: AppState) => unknown) => select(fixture.store!.getState()),
}));

function row(device: string, state: FollowerState, opts: { enabled?: boolean; follows?: boolean; parked?: boolean; saved?: Partial<FollowerConfig> } = {}): FollowerRow {
  const enabled = opts.enabled ?? true;
  const follows = opts.follows ?? false;
  const config: FollowerConfig = { device, enabled, trim_ms: 0, volume_db: -6, follow_volume: follows, ...opts.saved };
  const status = {
    device, enabled, trim_ms: 0, volume_db: -6, follow_volume: follows, level_db: -6, state, offset_ms: state === "unaligned" ? 42 : 0,
    ppm: 0, phase_error_frames: 0, bandwidth_hz: 0, skips: 0, xruns: 0, latency_ms: 0, device_rate: 48000, period: 1024,
    playable_rates: [48000], device_channels: 2, device_channels_max: 2, error: null, own_chain: [],
    latency: {} as FollowerStatus["latency"],
  } satisfies FollowerStatus;
  return { config, status: opts.parked ? null : status, parked: !!opts.parked, level: -6 };
}

const ctx = (over: Partial<ScopeContext> = {}): ScopeContext => ({ mainMuted: false, activeSink: "dsp", dspEnabled: true, calibration: undefined, ...over });
const cal = (enabled: boolean | undefined, device: string, removed = false) =>
  ({ path: "/r/studio.json", label: "Studio", design_rate_hz: 48000, enabled, followers: [{ device, item: {}, trim_ms: 0, restore: {}, removed: removed ? {} : undefined }] }) as unknown as CalibrationConfig;

it("says why a muted follower is silent, calibration first, then its own switch, Direct and DSP off", () => {
  const calOff = followerScopeChip(row("SUB", "muted", { enabled: false }), ctx({ calibration: cal(false, "SUB") }));
  expect(calOff.text).toBe("Calibration off");
  expect(calOff.title).toContain("Its own switch is off too");
  expect(followerScopeChip(row("SUB", "muted"), ctx({ calibration: cal(false, "SUB") })).title).not.toContain("own switch is off");
  expect(followerScopeChip(row("SUB", "muted", { enabled: false }), ctx()).text).toBe("Off here");
  expect(followerScopeChip(row("SUB", "muted"), ctx({ activeSink: "direct" })).text).toBe("Direct path");
  expect(followerScopeChip(row("SUB", "muted"), ctx({ dspEnabled: false })).text).toBe("DSP off");
  const unknown = followerScopeChip(row("SUB", "muted"), ctx());
  expect(unknown.text).toBe("Muted");
  expect(unknown.title).toContain("does not report why");
});

it("matches the engine's calibration rule: switched off, same device, part not removed", () => {
  expect(calibrationOffLabel(cal(false, "SUB"), "SUB")).toBe("Studio");
  expect(calibrationOffLabel(cal(undefined, "SUB"), "SUB")).toBeNull();
  expect(calibrationOffLabel(cal(false, "SUB", true), "SUB")).toBeNull();
  expect(calibrationOffLabel(cal(false, "SUB"), "HP")).toBeNull();
  // The saved switch alone does not override what the engine reports as heard.
  expect(followerScopeChip(row("SUB", "locked"), ctx({ calibration: cal(false, "SUB") })).text).toBe("In sync");
});

it("shows the main mute on linked devices only and keeps independent and parked chips truthful", () => {
  const muted = ctx({ mainMuted: true });
  expect(followerScopeChip(row("SPK", "locked", { follows: true }), muted).text).toBe("Main muted");
  const late = followerScopeChip(row("SPK", "unaligned", { follows: true }), muted);
  expect(late).toMatchObject({ text: "Main muted, 42 ms late", tone: "warn" });
  expect(late.title).toContain("silenced by the main mute");
  expect(late.title).toContain("42.0 ms later");
  expect(late.title).not.toContain("heard.");
  // Unmuted, the warning stays and names no fixed alignment limit.
  const heard = followerScopeChip(row("SPK", "unaligned", { follows: true }), ctx());
  expect(heard).toMatchObject({ text: "42 ms late", tone: "warn" });
  expect(heard.title).toContain("chain compensation");
  expect(heard.title).not.toMatch(/at most|60 ms|120 ms/);
  expect(followerScopeChip(row("HP", "locked"), muted).text).toBe("In sync");
  expect(followerScopeChip(row("SPK", "locked", { follows: true }), ctx({ mainMuted: null })).text).toBe("In sync");
  expect(followerScopeChip(row("OLD", "parked", { parked: true, follows: true }), muted).text).toBe("Parked");
  expect(followerScopeChip(row("SPK", "lost", { follows: true }), muted).text).toBe("Lost");
});

it("reports a saved switch or link the engine has not applied yet", () => {
  expect(followerPending(row("SUB", "muted", { enabled: false, saved: { enabled: true } }))).toBe("Turning on");
  expect(followerPending(row("SUB", "locked", { saved: { follow_volume: true } }))).toBe("Linking to the main volume");
  expect(followerPending(row("SUB", "locked", { saved: { volume_db: -20 } }))).toBeNull();
  expect(followerPending(row("SUB", "parked", { parked: true, saved: { enabled: true } }))).toBeNull();
});

it("names what the main volume and mute reach, folding long lists into a count", () => {
  const name = (d: string) => d;
  const rows = [row("Speakers", "locked", { follows: true }), row("Sub", "locked", { follows: true }), row("Headphones", "locked"), row("Old", "parked", { parked: true })];
  expect(mainScopeLine(rows, name, false)?.text).toBe("Main volume, mute and balance control the main output, Speakers and Sub. Independent volume: Headphones.");
  expect(mainScopeLine(rows, name, true)?.text).toBe("Main mute is on. Main volume, mute and balance control the main output, Speakers and Sub. Independent volume: Headphones.");
  // Names keep their casing, in any grammatical number.
  expect(mainScopeLine([row("iFi pair", "locked"), row("desk", "locked")], name, false)?.text).toBe("Main volume, mute and balance control the main output only. Independent volume: iFi pair and desk.");
  const many = ["A", "B", "C", "D", "E"].map((d) => row(d, "locked", { follows: true }));
  const line = mainScopeLine(many, name, false)!;
  expect(line.text).toBe("Main volume, mute and balance control the main output and 5 linked devices.");
  expect(line.title).toContain("A, B, C, D and E");
  expect(mainScopeLine([row("Old", "parked", { parked: true })], name, true)).toBeNull();
});

it("renders the scope line and live reasons on the cards", () => {
  vi.stubGlobal("localStorage", { getItem: () => null });
  const d = new MockDaemon({ followers: ["USB", "SPK"] });
  const app = (fixture.store = new AppStore(new MockTransport(d)));
  const status = d.status();
  const [usb, spk] = status.outputs!.followers;
  Object.assign(usb, { state: "locked", follow_volume: true });
  Object.assign(spk, { state: "muted", enabled: false });
  d.config.outputs.followers[0].follow_volume = true;
  d.config.outputs.followers[1].enabled = false;
  app.set({ conn: "up", config: d.config, status: { ...status, volume: { ...status.volume!, muted: true } }, devices: d.listDevices() });
  const html = renderToStaticMarkup(createElement(FollowersPanel, { showLimit: () => {} }));
  expect(html).toMatch(/Main mute is on\. Main volume, mute and balance control the main output and [^.]+\. Independent volume: [^<]+\./);
  expect(html).toContain(">Main muted<");
  expect(html).toContain(">Off here<");
  // Controls stay as they were.
  expect(html).toContain("Follow main volume");
  expect(html).toMatch(/aria-label="Volume of /);
  vi.unstubAllGlobals();
});
