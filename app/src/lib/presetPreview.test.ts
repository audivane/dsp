import { expect, it } from "vitest";
import type { FollowerConfig, OutputsConfig, PresetInfo, PresetPart } from "../api/types";
import { type PreviewInputs, followerEq, followerLines, presetPreview, scopeText } from "./presetPreview";

const info = (name: string, parts: PresetPart[], extra: Partial<PresetInfo> = {}): PresetInfo => ({ name, parts, modified_unix: 100, bands: 4, convolution: 0, ...extra });
const page = (part: PresetPart, name: string): PresetInfo => ({ ...info(name, [part]), part });

function inputs(over: Partial<PreviewInputs> = {}): PreviewInputs {
  return {
    presets: [info("Late session", ["eq", "stereo", "output"]), info("Old", []), info("Wide", ["stereo"]), page("eq", "Late session")],
    preset: null,
    partPresets: [],
    activePartPresets: {},
    ...over,
  };
}

it("names the scope instead of counting parts", () => {
  expect(scopeText(["eq", "output"])).toBe("EQ + Output side");
  expect(scopeText(["output", "eq", "stereo"])).toBe("Stereo + EQ + Output side");
  expect(scopeText(["stereo", "eq", "convolution", "upsampling"])).toBe("All but Harmonics + Output side");
  expect(scopeText(["stereo", "eq", "convolution", "upsampling", "harmonics"])).toBe("All but Output side");
  expect(scopeText(["output", "harmonics", "upsampling", "convolution", "eq", "stereo"])).toBe("All parts");
});

it("a legacy entry without parts replaces every part and keeps none", () => {
  const p = presetPreview("Old", inputs())!;
  expect(p.legacy).toBe(true);
  expect(p.parts.map((x) => x.part)).toEqual(["stereo", "eq", "convolution", "upsampling", "harmonics", "output"]);
  expect(p.kept).toEqual([]);
});

it("lists the page selections a partial load clears, matching values or not, with their flags", () => {
  const p = presetPreview(
    "Late session",
    inputs({
      partPresets: [
        { part: "eq", name: "Nearfield", modified: true },
        { part: "harmonics", name: "Tape", modified: true },
        { part: "output", name: "Late session", modified: false },
      ],
      activePartPresets: { stereo: "Speakers" },
    }),
  )!;
  expect(p.legacy).toBe(false);
  expect(p.parts).toEqual([
    { part: "stereo", clears: "Speakers", modified: false },
    { part: "eq", clears: "Nearfield", modified: true },
    { part: "output", clears: "Late session", modified: false },
  ]);
  // Harmonics is not held: its selection and its unsaved edit stay.
  expect(p.kept).toEqual(["convolution", "upsampling", "harmonics"]);
});

it("is a global preset only: a page preset with the same name is not it, a vanished one is null", () => {
  expect(presetPreview("Late session", inputs())!.parts).toHaveLength(3);
  expect(presetPreview("Gone", inputs())).toBeNull();
  expect(presetPreview("Late session", inputs({ presets: [page("eq", "Late session")] }))).toBeNull();
});

it("flags a modified global preset on partial overlap only, as a possibility", () => {
  // Wide (stereo) and Late session (eq, stereo, output) overlap on stereo.
  expect(presetPreview("Late session", inputs({ preset: { name: "Wide", modified: true } }))!.globalAtRisk).toBe("Wide");
  const disjoint = inputs({ presets: [...inputs().presets, info("Tubes", ["harmonics"])], preset: { name: "Tubes", modified: true } });
  expect(presetPreview("Late session", disjoint)!.globalAtRisk).toBeNull();
  expect(presetPreview("Late session", inputs({ preset: { name: "Wide", modified: false } }))!.globalAtRisk).toBeNull();
  // Its entry is gone: assume every part.
  expect(presetPreview("Wide", inputs({ preset: { name: "Elsewhere", modified: true } }))!.globalAtRisk).toBe("Elsewhere");
});

