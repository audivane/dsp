import { describe, expect, it } from "vitest";
import type { FollowerConfig, FollowerStatus } from "../api/types";
import { followerAmpNote, followerHarmonicsOn } from "./followers";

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
