import { expect, it } from "vitest";
import { MockDaemon } from "./daemon";
import { blockingCalibration } from "../../lib/device/followers";
import { fromUpsamplerConfig, toUpsamplerConfig } from "./upsamplerAdapter";

function setLimit(d: MockDaemon, max_followers: number) {
  return d.handle({ method: "set_max_followers", params: { max_followers } });
}

it("parks in order, keeps settings and IDs, and returns muted after removal or raising", () => {
  const d = new MockDaemon({ followers: ["USB", "PCH", "SPK"] });
  const [first, second, third] = d.config.outputs.followers;
  Object.assign(second, { trim_ms: 2, volume_db: -15, chain_patch: { eq: null } });
  const saved = structuredClone(second);
  first.enabled = false;
  d.lostFollowers.add(first.device);
  setLimit(d, 1);
  expect(d.status().outputs.followers.map((f) => f.state)).toEqual(["lost", "parked", "parked"]);
  expect(d.status().outputs.followers[1]).toMatchObject({ device_rate: 0, playable_rates: [], ppm: 0 });
  expect(d.config.outputs.followers[1]).toEqual({ ...saved, enabled: false });
  expect(() => d.handle({ method: "set_follower", params: { device: second.device, enabled: true } })).toThrow(/parked/);
  expect(() => d.handle({ method: "set_follower", params: { device: "hw:CARD=USB48,DEV=0" } })).toThrow(/Raise/);
  d.handle({ method: "set_follower", params: { device: first.device, remove: true } });
  expect(d.config.outputs.followers[0]).toEqual({ ...saved, enabled: false });
  expect([...d.followerSince.keys()]).toEqual([second.device]);
  setLimit(d, 0);
  expect(d.followerSince.size).toBe(0);
  expect(d.status().outputs.alignment_ms).toBe(0);
  expect(d.handle({ method: "get_hardware_volume" })).toHaveLength(1);
  setLimit(d, 2);
  expect([...d.followerSince.keys()]).toEqual([second.device, third.device]);
  expect(d.config.outputs.followers.every((f) => !f.enabled)).toBe(true);
});

it("advises on actual usage across rates without enforcing the estimate or filling an unused limit", () => {
  const d = new MockDaemon();
  const max = 0xffff_ffff;
  expect(setLimit(d, max)).toEqual({ max_followers: max });
  for (const card of ["USB", "PCH", "SPK", "USB48"]) {
    d.handle({ method: "set_follower", params: { device: `hw:CARD=${card},DEV=0` } });
  }
  expect(d.config.outputs.followers).toHaveLength(4);
  d.config.rate.allowed_rates = [48000, 768000];
  expect(d.handle({ method: "get_follower_limit" })).toEqual({ max_followers: max, suggested_max_followers: 0 });
  expect(d.followerSince.size).toBe(4);
  expect(d.config.outputs.max_followers).toBe(max);
  // With DSP off, clock correction alone can still exceed the budget.
  d.handle({ method: "set_dsp_enabled", params: { enabled: false } });
  expect(d.handle({ method: "get_follower_limit" })).toEqual({ max_followers: max, suggested_max_followers: 0 });
  expect(setLimit(d, 0)).toEqual({ max_followers: 0 });
});

it("validates limits, defaults an older config to three and preserves explicit zero", () => {
  const d = new MockDaemon({ followers: ["SPK"] });
  for (const value of [-1, 0.5, 2 ** 32]) expect(() => setLimit(d, value)).toThrow(/max_followers/);
  expect(d.config.outputs.max_followers).toBe(3);
  const config = structuredClone(d.config);
  config.outputs.max_followers = 0;
  d.handle({ method: "set_config", params: config });
  expect(d.config.outputs).toMatchObject({ max_followers: 0, followers: [{ enabled: false }] });
  d.handle({ method: "set_varispeed", params: { enabled: true, speed: 2 } });
  expect(() => setLimit(d, 1)).toThrow(/1.996/);
  expect(d.config.outputs.max_followers).toBe(0);
  Reflect.deleteProperty(config.outputs, "max_followers");
  d.handle({ method: "set_config", params: config });
  expect(d.config.outputs.max_followers).toBe(3);
  expect(d.config.outputs.followers[0].enabled).toBe(false);
});

it("names the calibration to disable first and refuses enabling it while parked", () => {
  const d = new MockDaemon({ followers: ["USB"] });
  d.handle({ method: "bundle_load", params: { path: "desk.json" } });
  const cal = d.config.calibration!;
  cal.followers.push({ device: d.config.outputs.followers[0].device, item: cal.master!, trim_ms: 0, restore: { trim_ms: 0 } });
  expect(blockingCalibration(d.config, 0)).toBe("desk");
  expect(() => setLimit(d, 0)).toThrow(/desk/);
  d.handle({ method: "bundle_enable", params: { on: false } });
  setLimit(d, 0);
  expect(() => d.handle({ method: "bundle_enable", params: { on: true } })).toThrow(/desk/);
  expect(cal.enabled).toBe(false);
});

it("keeps each follower's own flag through calibration, mutes its parts while off and names the limit it needs", () => {
  const d = new MockDaemon({ followers: ["USB", "PCH"] });
  d.followerClock = () => 0;
  d.followerSince.clear();
  d.syncFollowers();
  d.followerClock = () => 10_000;
  d.handle({ method: "bundle_load", params: { path: "desk.json" } });
  const cal = d.config.calibration!;
  const [usb, pch] = d.config.outputs.followers;
  for (const f of [usb, pch]) cal.followers.push({ device: f.device, item: cal.master!, trim_ms: 0, restore: { trim_ms: 0 } });
  usb.enabled = true;
  pch.enabled = false;
  const states = () => d.status().outputs.followers.map((f) => [f.enabled, f.state]);
  expect(states()).toEqual([[true, "locked"], [false, "muted"]]);
  d.handle({ method: "bundle_enable", params: { on: false } });
  expect(states()).toEqual([[true, "muted"], [false, "muted"]]);
  d.handle({ method: "bundle_enable", params: { on: true } });
  expect(states()).toEqual([[true, "locked"], [false, "muted"]]);

  // Parked, then returned: calibration never brings it back unmuted.
  pch.enabled = true;
  d.handle({ method: "bundle_enable", params: { on: false } });
  setLimit(d, 0);
  expect(() => d.handle({ method: "bundle_enable", params: { on: true } })).toThrow(/at least 2 \(currently 0\).*“desk”.*PCH/);
  expect(cal.enabled).toBe(false);
  setLimit(d, 2);
  expect(d.config.outputs.followers.map((f) => f.enabled)).toEqual([false, false]);
  d.handle({ method: "bundle_enable", params: { on: true } });
  expect(d.config.outputs.followers.map((f) => f.enabled)).toEqual([false, false]);
  d.followerClock = () => 20_000;
  expect(states()).toEqual([[false, "muted"], [false, "muted"]]);
});

it("prices upsampling only while DSP is on", () => {
  const d = new MockDaemon({ followers: ["USB", "PCH"] });
  d.config.rate.allowed_rates = [192000];
  d.config.chain.upsampler = toUpsamplerConfig({ ...fromUpsamplerConfig(d.config.chain.upsampler), preset: null, taps: 1_048_576 });
  expect(d.handle({ method: "get_follower_limit" })).toEqual({ max_followers: 3, suggested_max_followers: 1 });
  d.config.dsp_enabled = false;
  expect(d.handle({ method: "get_follower_limit" })).toEqual({ max_followers: 3 });
});
