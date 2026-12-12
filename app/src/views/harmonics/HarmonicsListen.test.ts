import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { beforeEach, expect, it, vi } from "vitest";
import { MockDaemon } from "../../api/mock/mock";
import { MOCK_HARMONICS_SYSTEMS } from "../../api/mock/mockHarmonics";
import type { HarmonicsConfig, HarmonicsVolumePosition } from "../../api/generated";
import { configFromSystem } from "../../lib/effects";
import { fmtDb } from "../../lib/format";
import { configFromPath, pathFromConfig, type Amplifier } from "../../lib/harmonics/harmonicsDevices";
import { capturePin, controlOffsets, deviceOwner, placementChange } from "../../lib/harmonics/listen";
import { withVolumePosition } from "../../lib/harmonics/signalPath";
import type { AppState, VolumeDraft } from "../../store/store";
import type { Edit } from "./HarmonicsEdit";
import { fitText, fitVerified, HarmonicsListen, inspectorElement, listenSelection, playbackNote } from "./HarmonicsListen";
import { createPinStore, listenPin } from "./HarmonicsListenPin";
import { PlacementNotice, placementNote, raiseText, usePlacement, type Placement, type PlacementMove } from "./HarmonicsPlacement";

type Fixture = Pick<AppState, "status" | "config" | "volumeDraft" | "volumeFresh" | "connEpoch" | "stageErrors">;
const fixture = vi.hoisted(() => ({ state: {} as Fixture, writes: [] as string[], stage: null as HarmonicsConfig | null }));
vi.mock("../../store/store", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../store/store")>()),
  useApp: (select: (s: Fixture) => unknown) => select(fixture.state),
  store: () => ({
    volumeView(): { level: VolumeDraft } | null {
      const s = fixture.state;
      if (!s.volumeFresh || !s.status?.volume?.instance) return null;
      if (s.volumeDraft) return { level: s.volumeDraft };
      const v = s.status.volume;
      return { level: { volume_db: v.volume_db, balance_db: v.balance_db, muted: v.muted } };
    },
    beginVolumeGesture() {
      fixture.writes.push("gesture");
      return null;
    },
    setVolume() {
      fixture.writes.push("volume");
    },
    harmonicsFitSources() {
      fixture.writes.push("fit");
      return Promise.resolve({});
    },
    subscribe: () => () => undefined,
    getState: () => fixture.state,
    stage: () => fixture.stage,
  }),
}));

const cfg = (id: string): HarmonicsConfig => configFromSystem(MOCK_HARMONICS_SYSTEMS.find((s) => s.id === id)!, true);
const twoPre: HarmonicsConfig = {
  ...cfg("tube_preamps_class_a"),
  amp_gain: "plus3",
  devices: cfg("tube_preamps_class_a").devices.map((d) => d.kind !== "amplifier" ? d
    : d.id === "first_preamp" ? { ...d, trim_db: -6 } : d.id === "second_preamp" ? { ...d, trim_db: -10 } : d),
};

let edits: Parameters<Edit>[0][] = [];
const edit: Edit = (fn) => { edits.push(fn); };
const noPlacement: Placement = { move: () => undefined, note: null, dismiss: () => undefined };

beforeEach(() => {
  const status = new MockDaemon().status();
  fixture.state = {
    status: { ...status, active_sink: "dsp", dsp_enabled: true, ab: null, volume: { ...status.volume!, volume_db: -20, muted: false, instance: "i", revision: 1 } },
    config: null, volumeDraft: null, volumeFresh: true, connEpoch: 3, stageErrors: {},
  };
  fixture.writes = [];
  fixture.stage = twoPre;
  edits = [];
  listenPin.set(null);
});

function render(config: HarmonicsConfig, over: Partial<Parameters<typeof HarmonicsListen>[0]> = {}): string {
  return renderToStaticMarkup(createElement(HarmonicsListen, {
    stage: config, path: pathFromConfig(config)!, presets: [], circuitPresets: [], disabled: false, pending: false, blind: false,
    edit, end: () => undefined, sel: "source", setSel: () => undefined, placement: noPlacement, editParts: () => undefined,
    generation: { current: 0 }, latest: () => config, ...over,
  }));
}

