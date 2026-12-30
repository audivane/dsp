import { expect, it } from "vitest";
import { neutralMix, playerMix, sources, supportsStemRate } from "./browserMix";

it("uses native channel order and resets to unity", () => {
  expect(sources).toEqual(["drums", "bass", "vocals", "guitar", "piano", "other"]);
  expect(playerMix("small", neutralMix)).toEqual({ tier: "small", gains: [1, 1, 1, 1, 1, 1] });
});

it("combines solos without losing explicit mutes or level settings", () => {
  const mix = neutralMix.map((c, i) => ({ ...c, soloed: i < 3, muted: i === 1, gain: i === 2 ? -20 : 0 }));
  expect(playerMix("quality", mix)).toEqual({ tier: "quality", gains: [1, 0, 0.1, 0, 0, 0] });
  expect(playerMix("medium", mix.map(c => ({ ...c, soloed: false }))).gains).toEqual([1, 0, 0.1, 1, 1, 1]);
});

it("accepts only supported Stems rates", () => {
  for (const rate of [44100, 48000, 88200, 96000, 176400, 192000, 352800, 384000]) expect(supportsStemRate(rate)).toBe(true);
  for (const rate of [0, 22050, 32000, 144000, 768000]) expect(supportsStemRate(rate)).toBe(false);
});
