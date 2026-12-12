import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { beforeEach, expect, it, vi } from "vitest";
import { readFileSync } from "node:fs";
import { VarispeedPanel } from "./VarispeedPanel";

const fixture = vi.hoisted(() => ({
  speed: 1,
  keepPitch: false,
  applied: null as number | null,
}));

vi.mock("../../store/store", async (importOriginal) => {
  const state = () => ({
    config: { varispeed: { enabled: true, speed: fixture.speed, ramp_ms: 200, keep_pitch: fixture.keepPitch } },
    varispeedDraft: null,
    varispeedError: null,
    status: {
      active_sink: "alsa",
      varispeed:
        fixture.applied === null
          ? null
          : { enabled: true, active: true, speed: fixture.applied, requested: fixture.speed, speed_limit: 2, keep_pitch: fixture.keepPitch },
    },
  });
  return {
    ...(await importOriginal<typeof import("../../store/store")>()),
    useApp: (select: (s: ReturnType<typeof state>) => unknown) => select(state()),
    store: () => ({
      varispeed: () => ({ enabled: true, speed: fixture.speed, ramp_ms: 200, keep_pitch: fixture.keepPitch }),
      pitchPageOn: () => true,
    }),
  };
});

beforeEach(() => {
  fixture.speed = 1;
  fixture.keepPitch = false;
  fixture.applied = null;
});

function speedRow(): { readout: string; cls: string } {
  const html = renderToStaticMarkup(createElement(VarispeedPanel));
  const m = html.match(/<span class="([^"]*varispeed-readout[^"]*)" aria-live="polite">([^<]*)<\/span>\s*<button[^>]*>Reset to 1×<\/button>/);
  if (!m) throw new Error(`no readout followed by Reset in ${html}`);
  return { cls: m[1], readout: m[2].replace(/&#x27;/g, "'") };
}

it("keeps the readout in a fixed-width slot right before Reset, idle and pending", () => {
  const cases: [number, boolean, number | null][] = [
    [1, false, null],
    [1.007, false, null],
    [1.007, false, 1],
    [0.5, false, 1.5],
    [0.5, true, 1.5],
    [1.5, true, 0.5],
  ];
  const css = readFileSync(new URL("../../styles/stages.css", import.meta.url), "utf8");
  const rule = css.match(/\.varispeed-panel \.varispeed-readout \{([^}]*)\}/)?.[1] ?? "";
  const width = Number(rule.match(/(?:^|;)\s*width:\s*(\d+)ch/)?.[1]);
  expect(rule).toContain("flex: none");
  expect(rule).toContain("white-space: nowrap");
  for (const [speed, keepPitch, applied] of cases) {
    Object.assign(fixture, { speed, keepPitch, applied });
    const { cls, readout } = speedRow();
    expect(cls).toBe("hint mono varispeed-readout");
    if (applied !== null) expect(readout).toContain(`(now ${applied.toFixed(3)}×)`);
    else expect(readout).not.toContain("(now");
    // Every readout fits the reserved width, so Reset never moves.
    expect([...readout].length).toBeLessThanOrEqual(width - 1);
  }
});
