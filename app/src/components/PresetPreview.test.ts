import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { expect, it } from "vitest";
import type { PresetInfo, PresetPart } from "../api/types";
import { type PreviewInputs, presetPreview } from "../lib/presetPreview";
import { PresetPreviewPane } from "./PresetPreview";

const info = (name: string, parts: PresetPart[]): PresetInfo => ({ name, parts, modified_unix: 1, bands: 2, convolution: 0 });
const LONG = "A very long preset name that keeps going well past the width of the menu";

function render(name: string, s: PreviewInputs, flags: { missing?: boolean; stale?: boolean } = {}) {
  const preview = presetPreview(name, s)!;
  const noop = () => {};
  return renderToStaticMarkup(createElement(PresetPreviewPane, { name, preview, missing: !!flags.missing, stale: !!flags.stale, onApply: noop, onCancel: noop, onRefresh: noop }));
}

const s: PreviewInputs = {
  presets: [info(LONG, ["eq", "output"]), info("Old", [])],
  partPresets: [{ part: "eq", name: "Nearfield", modified: true }],
  activePartPresets: { output: "Loud" },
};

it("shows the parts, the output grouping, the selections it clears and the target", () => {
  const html = render(LONG, s);
  expect(html).toContain(LONG);
  expect(html).toContain("Into chain A on the main output.");
  expect(html).toContain("Replaces 2 parts");
  expect(html).toContain("Parametric EQ");
  expect(html).toContain("Output: DC block, pitch, limiter and output");
  expect(html).toContain("Clears page selection “Nearfield”");
  expect(html).toContain("unsaved changes replaced");
  expect(html).toContain("Clears page selection “Loud”");
  expect(html).toContain("even where the settings already match");
  expect(html).toContain("Stays as it is: Stereo, Convolution, Upsampling, Harmonics.");
  expect(html).toMatch(/<button[^>]*aria-label="Apply “A very long[^"]*”"[^>]*>Apply</);
  expect(html).not.toMatch(/<button[^>]*disabled[^>]*>Apply/);
  expect(html).not.toContain("\u2014");
  expect(html).not.toContain("Main EQ");
});

it("words a modified global preset as a possibility and lists followers of Main EQ", () => {
  const html = render(LONG, {
    ...s,
    preset: { name: "Both", modified: true },
    outputs: { keep_dac_awake: false, max_followers: 1, followers: [{ device: "a", enabled: true, trim_ms: 0, volume_db: 0, follow_volume: true }, { device: "b", enabled: true, trim_ms: 0, volume_db: 0, follow_volume: true }] },
  });
  expect(html).toContain("“Both” has unsaved changes. This may replace some of them.");
  expect(html).toContain("2 devices follow Main EQ (1 parked).");
  expect(html).not.toContain("Own or Off");
});

it("a legacy preset says it replaces every part, with nothing kept", () => {
  const html = render("Old", { presets: s.presets });
  expect(html).toContain("Replaces every part<");
  expect(html).not.toContain("Stays as it is");
  expect(html).not.toContain("Clears page selection");
});

it("a stale preview offers Refresh, not Apply; a missing one disables Apply", () => {
  const stale = render(LONG, s, { stale: true });
  expect(stale).toContain("changed while this was open");
  expect(stale).toContain(">Refresh<");
  expect(stale).not.toContain(">Apply<");
  const missing = render(LONG, s, { missing: true });
  expect(missing).toContain("no longer in the list");
  expect(missing).not.toContain("Clears page selection");
  expect(missing).toMatch(/<button[^>]*disabled=""[^>]*>Apply</);
  expect(missing).toContain(">Cancel<");
});
