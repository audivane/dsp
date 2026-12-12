// The Signal path view's markup from fixed state: the rail, the selected
// row, monitoring against inspecting, the EQ cursor, stale and blind states.

import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { MockDaemon } from "../../api/mock/mock";
import type { AbStatus, EngineConfig, Status } from "../../api/types";
import { materializeB } from "../../lib/ab/abPatch";
import { rememberPath, resetPathMemory } from "../../lib/signalPath/navigation";
import type { AppState } from "../../store/store";
import { SignalPathView } from "./SignalPathView";

const fixture = vi.hoisted(() => ({ state: {} as Partial<AppState> }));
vi.mock("../../store/store", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../store/store")>()),
  useApp: (select: (s: Partial<AppState>) => unknown) => select(fixture.state),
  store: () => ({ setView: () => undefined, setEqTarget: () => undefined, getState: () => fixture.state }),
}));

const peak = (freq_hz: number, gain_db: number) => ({ kind: "peaking" as const, freq_hz, q: 1, gain_db, enabled: true });

function abStatus(patch: Partial<AbStatus> = {}): AbStatus {
  return { enabled: true, current: "a", blind: false, offset_db: 0, gain_a_db: 0, gain_b_db: -1, headroom_db: 0.5, headroom_bound_db: null, overs: { a: 0, b: 0 }, level: { mode: "analytic", weighting: "k" }, measuring: null, measure_error: null, error: null, ...patch };
}

beforeEach(() => {
  resetPathMemory();
  const d = new MockDaemon();
  const config: EngineConfig = structuredClone(d.config);
  config.dsp_enabled = true;
  config.chain.eq = { name: "A", version: 2, preamp_db: 0, linked_enabled: true, bands: [peak(1000, 6)] };
  const b = { patch: { eq: { tone: { bass_db: 3, treble_db: 0 } } } };
  config.ab = { b, label: "Warmer", chain_b: materializeB(config.chain, b), level: { mode: "analytic", weighting: "k" }, headroom: { mode: "auto" } };
  const status: Status = { ...d.status(), state: "playing", active_sink: "dsp", graph_rate: 48000, output_rate: 96000, overload: null, waiting_for_device: false, pipewire_reconnecting: false, ab: abStatus() };
  fixture.state = { config, status, conn: "up", connEpoch: 3, configEpoch: 3, statusEpoch: 3, volumeFresh: true, blindRun: null, harmonicsPresets: null, harmonicsCircuitPresets: null };
});

const html = () => renderToStaticMarkup(createElement(SignalPathView));

describe("Signal path view", () => {
  it("lists every stage once in order with one row in the tab order", () => {
    const h = html();
    expect(h.match(/class="spv-row[ "]/g)?.length).toBe(13);
    expect(h.match(/tabindex="0"/g)?.length).toBe(2); // the selected row and the EQ cursor
    expect(h).toContain('aria-current="true" aria-controls="spv-inspector" aria-label="Parametric EQ');
    expect(h).not.toContain("—");
  });

  it("keeps hearing A apart from inspecting B, and reads the EQ difference at the cursor", () => {
    rememberPath({ inspect: "b", cursorHz: 1000 });
    const h = html();
    expect(h).toContain("Hearing A");
    expect(h).toContain('aria-describedby="spv-inspect-desc"');
    expect(h).toContain("Changes what this panel shows. Playback stays on A.");
    expect(h).toMatch(/aria-valuetext="1 kHz: A \+6\.0 dB, B \+6\.\d dB, B minus A [−+]?\d\.\d dB"/);
    expect(h).toContain("Calculated EQ at 48 kHz");
    expect(h).toContain("Tone: B&#x27;s own");
    expect(h).toContain("Bands: Follows A");
  });

  it("keeps the inspector layout the same whichever side is in front", () => {
    // The head and what follows it must not grow or shrink a row when the
    // side flips, while hearing either side.
    const head = (h: string) => {
      const start = h.indexOf('<section id="spv-inspector"');
      const end = h.indexOf('<h3 class="spv-sub">Requested</h3>', start);
      expect(start).toBeGreaterThan(-1);
      expect(end).toBeGreaterThan(start);
      const section = h.slice(start, end);
      // Drop the EQ plot, whose curves and readout depend on the side; keep
      // the elements before it.
      const eq = section.indexOf('class="spv-eq');
      return eq < 0 ? section : section.slice(0, eq);
    };
    const tags = (s: string) => (s.match(/<[a-z0-9]+(?: (?:class|role|id)="[^"]*")*/g) ?? []).join(" ");
    const settingsShape = (h: string) => (h.match(/<(?:div|dt|dd) class="spv-set[^"]*"|<dd(?: class="(?:span)")?>|<dd class="front">/g) ?? []).length;
    for (const current of ["a", "b"] as const) {
      fixture.state.status = { ...fixture.state.status!, ab: abStatus({ current }) };
      const shapes = (["a", "b"] as const).map((inspect) => {
        resetPathMemory();
        rememberPath({ inspect });
        const h = html();
        expect(h).not.toContain("spv-hint");
        expect(h).not.toContain("Inspecting ");
        expect(h).toContain(`Hearing ${current.toUpperCase()}`);
        expect(h).toContain(`Changes what this panel shows. Playback stays on ${current.toUpperCase()}.`);
        expect(h).toMatch(new RegExp(`aria-pressed="true"[^>]*title="Show side ${inspect.toUpperCase()} in front`));
        expect(h.match(/class="spv-set-head"/g)?.length).toBe(1);
        expect(h.match(/<span class="front">[AB]<\/span>/g)).toEqual([`<span class="front">${inspect.toUpperCase()}</span>`]);
        return { head: tags(head(h)), settings: settingsShape(h) };
      });
      expect(shapes[1]).toEqual(shapes[0]);
    }
  });

  it("shows the settings, not live claims, with a status from before a reconnect", () => {
    fixture.state.statusEpoch = 2;
    const h = html();
    expect(h).toContain("Showing the settings, not what plays.");
    expect(h).not.toContain("Hearing A");
    expect(h).toContain("The curves show once the engine reports its processing rate");
    expect(h).toContain("Changes what this panel shows. Playback does not change.");
    expect(h).not.toContain("Playback stays on");
  });

  it("masks the details while the daemon runs a blind test", () => {
    fixture.state.status = { ...fixture.state.status!, ab: abStatus({ blind: true, current: null }) };
    const h = html();
    expect(h).toContain("Blind test running");
    expect(h).toContain("Stage details stay hidden until it ends");
    expect(h).not.toContain("aria-valuetext");
    expect(h).not.toContain("Hearing");
    expect(h).not.toContain("spv-inspect-desc");
    expect(h).not.toContain("Playback stays");
  });

  it("marks the chain as skipped on Direct", () => {
    fixture.state.status = { ...fixture.state.status!, active_sink: "direct" };
    const h = html();
    expect(h).toContain("Playing through Audivane Direct");
    expect(h.match(/class="spv-mark muted">Not in Direct/g)?.length).toBe(10);
  });
});