const rowLabels = (html: string) => [...html.matchAll(/<button[^>]*class="hl-row[^"]*"[^>]*aria-label="([^"]*)"/g)].map((m) => m[1]);

it("shows each device's control offset in signal order, Main and gain counted once", () => {
  const html = render(twoPre);
  const rows = rowLabels(html);
  expect(rows).toHaveLength(3);
  expect(rows[0]).toContain(`offset ${fmtDb(-23, 1)} dB`);
  expect(rows[1]).toContain(`offset ${fmtDb(-33, 1)} dB`);
  expect(rows[2]).toContain(`offset ${fmtDb(-33, 1)} dB`);
  expect(rows.every((r) => r.includes("Follows the volume"))).toBe(true);
  // The final amplifier is selected by default; only it takes Tab.
  expect(html).toMatch(/class="hl-row"[^>]*aria-pressed="true"[^>]*aria-label="[^"]*Power amp/);
  const rowTabs = [...html.matchAll(/<button[^>]*class="hl-row[^"]*"[^>]*>/g)].map((m) => /tabindex="0"/.test(m[0]));
  expect(rowTabs).toEqual([false, false, true]);
  expect(html).toContain("Amp gain");
  expect(html).toContain('aria-label="Source: Virtual DAC, Main and gain here, offset ' + fmtDb(-17, 1) + ' dB"');
});

it("explains an inactive trim where the volume replaces it", () => {
  const there = withVolumePosition(twoPre, { kind: "device", device: "second_preamp" });
  const html = render(there, { sel: "dev:second_preamp" });
  const rows = rowLabels(html);
  expect(rows[0]).toContain("Holds its drive");
  expect(rows[1]).toContain("Volume pot here");
  expect(rows[1]).toContain(`Trim ${fmtDb(-10, 1)} dB inactive`);
  expect(html).toContain("The volume turns this pot, so its stored trim");
  // Its trim is not editable while it is the volume; the first preamp's would be.
  expect(html).not.toContain('id="hl-trim-second_preamp"');
  expect(render(there, { sel: "dev:first_preamp" })).toContain('id="hl-trim-first_preamp"');
});

it("blanks values that need Main while Main is unknown, and refuses to pin", () => {
  fixture.state.volumeFresh = false;
  const html = render(twoPre);
  expect(rowLabels(html)[2]).toContain("offset unknown");
  expect(html).toContain("Main volume is unknown, so offsets that include it are blank.");
  expect(html).toMatch(/<button[^>]*disabled=""[^>]*title="Main volume is not known yet."[^>]*>Pin for comparison/);
  // After Harmonics nothing in the path depends on Main.
  expect(rowLabels(render(withVolumePosition(twoPre, { kind: "after_harmonics" })))[2]).toContain(`offset ${fmtDb(-13, 1)} dB`);
});

it("labels a change that has not applied yet and waits for it before pinning", () => {
  const html = render(twoPre, { pending: true });
  expect(html).toContain("Not yet applied");
  expect(html).toMatch(/disabled=""[^>]*title="Wait for the last change to apply."/);
  fixture.state.volumeDraft = { volume_db: -18, balance_db: 0, muted: false };
  expect(render(twoPre)).toMatch(/disabled=""[^>]*title="Wait for the volume to settle."/);
});

it("says when Harmonics is not what plays, except during a blind test", () => {
  fixture.state.status = { ...fixture.state.status!, active_sink: "direct" };
  expect(render(twoPre)).toContain("Playing on Direct: Harmonics is not in playback.");
  expect(render(twoPre, { blind: true })).not.toContain("Direct");
  expect(playbackNote({ on: true, direct: false, dspOff: false, bPlaying: true, blind: false })).toBe("Side B is playing. Listen shows side A.");
  expect(playbackNote({ on: true, direct: false, dspOff: true, bPlaying: false, blind: false })).toMatch(/DSP is off/);
  expect(playbackNote({ on: true, direct: false, dspOff: false, bPlaying: true, blind: true })).toBeNull();
  // Off is a setting, not a live cue: it shows in a blind test too.
  expect(playbackNote({ on: false, direct: false, dspOff: false, bPlaying: false, blind: true })).toMatch(/Harmonics is off/);
  // The clip mark on the volume hides in a blind test.
  fixture.state.status = { ...fixture.state.status!, volume: { ...fixture.state.status!.volume!, amp_clip_db: -8 } };
  expect(render(twoPre)).toContain("fine-mark");
  expect(render(twoPre, { blind: true })).not.toContain("fine-mark");
});

it("draws the pin as markers only, for this connection and path", () => {
  const path = pathFromConfig(twoPre)!;
  listenPin.set(capturePin(twoPre, path, -20, false, 3));
  const moved = withVolumePosition(twoPre, { kind: "device", device: "second_preamp" });
  const html = render(moved);
  expect(html).toContain("Pinned: Main");
  expect(rowLabels(html)[2]).toContain(`pinned ${fmtDb(-33, 1)} dB`);
  expect(html).toContain("<em ");
  expect(html).toContain("Clear pin");
  // Rendering and pinning never write: no edit, no volume change.
  expect(edits).toHaveLength(0);
  expect(fixture.writes).toEqual([]);
  // Another connection: the pin no longer compares.
  fixture.state.connEpoch = 4;
  expect(render(moved)).not.toContain("Pinned: Main");
});

it("hides the amp gain without a playback amplifier, and keeps recording out of the volume", () => {
  const tape = cfg("tape_mastering");
  const html = render(tape);
  expect(html).not.toContain("Amp gain");
  expect(rowLabels(html)[0]).toContain("Fixed, part of the record");
  expect(html).toContain("Recording devices play at the record");
  // No device pot for tape in the position list.
  expect(html).not.toMatch(/<option value="device:tape"/);
  expect(listenSelection(pathFromConfig(tape)!, "source")).toBe(0);
});

it("states fit status for the selected model, with accuracy only for a verified current fit", () => {
  const power = pathFromConfig(twoPre)!.devices[2];
  if (power.kind !== "amplifier") throw new Error("fixture");
  const accuracy = { settled: true, magnitude_db: 24.14, phase_deg: 93.6 };
  const fit = { ...(power.approximation?.circuit_fit ?? {}), source_hash: "h", accuracy } as never;
  const fitted: Amplifier = { ...power, active_model: "circuit", approximation: { ...power.approximation!, circuit_fit: fit } };
  const edited: Amplifier = { ...fitted, approximation: { ...fitted.approximation!, circuit_fit: { ...fitted.approximation!.circuit_fit!, edited: true } } };
  expect(fitText(fitted, undefined)).toBe("Circuit model selected. The stored fit is not verified yet.");
  expect(fitText(fitted, "other")).toMatch(/earlier circuit or load/);
  expect(fitText(fitted, "h")).toBe("Circuit model selected. The stored fit matches this circuit.");
  expect(fitText({ ...edited, active_model: "approximation" }, "h")).toMatch(/no longer applies/);
  // Numbers only for the fit of this circuit and load: unknown, stale or edited fits show none.
  expect(fitVerified(fitted, undefined)).toBe(false);
  expect(fitVerified(fitted, "other")).toBe(false);
  expect(fitVerified(fitted, "h")).toBe(true);
  expect(fitVerified(edited, "h")).toBe(false);
  // Rendered before the fit hashes arrive: wording without numbers, and no claim about what plays.
  const config: HarmonicsConfig = {
    ...twoPre,
    devices: twoPre.devices.map((d) => d.id === "power" && d.kind === "amplifier" ? { ...d, active_model: "circuit", approximation: fitted.approximation } : d),
  };
  const html = render(config);
  expect(html).toContain("Circuit model selected. The stored fit is not verified yet.");
  expect(html).not.toContain("24.14");
  expect(html).not.toMatch(/model playing/);
});

/** An inspector element for path device `index` of `config`, owned by generation `gen.at` and checked against `live`. */
function inspectorOf(config: HarmonicsConfig, index: number, gen: { at: number; now: number }, live: { config: HarmonicsConfig }) {
  const path = pathFromConfig(config)!;
  const offsets = controlOffsets(path, { kind: "digital" }, config.amp_gain ?? "unity");
  return inspectorElement({
    stage: config, path, position: { kind: "digital" }, index, name: "", row: offsets.rows[index], master: -20, pin: null, disabled: false,
    end: () => undefined, fit: { sources: undefined } as never, next: "", edit, editParts: () => undefined,
    generation: gen.at, generationNow: () => gen.now,
    ownerNow: (id) => deviceOwner(live.config, pathFromConfig(live.config), id),
  });
}

const trimsOf = (config: HarmonicsConfig) => Object.fromEntries(config.devices.flatMap((d) => d.kind === "amplifier" ? [[d.id, d.trim_db ?? 0]] : []));

it("keys the inspector by device and binds its callbacks to that device", () => {
  const gen = { at: 0, now: 0 };
  const live = { config: twoPre };
  const first = inspectorOf(twoPre, 0, gen, live);
  const second = inspectorOf(twoPre, 1, gen, live);
  expect(first.key).not.toBe(second.key);
  // A wheel burst on the first preamp's trim that settles after the second is selected (FineSlider commits through the
  // unmounting inspector's own callback): the commit lands on the first preamp only.
  second.props.setTrim(-3, "commit", -10);
  first.props.setTrim(-12, "commit", -6);
  expect(trimsOf(edits.reduce((c, fn) => fn(c), twoPre))).toMatchObject({ first_preamp: -12, second_preamp: -3, power: 0 });
  // A queued trim for a device that is gone by the time it lands changes nothing.
  const path = pathFromConfig(twoPre)!;
  const gone = configFromPath({ ...path, devices: path.devices.filter((d) => d.id !== "first_preamp") }, twoPre);
  expect(edits[1](gone)).toBe(gone);
});

it("keeps a valid trim gesture working step by step, and never overwrites a trim it did not set", () => {
  const gen = { at: 0, now: 0 };
  const live = { config: twoPre };
  const el = inspectorOf(twoPre, 0, gen, live);
  // A drag from -6 dB: each step replaces the last; the release repeats the last value.
  el.props.setTrim(-7, "drag", -6);
  el.props.setTrim(-8, "drag", -7);
  el.props.setTrim(-8, "commit", -8);
  expect(edits).toHaveLength(3);
  expect(trimsOf(edits.reduce((c, fn) => fn(c), twoPre)).first_preamp).toBe(-8);
  // Steps applied again (a draft, then the flush on the engine's config) give the same result.
  const once = edits.reduce((c, fn) => fn(c), twoPre);
  expect(trimsOf(edits.reduce((c, fn) => fn(c), once)).first_preamp).toBe(-8);
  // Someone else set -20 dB meanwhile: a late step from this gesture leaves it.
  const other = { ...twoPre, devices: twoPre.devices.map((d) => d.id === "first_preamp" && d.kind === "amplifier" ? { ...d, trim_db: -20 } : d) };
  expect(edits[1](other)).toBe(other);
});

it("keeps a gesture on its own system when another system has a device with the same id", () => {
  const classA = cfg("class_a_ss_amp");
  const classB = cfg("class_ab_ss_amp");
  expect(pathFromConfig(classA)!.devices.map((d) => d.id)).toEqual(["power"]);
  expect(pathFromConfig(classB)!.devices.map((d) => d.id)).toEqual(["power"]);
  const gen = { at: 0, now: 0 };
  const live = { config: classA };
  const onA = inspectorOf(classA, 0, gen, live);
  // Same id, another system: another inspector (React remounts it, so FineSlider's unmount commit goes to the old one).
  expect(onA.key).not.toBe(inspectorOf(classB, 0, { at: 0, now: 0 }, { config: classB }).key);

  // A wheel step on A's power amp is queued, then system B loads before the burst's 350 ms pause.
  onA.props.setTrim(-1.5, "drag", 0);
  expect(edits).toHaveLength(1);
  gen.now = 1;
  live.config = classB;
  // The pause timer and the unmount commit fire through A's callbacks: nothing is queued.
  onA.props.setTrim(-1.5, "commit", -1.5);
  onA.props.setTrim(-2, "drag", -1.5);
  onA.props.setModel("approximation");
  expect(edits).toHaveLength(1);
  // The step already queued lands on B's config (the engine's, after the load): B is untouched.
  expect(edits[0](classB)).toBe(classB);

  // B arriving by preset (no generation change): the owner differs, so late callbacks and queued steps still do nothing.
  edits = [];
  const viaPreset = { at: 0, now: 0 };
  const presetLive = { config: classA };
  const onA2 = inspectorOf(classA, 0, viaPreset, presetLive);
  onA2.props.setTrim(-1, "drag", 0);
  presetLive.config = classB;
  onA2.props.setTrim(-1, "commit", -1);
  expect(edits).toHaveLength(1);
  expect(edits[0](classB)).toBe(classB);

  // A reloaded (reset to system): same owner and trim, but a new generation, so the old gesture is over.
  edits = [];
  const reset = { at: 0, now: 0 };
  const resetLive = { config: classA };
  const onA3 = inspectorOf(classA, 0, reset, resetLive);
  onA3.props.setTrim(-1, "drag", 0);
  reset.now = 1;
  onA3.props.setTrim(-1, "commit", -1);
  expect(edits).toHaveLength(1);
  expect(edits[0](classA)).toBe(classA);
  // A fresh inspector on the reloaded system works.
  const fresh = inspectorOf(classA, 0, { at: 1, now: 1 }, resetLive);
  fresh.props.setTrim(-4, "commit", 0);
  expect(trimsOf(edits[1](classA)).power).toBe(-4);
});

/** Renders `usePlacement` once and hands it out (its move is then called outside render). */
function placementFor(latest: HarmonicsConfig, master: number | null): Placement {
  let out: Placement | undefined;
  function Probe() {
    out = usePlacement({ stage: latest, latest: () => latest, edit, main: { db: master, pending: false }, coverage: () => null, learnedDb: 0, nameOf: (d) => d.id ?? "" });
    return null;
  }
  renderToStaticMarkup(createElement(Probe));
  return out!;
}

it("moves the volume in one guarded edit, refusing moves the path cannot play", () => {
  const p = placementFor(twoPre, -20);
  expect(p.move({ kind: "device", device: "gone" })).toMatch(/no longer in the path/);
  expect(p.move({ kind: "digital" })).toBeUndefined();
  expect(edits).toHaveLength(0);
  const to: HarmonicsVolumePosition = { kind: "device", device: "second_preamp" };
  expect(p.move(to)).toBeUndefined();
  expect(edits).toHaveLength(1);
  expect(edits[0](twoPre).volume_position).toEqual(to);
  // Applied to a newer path without that preamp, the queued edit changes nothing.
  const path = pathFromConfig(twoPre)!;
  const without = configFromPath({ ...path, devices: path.devices.filter((d) => d.id !== "second_preamp") }, twoPre);
  expect(edits[0](without)).toBe(without);
  // Nothing touched the volume.
  expect(fixture.writes).toEqual([]);
});

it("warns after a move that raises the final amplifier's control offset, with no confirmation", () => {
  const coverage = { learnedDb: 2.5, before: true, after: false };
  const change = placementChange(pathFromConfig(twoPre)!, twoPre, { kind: "device", device: "second_preamp" }, -20, coverage);
  const names = { 0: "Preamp 1", 1: "Preamp 2", 2: "Class A amp" };
  expect(raiseText(change, names)).toBe(`Control offset at Class A amp rises by ${fmtDb(10, 1)} dB. This is a control sum, not a measured level. Main volume was not changed.`);
  const html = renderToStaticMarkup(createElement(PlacementNotice, { placement: { ...noPlacement, note: { change, names } } }));
  expect(html).toContain('class="notice harm-place-note warn"');
  expect(html).toContain(`Preamp 2 trim ${fmtDb(-10, 1)} dB is inactive while the volume sits there.`);
  expect(html).toContain("DAC headroom 2.5 dB is now a cut at any volume.");
  expect(html).not.toMatch(/[Ll]ouder/);
  expect(html.match(/<button/g)).toHaveLength(1);
  expect(html).toContain(">Dismiss<");
  // A passive pot skips the first preamp's -6 dB trim: +6 dB at the amp.
  expect(raiseText(placementChange(pathFromConfig(twoPre)!, twoPre, { kind: "pot" }, -20), names)).toMatch(/rises by \+6\.0 dB/);
  const unknown = placementChange(pathFromConfig(twoPre)!, twoPre, { kind: "after_harmonics" }, null);
  expect(raiseText(unknown, names)).toMatch(/cannot be calculated/);
});

it("recomputes a Main-dependent note from Main as shown, and marks a pending Main", () => {
  const to: HarmonicsVolumePosition = { kind: "after_harmonics" };
  const moved: PlacementMove = { before: twoPre, to, names: { 2: "Class A amp" }, coverage: { learnedDb: 0, before: null, after: null } };
  const after = withVolumePosition(twoPre, to);
  // Moved with an optimistic Main of -30 dB still on its way.
  const pending = placementNote(moved, after, { db: -30, pending: true })!;
  expect(pending.change.raiseDb).toBe(30);
  expect(pending.pendingMain).toBe(true);
  expect(renderToStaticMarkup(createElement(PlacementNotice, { placement: { ...noPlacement, note: pending } }))).toContain("not confirmed yet");
  // The write is refused: Main is unknown until the engine answers, then its own level counts.
  expect(placementNote(moved, after, { db: null, pending: false })!.change.raiseDb).toBeNull();
  expect(placementNote(moved, after, { db: -0.2, pending: false })).toBeNull();
  expect(placementNote(moved, after, { db: -6, pending: false })).toMatchObject({ change: { raiseDb: 6, warn: true }, pendingMain: false });
  // Once the volume is elsewhere the note goes.
  expect(placementNote(moved, twoPre, { db: -6, pending: false })).toBeNull();
  // A move that does not depend on Main never reads as pending.
  const device: PlacementMove = { ...moved, to: { kind: "device", device: "second_preamp" } };
  expect(placementNote(device, withVolumePosition(twoPre, device.to), { db: -30, pending: true })!.pendingMain).toBe(false);
});

it("labels a pending Main volume in Listen", () => {
  fixture.state.volumeDraft = { volume_db: -18, balance_db: 0, muted: false };
  const html = render(twoPre);
  expect(html).toContain(">Pending<");
  expect(html).toContain("Main volume change pending");
});

it("clears the pin while Listen is not shown: another system or preset, topology, load or a reconnect", () => {
  let snapshot = { config: twoPre, epoch: 1 };
  const listeners = new Set<() => void>();
  let subscribed = 0;
  const source = () => ({
    subscribe(listener: () => void) {
      subscribed++;
      listeners.add(listener);
      return () => { listeners.delete(listener); };
    },
    snapshot: () => ({ ...snapshot, token: [snapshot.config, snapshot.epoch] }),
  });
  const pins = createPinStore(source);
  const update = (next: Partial<typeof snapshot>) => {
    snapshot = { ...snapshot, ...next };
    for (const l of [...listeners]) l();
  };
  const pinA = () => capturePin(twoPre, pathFromConfig(twoPre)!, -20, false, 1);
  pins.set(pinA());
  expect(subscribed).toBe(1);
  // Settings that only move the markers keep it.
  update({ config: withVolumePosition(twoPre, { kind: "pot" }) });
  expect(pins.get()).not.toBeNull();
  // Load system B by preset, then A again: the pin is gone and stays gone.
  update({ config: cfg("tube_pre_ss_power") });
  expect(pins.get()).toBeNull();
  expect(listeners.size).toBe(0);
  update({ config: twoPre });
  expect(pins.get()).toBeNull();
  // A load change, a removed device and a reconnect each clear it too.
  const path = pathFromConfig(twoPre)!;
  for (const next of [
    { config: configFromPath({ ...path, termination: { kind: "speaker", load: { kind: "resistor", ohm: 4 } } }, twoPre) },
    { config: configFromPath({ ...path, devices: path.devices.filter((d) => d.id !== "first_preamp") }, twoPre) },
    { epoch: 2 },
  ]) {
    snapshot = { config: twoPre, epoch: 1 };
    pins.set(pinA());
    expect(pins.get()).not.toBeNull();
    update(next);
    expect(pins.get()).toBeNull();
  }
});
