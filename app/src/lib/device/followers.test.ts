import { describe, expect, it } from "vitest";
import type { DeviceInfo, FollowerConfig, FollowerStatus } from "../../api/types";
import { addBlockedReason, followerAmpNote, followerCandidates, followerChip, followerDetail, followerHarmonicsOn, followerOn, followerRows, freshFollowerNote, mergeFollowerJobs, parseFollowerLimit } from "./followers";

describe("a follower without Harmonics", () => {
  const f = { device: "hw:CARD=USB,DEV=0", enabled: true, trim_ms: 0, volume_db: -3, follow_volume: true } as FollowerConfig;
  it("reads its Harmonics from its chain, its patch, else the main chain", () => {
    expect(followerHarmonicsOn(f, undefined, true)).toBe(true);
    expect(followerHarmonicsOn({ ...f, chain_patch: { harmonics: null } }, undefined, true)).toBe(false);
    expect(followerHarmonicsOn({ ...f, chain_patch: { harmonics: { enabled: false } } }, undefined, true)).toBe(false);
    expect(followerHarmonicsOn(f, { chain: { harmonics: undefined } } as unknown as FollowerStatus, true)).toBe(false);
  });
  it("says it does not compress with the mains only when it follows them and they play through an amp", () => {
    expect(followerAmpNote(true, false, true)).toMatch(/tracks the mains below the amp's clip/);
    expect(followerAmpNote(false, false, true)).toBeNull();
    expect(followerAmpNote(true, true, true)).toBeNull();
    expect(followerAmpNote(true, false, false)).toBeNull();
  });
});

describe("queued follower jobs", () => {
  it("keep an add's intent through later edits, and only an add re-adds after a removal", () => {
    expect(mergeFollowerJobs({ add: true, enabled: false }, { trim_ms: 2 })).toEqual({ add: true, enabled: false, trim_ms: 2 });
    expect(mergeFollowerJobs({ trim_ms: 2 }, { remove: true })).toEqual({ remove: true });
    expect(mergeFollowerJobs({ remove: true }, { trim_ms: 2 })).toEqual({ trim_ms: 2 });
    expect(mergeFollowerJobs({ remove: true }, { add: true, enabled: false })).toEqual({ add: true, enabled: false });
  });
});

describe("a device added muted", () => {
  const f = { device: "hw:CARD=USB,DEV=0", enabled: false, trim_ms: 0, volume_db: -20, follow_volume: true } as FollowerConfig;
  it("says how its first Turn on will sound", () => {
    expect(freshFollowerNote({ ...f, output_id: "out-1" })).toMatch(/following the main volume at the main output's level/);
    expect(freshFollowerNote({ ...f, follow_volume: false })).toMatch(/checks its level against the main output/);
    expect(freshFollowerNote({ ...f, enabled: true })).toBeNull();
  });
});

describe("extra output limit", () => {
  const devices = ["MAIN", "USB", "PCH", "SPK", "IFACE"].map((card) => ({ id: `hw:CARD=${card},DEV=0` } as DeviceInfo));
  const saved = devices.slice(1, 4).map(({ id }) => ({ device: id, enabled: false, volume_db: -12 } as FollowerConfig));

  it("accepts whole unsigned wire values, including zero", () => {
    expect(parseFollowerLimit("0")).toBe(0);
    expect(parseFollowerLimit("4294967295")).toBe(4294967295);
    for (const text of ["", " ", "-1", "0.2", "1e3", "4294967296"]) expect(parseFollowerLimit(text)).toBeNull();
  });

  it("counts muted devices and never offers a parked or main device", () => {
    expect(followerCandidates(devices, devices[0].id, saved)).toEqual([]);
    expect(followerCandidates(devices, devices[0].id, [], 0)).toEqual([]);
    expect(addBlockedReason([], [], 0)).toMatch(/Main output only/);
    expect(followerCandidates(devices, devices[0].id, saved, 2)).toEqual([]);
    expect(addBlockedReason([], saved, 2)).toMatch(/limit reached/);
    expect(followerCandidates(devices, devices[0].id, saved, 4)).toEqual([devices[4]]);
  });

  it("suppresses old live readings and drafts while a device is parked", () => {
    const device = saved[2].device;
    const status = { device, state: "locked", level_db: -3 } as FollowerStatus;
    const row = followerRows(saved, [status], { [device]: { enabled: true, volume_db: -3 } }, 2)[2];
    expect(row).toMatchObject({ parked: true, config: { enabled: false }, level: -12, status: null });
    expect(followerChip(row.status, row.parked).text).toBe("Parked");
    expect(followerDetail({ ...status, state: "parked" })).toBeNull();
  });
});

describe("Windows extra outputs", () => {
  const SPK_A = "{0.0.0.00000000}.{1a2b3c4d-0000-4000-8000-00000a3f9a2c}";
  const SPK_B = "{0.0.0.00000000}.{5e6f7a8b-0000-4000-8000-000000b17e04}";
  const DAC = "{0.0.0.00000000}.{9c0d1e2f-0000-4000-8000-0000c0ffee01}";
  const HP = "{0.0.0.00000000}.{0f1e2d3c-0000-4000-8000-00000000a0b1}";
  const win = (id: string, name: string) => ({ id, card: "", name, hdmi: false, loopback: false, active: false, channels: [] }) as DeviceInfo;
  const devices = [win(SPK_A, "Speakers"), win(SPK_B, "Speakers"), win(DAC, "USB DAC"), win(HP, "Headphones")];
  const saved = (device: string) => ({ device, enabled: false, volume_db: -12 }) as FollowerConfig;

  it("never offers the main output or a saved one, whether saved by ID in another case or by unique name", () => {
    expect(followerCandidates(devices, DAC.toUpperCase(), [saved("Headphones")])).toEqual(devices.slice(0, 2));
    expect(followerCandidates(devices, "USB DAC", [saved(HP.toUpperCase())])).toEqual(devices.slice(0, 2));
    expect(followerCandidates(devices, DAC, [saved(SPK_A)])).toEqual([devices[1], devices[3]]);
  });

  it("keeps both same-named outputs on offer, since a shared name binds neither", () => {
    expect(followerCandidates(devices, DAC, [saved("Speakers")])).toEqual([devices[0], devices[1], devices[3]]);
  });

  it("finds the follower a main move would collide with only through the list for a name", () => {
    const list = [saved("USB DAC"), saved(SPK_A.toUpperCase())];
    expect(followerOn(DAC, list)).toBeNull();
    expect(followerOn(DAC, list, devices)).toBe(list[0]);
    expect(followerOn(SPK_A, list)).toBe(list[1]);
    expect(followerOn(SPK_B, list, devices)).toBeNull();
    expect(followerOn(HP, list, devices)).toBeNull();
  });

  it("matches live status to a follower whose ID differs only in case", () => {
    const f = { ...saved(DAC.toUpperCase()), enabled: true, follow_volume: false };
    const status = { device: DAC, state: "locked", enabled: true } as FollowerStatus;
    const other = { device: SPK_A, state: "lost", enabled: true } as FollowerStatus;
    expect(followerRows([f], [other, status])[0].status).toBe(status);
    expect(followerRows([f], [other])[0].status).toBeNull();
  });
});