it("the key changes with anything the preview shows or the file behind it", () => {
  const base = inputs();
  const key = presetPreview("Late session", base)!.key;
  expect(presetPreview("Late session", inputs())!.key).toBe(key);
  const changed: Partial<PreviewInputs>[] = [
    { activePartPresets: { eq: "Nearfield" } },
    { partPresets: [{ part: "output", name: "Loud", modified: false }] },
    { presets: [info("Late session", ["eq", "stereo", "output"], { modified_unix: 101 })] },
    { presets: [info("Late session", ["eq", "stereo"])] },
    { preset: { name: "Wide", modified: true } },
  ];
  for (const over of changed) expect(presetPreview("Late session", inputs(over))!.key).not.toBe(key);
  // A flag on a part the load does not touch leaves it alone.
  expect(presetPreview("Late session", inputs({ partPresets: [{ part: "harmonics", name: "Tape", modified: true }] }))!.key).toBe(key);
  const flagged = presetPreview("Late session", inputs({ partPresets: [{ part: "eq", name: "Nearfield", modified: false }] }))!.key;
  expect(presetPreview("Late session", inputs({ partPresets: [{ part: "eq", name: "Nearfield", modified: true }] }))!.key).not.toBe(flagged);
});

const fol = (device: string, extra: Partial<FollowerConfig> = {}): FollowerConfig => ({ device, enabled: true, trim_ms: 0, volume_db: 0, follow_volume: true, ...extra });
const outputs = (followers: FollowerConfig[], max_followers = 3): OutputsConfig => ({ keep_dac_awake: false, max_followers, followers });

it("partial overlap: a global holding EQ and Stereo, modified, against an EQ only load", () => {
  // The flag may be from a Stereo edit this load leaves alone: flagged, not claimed.
  const s = inputs({ presets: [info("Both", ["eq", "stereo"]), info("EQ only", ["eq"]), info("Tubes", ["harmonics"])], preset: { name: "Both", modified: true } });
  expect(presetPreview("EQ only", s)!.globalAtRisk).toBe("Both");
  expect(presetPreview("Tubes", s)!.globalAtRisk).toBeNull();
});

it("sorts followers into inherited and independent EQ, parked ones counted, not played", () => {
  const o = outputs(
    [
      fol("a"),
      fol("b", { chain_patch: { crossfeed: null } }),
      fol("c", { chain_patch: { eq: { bands: [] } } }),
      fol("d", { chain_patch: { eq: { bands: [] } }, replace_eq: true }),
      fol("e", { chain_patch: { eq: null } }),
      fol("f"),
    ],
    4,
  );
  // b patches another key only: its EQ still comes from Main. f sits past the limit.
  expect(followerEq(o)).toEqual({ inherit: 3, inheritParked: 1, custom: 1, independent: 2 });
  expect(followerLines(followerEq(o)!)).toEqual([
    "3 devices follow Main EQ (1 parked).",
    "1 device adds its own changes to Main EQ and may change too.",
    "2 devices with Own or Off EQ keep their EQ.",
  ]);
  expect(followerLines({ inherit: 1, inheritParked: 0, custom: 0, independent: 1 })).toEqual(["1 device follows Main EQ.", "1 device with Own or Off EQ keeps its EQ."]);
  expect(followerEq(outputs([]))).toBeNull();
  expect(followerEq(null)).toBeNull();
});

it("shows followers only when the load holds EQ, and they invalidate the preview", () => {
  const o = outputs([fol("a"), fol("b", { chain_patch: { eq: null } })]);
  expect(presetPreview("Late session", inputs({ outputs: o }))!.followers).toEqual({ inherit: 1, inheritParked: 0, custom: 0, independent: 1 });
  expect(presetPreview("Wide", inputs({ outputs: o }))!.followers).toBeNull();
  const key = presetPreview("Late session", inputs({ outputs: o }))!.key;
  const own = outputs([fol("a", { chain_patch: { eq: {} }, replace_eq: true }), fol("b", { chain_patch: { eq: null } })]);
  expect(presetPreview("Late session", inputs({ outputs: own }))!.key).not.toBe(key);
  expect(presetPreview("Late session", inputs({ outputs: { ...o, max_followers: 0 } }))!.key).not.toBe(key);
  // Without EQ in the load, follower changes do not matter to it.
  expect(presetPreview("Wide", inputs({ outputs: own }))!.key).toBe(presetPreview("Wide", inputs({ outputs: o }))!.key);
});
