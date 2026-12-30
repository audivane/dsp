import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it } from "vitest";
import {
  CodecChain,
  Waveform,
  availableCodecIds,
  defaultStage,
  moveRange,
  normalizeRange,
  passageGesture,
  resizeRange,
} from "./Controls";

const noop = () => {};
const wave = (props: Partial<Parameters<typeof Waveform>[0]> = {}) =>
  renderToStaticMarkup(
    createElement(Waveform, {
      peaks: [0.2, 0.9, 0.4, 1, 0.1],
      duration: 60,
      start: 10,
      end: 40,
      position: 15,
      disabled: false,
      onSeek: noop,
      onRange: noop,
      ...props,
    }),
  );
const chain = (props: Partial<Parameters<typeof CodecChain>[0]> = {}) =>
  renderToStaticMarkup(
    createElement(CodecChain, {
      side: "A",
      stages: [],
      codecs: ["opus", "mp3", "aac", "ogg_vorbis"],
      onChange: noop,
      ...props,
    }),
  );

describe("passage limits", () => {
  it("clamps to the track, at least 0.5 s and at most 30 s", () => {
    expect(normalizeRange(-5, 90, 60)).toEqual([0, 30]);
    expect(normalizeRange(10, 10.2, 60)).toEqual([10, 10.5]);
    expect(normalizeRange(59.8, 60, 60)).toEqual([59.5, 60]);
    expect(normalizeRange(10, 50, 60)).toEqual([10, 40]);
    expect(normalizeRange(50, 70, 60)).toEqual([50, 60]);
  });

  it("keeps a whole short track as the passage", () => {
    expect(normalizeRange(0.2, 0.3, 0.4)).toEqual([0, 0.4]);
    expect(normalizeRange(5, 9, 0)).toEqual([0, 0]);
  });

  it("resizes and moves without breaking the limits", () => {
    expect(resizeRange([10, 20], "start", 0, 60)).toEqual([0, 20]);
    expect(resizeRange([10, 20], "start", 19.9, 60)).toEqual([19.5, 20]);
    expect(resizeRange([10, 20], "end", 90, 60)).toEqual([10, 40]);
    expect(moveRange([10, 20], 100, 60)).toEqual([50, 60]);
    expect(moveRange([10, 20], -100, 60)).toEqual([0, 10]);
  });
});

describe("Waveform", () => {
  it("allows click jitter inside the passage and tracks a drag back to its origin", () => {
    const gesture = { mode: "move" as const, pointerId: 1, originX: 100, range: [5, 15] as [number, number], moved: false };
    expect(passageGesture(gesture, 103, 600, 60)).toBeNull();
    expect(passageGesture(gesture, 110, 600, 60)).toEqual([6, 16]);
    expect(passageGesture({ ...gesture, moved: true }, 100, 600, 60)).toEqual([5, 15]);
  });

  it("resizes narrow passages by the pointer delta from either handle", () => {
    const drag = { pointerId: 1, originX: 100, range: [5, 5.5] as [number, number], moved: false };
    expect(passageGesture({ ...drag, mode: "start" }, 90, 600, 60)).toEqual([4, 5.5]);
    expect(passageGesture({ ...drag, mode: "end" }, 110, 600, 60)).toEqual([5, 6.5]);
  });

  it("renders peaks, the selection and the readouts", () => {
    const html = wave();
    expect(html).toContain("Playback position");
    expect(html).toContain("Passage start");
    expect(html).toContain("Passage end");
    expect(html).toContain("0:15");
    expect(html).toContain("0:10");
    expect(html).toContain("0:40");
    expect(html).toContain("30.0s");
    expect(html).toContain("1:00");
    expect((html.match(/<rect/g) ?? []).length).toBe(5);
    // 10s of 60s in, 25%
    expect(html).toMatch(/left:16\.66/);
  });

  it("is inert while disabled", () => {
    const html = wave({ disabled: true });
    expect(html).toContain('aria-disabled="true"');
    expect(html).toContain('tabindex="-1"');
  });
});

describe("CodecChain", () => {
  it("offers only available codecs, with the contract bitrate ladders", () => {
    expect(availableCodecIds(["aac", "opus", "flac", "mp2"])).toEqual(["opus", "aac", "mp2"]);
    expect(defaultStage(["mp3"])).toEqual({ codec: "mp3", kbps: 128 });
    expect(defaultStage([])).toBeNull();

    const aac = chain({ stages: [{ codec: "aac", kbps: 80 }], codecs: ["aac"] });
    expect(aac).toContain("AAC");
    expect(aac).toContain("80 kbps");
    expect(aac).toContain("48 kbps");
    expect(aac).toContain("320 kbps");
    expect(aac).not.toContain("Opus");
    expect(aac).not.toContain("MP3");
    expect(aac).toContain("Second stage");

    const opus = chain({ side: "B", stages: [{ codec: "opus", kbps: 16 }], codecs: ["opus", "mp3"] });
    expect(opus).toContain("16 kbps");
    expect(opus).toContain("24 kbps");
    expect(opus).toContain("Side B stage 1 codec");
  });

  it("shows fixed rates and PCM16 without a fictitious zero bitrate", () => {
    const codecs = ["aptx", "aptx_hd", "ldac", "lc3", "sbc", "mp2", "noop_passthrough"];
    expect(defaultStage(["aptx"])).toEqual({ codec: "aptx", kbps: 384 });
    expect(defaultStage(["noop_passthrough"])).toEqual({ codec: "noop_passthrough", kbps: 0 });
    const html = chain({
      side: undefined, codecs,
      stages: [{ codec: "aptx_hd", kbps: 576 }, { codec: "noop_passthrough", kbps: 0 }],
    });
    expect(html).toContain("Export codec chain");
    expect(html).toContain("aptX HD 576 kbps → PCM16");
    expect(html).not.toContain("Export stage 2 bitrate");
    expect(html).not.toContain("0 kbps");
    expect(html).not.toContain("Second stage");
    for (const [codec, kbps] of [["ldac", 990], ["lc3", 32], ["sbc", 96], ["mp2", 224]] as const) {
      expect(chain({ codecs, stages: [{ codec, kbps }] })).toContain(`value="${kbps}" selected`);
    }
  });

  it("renders bypass with no stages and a chain summary with two", () => {
    const bypass = chain();
    expect(bypass).toContain("Bypass");
    expect(bypass).toContain("Add codec");
    expect(bypass).not.toContain("Remove");

    const two = chain({
      stages: [
        { codec: "mp3", kbps: 192 },
        { codec: "opus", kbps: 64 },
      ],
    });
    expect(two).toContain("MP3 192");
    expect(two).toContain("Opus 64");
    expect(two).toContain("swap stage order");
    expect(two).not.toContain("Second stage");
  });
});
