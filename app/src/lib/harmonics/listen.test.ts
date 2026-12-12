import { expect, it } from "vitest";
import { MOCK_HARMONICS_SYSTEMS } from "../../api/mock/mockHarmonics";
import type { HarmonicsConfig, HarmonicsSystem, HarmonicsVolumePosition } from "../../api/generated";
import { configFromSystem } from "../effects";
import { configFromPath, pathFromConfig, type Amplifier, type HarmonicsPath } from "./harmonicsDevices";
import { MockDaemon } from "../../api/mock/mock";
import type { AbConfig } from "../../api/generated";
import {
  capturePin, controlOffsets, coverageWith, livePin, movedConfig, offsetScale, pinBlocked, pinMatches, placementChange, placementNoteworthy, placementProblem, RAISE_WARN_DB, sumDb,
} from "./listen";
import { withVolumePosition } from "./signalPath";

const system = (id: string): HarmonicsSystem => MOCK_HARMONICS_SYSTEMS.find((s) => s.id === id)!;
const cfg = (id: string): HarmonicsConfig => configFromSystem(system(id), true);
const pathOf = (config: HarmonicsConfig): HarmonicsPath => pathFromConfig(config)!;

/** `config` with each listed device's trim set. */
function withTrims(config: HarmonicsConfig, trims: Record<string, number>): HarmonicsConfig {
  return {
    ...config,
    devices: config.devices.map((d) => d.kind === "amplifier" && d.id in trims ? { ...d, trim_db: trims[d.id] } : d),
  };
}

const DIGITAL: HarmonicsVolumePosition = { kind: "digital" };
const POT: HarmonicsVolumePosition = { kind: "pot" };
const AFTER: HarmonicsVolumePosition = { kind: "after_harmonics" };
const at = (device: string): HarmonicsVolumePosition => ({ kind: "device", device });

/** Every row's offset in dB with Main at `master`, by device id, the Source and the load. */
function sums(config: HarmonicsConfig, position: HarmonicsVolumePosition, master: number | null) {
  const path = pathOf(config);
  const o = controlOffsets(path, position, config.amp_gain ?? "unity");
  return {
    source: sumDb(o.source, master),
    load: sumDb(o.load, master),
    ...Object.fromEntries(o.rows.map((r) => [r.id, sumDb(r.sum, master)])),
  };
}

// Two tube preamps into a Class A amp, trims -6 and -10 dB, gain +3 dB, Main -20 dB.
const twoPre = { ...withTrims(cfg("tube_preamps_class_a"), { first_preamp: -6, second_preamp: -10 }), amp_gain: "plus3" as const };

it("counts Main and gain at the Source with a digital volume, and every trim once", () => {
  expect(sums(twoPre, DIGITAL, -20)).toEqual({ source: -17, first_preamp: -23, second_preamp: -33, power: -33, load: -33 });
  const o = controlOffsets(pathOf(twoPre), DIGITAL, "plus3");
  expect(o.rows.map((r) => r.drive)).toEqual(["follows", "follows", "follows"]);
  expect(o.finalAmp).toBe(2);
});

it("skips the first playback device's trim behind a passive pot, like the engine", () => {
  expect(sums(twoPre, POT, -20)).toEqual({ source: 0, first_preamp: -17, second_preamp: -27, power: -27, load: -27 });
  const first = controlOffsets(pathOf(twoPre), POT, "plus3").rows[0];
  expect(first.trim).toEqual({ kind: "skipped", db: -6, by: "pot" });
});

it("replaces a device's trim with the volume at its own pot; earlier devices hold", () => {
  expect(sums(twoPre, at("second_preamp"), -20)).toEqual({ source: 0, first_preamp: -6, second_preamp: -23, power: -23, load: -23 });
  const rows = controlOffsets(pathOf(twoPre), at("second_preamp"), "plus3").rows;
  expect(rows.map((r) => r.drive)).toEqual(["holds", "volume", "follows"]);
  expect(rows[1].trim).toEqual({ kind: "skipped", db: -10, by: "device" });
  expect(rows[0].trim).toEqual({ kind: "active", db: -6 });
});

it("after Harmonics keeps the gain at the Source and Main out of every row", () => {
  expect(sums(twoPre, AFTER, -20)).toEqual({ source: 3, first_preamp: -3, second_preamp: -13, power: -13, load: -13 });
  const o = controlOffsets(pathOf(twoPre), AFTER, "plus3");
  expect(o.after).toBe(true);
  expect(o.rows.every((r) => r.drive === "holds" && !r.sum.master)).toBe(true);
  // Unknown Main blanks nothing here.
  expect(sums(twoPre, AFTER, null).power).toBe(-13);
});

it("blanks only the values that depend on an unknown Main", () => {
  expect(sums(twoPre, at("second_preamp"), null)).toEqual({ source: 0, first_preamp: -6, second_preamp: null, power: null, load: null });
});

it("keeps recording devices fixed before the Source", () => {
  const tape = withTrims(cfg("tape_then_tubes"), { power: -4 });
  for (const position of [DIGITAL, POT, AFTER, at("power")]) {
    const o = controlOffsets(pathOf(tape), position, "plus6");
    expect(o.rows[0]).toMatchObject({ role: "recording", drive: "recording", sum: { fixed: 0, master: false }, trim: { kind: "none" } });
  }
  // The passive pot lands on the power amp (the first playback device): its trim is skipped.
  expect(sums(tape, POT, -10)).toEqual({ source: 0, tape: 0, power: -10, load: -10 });
  expect(sums(tape, DIGITAL, -10)).toEqual({ source: -10, tape: 0, power: -14, load: -14 });
});

it("puts a passive pot before the load when only tape plays", () => {
  const tape = cfg("tape_mastering");
  const o = controlOffsets(pathOf(tape), POT, "unity");
  expect(o.knob).toBe("load");
  expect(o.finalAmp).toBeUndefined();
  expect(sums(tape, POT, -12)).toEqual({ source: 0, tape: 0, load: -12 });
  expect(placementProblem(pathOf(tape).devices, at("tape"))).toMatch(/preamp or power amp/);
});

it("ignores the playing model: mixed Circuit and Approximation sum alike", () => {
  const mixed: HarmonicsConfig = {
    ...twoPre,
    devices: twoPre.devices.map((d) => d.id === "first_preamp" && d.kind === "amplifier" ? { ...d, active_model: "approximation" } : d),
  };
  expect(pathOf(mixed).devices[0]).toMatchObject({ active_model: "approximation" });
  for (const position of [DIGITAL, POT, AFTER, at("first_preamp"), at("second_preamp"), at("power")]) {
    expect(sums(mixed, position, -20)).toEqual(sums(twoPre, position, -20));
  }
});

it("carries the sum through a load box and leaves its pad out", () => {
  const base = pathOf(cfg("tube_pre_ss_power"));
  const [preamp, power] = base.devices as Amplifier[];
  const path: HarmonicsPath = {
    ...base,
    devices: [
      { ...preamp, trim_db: -3 }, power,
      { kind: "load_box", id: "box", load: { kind: "resistor", ohm: 8 }, pad_db: 20, output: { id: "out", level: "line", nominal_peak_v: 2.83, impedance_ohm: 0 } },
      { ...preamp, id: "after_box", trim_db: -2 },
    ],
    termination: { kind: "line", impedance_ohm: 100_000 },
  };
  const config = configFromPath(path, cfg("tube_pre_ss_power"));
  expect(pathOf(config).devices.map((d) => d.id)).toEqual(["preamp", "power", "box", "after_box"]);
  expect(sums(config, DIGITAL, -10)).toMatchObject({ preamp: -13, power: -13, box: -13, after_box: -15 });
  expect(controlOffsets(pathOf(config), DIGITAL).finalAmp).toBe(3);
});

it("warns from a 0.5 dB rise at the final amplifier, and not below", () => {
  const move = (trim: number) => placementChange(pathOf(withTrims(twoPre, { second_preamp: trim })), withTrims(twoPre, { second_preamp: trim }), at("second_preamp"), -20);
  // The second preamp's trim stops applying at its own pot: the power amp rises by its size.
  expect(move(-10)).toMatchObject({ amp: 2, raiseDb: 10, warn: true });
  expect(move(-RAISE_WARN_DB)).toMatchObject({ raiseDb: 0.5, warn: true });
  expect(move(-0.4)).toMatchObject({ warn: false });
  expect(move(-0.4).raiseDb).toBeCloseTo(0.4, 9);
  // Moving back lowers it: no warning, the trim applies again.
  const there = withVolumePosition(twoPre, at("second_preamp"));
  const back = placementChange(pathOf(there), there, DIGITAL, -20);
  expect(back).toMatchObject({ raiseDb: -10, warn: false, trims: [{ id: "second_preamp", db: -10, now: "applies" }] });
});

it("needs Main to rate a move into or out of the volume's reach", () => {
  // After Harmonics takes Main out of the amp's sum: with Main at -20 dB that is 20 dB louder.
  expect(placementChange(pathOf(twoPre), twoPre, AFTER, -20)).toMatchObject({ raiseDb: 20, warn: true });
  expect(placementChange(pathOf(twoPre), twoPre, AFTER, 0)).toMatchObject({ raiseDb: 0, warn: false });
  // Unknown Main: the change cannot be calculated, so it warns.
  expect(placementChange(pathOf(twoPre), twoPre, AFTER, null)).toMatchObject({ raiseDb: null, warn: true });
  // Digital to pot keeps Main in the sum: no Main needed (the first trim drops out: +6 dB).
  expect(placementChange(pathOf(twoPre), twoPre, POT, null)).toMatchObject({ raiseDb: 6, warn: true });
});

it("lists trims that change, and a headroom change only when both sides' coverage is known", () => {
  const known = (before: boolean | null, after: boolean | null, learnedDb = 3.2) => ({ learnedDb, before, after });
  const change = placementChange(pathOf(twoPre), twoPre, POT, -20, known(true, false));
  expect(change.trims).toEqual([{ index: 0, id: "first_preamp", db: -6, now: "skipped" }]);
  expect(change.headroom).toEqual({ learnedDb: 3.2, now: "cut" });
  const pot = withVolumePosition(twoPre, POT);
  expect(placementChange(pathOf(pot), pot, DIGITAL, -20, known(false, true)).headroom).toEqual({ learnedDb: 3.2, now: "covered" });
  // Nothing learned, coverage unknown or unchanged, or no coverage given: no headroom line.
  expect(placementChange(pathOf(twoPre), twoPre, POT, -20, known(true, false, 0)).headroom).toBeNull();
  expect(placementChange(pathOf(twoPre), twoPre, POT, -20, known(true, null)).headroom).toBeNull();
  expect(placementChange(pathOf(pot), pot, DIGITAL, -20, known(false, false)).headroom).toBeNull();
  expect(placementChange(pathOf(twoPre), twoPre, POT, -20).headroom).toBeNull();
});

it("covers the DAC headroom only when every playing side has the volume before the virtual DAC", () => {
  const chain = new MockDaemon().config.chain;
  const pot = withVolumePosition(twoPre, POT);
  const ab = (patch: unknown): AbConfig => ({ b: { patch: patch as never }, level: "analytic", headroom: "auto" } as unknown as AbConfig);
  // A alone: digital covers, a pot does not, Harmonics off covers.
  expect(coverageWith(chain, null, false, twoPre)).toBe(true);
  expect(coverageWith(chain, null, false, pot)).toBe(false);
  expect(coverageWith(chain, null, false, { ...pot, enabled: false })).toBe(true);
  // B inherits A's Harmonics: it follows A's move.
  expect(coverageWith(chain, ab({}), true, twoPre)).toBe(true);
  expect(coverageWith(chain, ab({}), true, pot)).toBe(false);
  // B keeps its own pot Harmonics: digital on A still leaves a cut, so moving A changes nothing to claim.
  const bPot = ab({ harmonics: pot });
  expect(coverageWith(chain, bPot, true, twoPre)).toBe(false);
  expect(coverageWith(chain, bPot, true, pot)).toBe(false);
  // A/B off ignores B; no config or no A/B config: unknown.
  expect(coverageWith(chain, bPot, false, twoPre)).toBe(true);
  expect(coverageWith(null, null, false, twoPre)).toBeNull();
  expect(coverageWith(chain, null, true, twoPre)).toBeNull();
});

it("says when a move's change depends on Main", () => {
  expect(placementChange(pathOf(twoPre), twoPre, AFTER, -20).masterDependent).toBe(true);
  expect(placementChange(pathOf(twoPre), twoPre, POT, -20).masterDependent).toBe(false);
  expect(placementChange(pathOf(twoPre), twoPre, at("second_preamp"), -20).masterDependent).toBe(false);
});

it("is quiet about zero trims", () => {
  // A zero trim that starts or stops applying is not worth a line.
  const plain = cfg("tube_preamps_class_a");
  const quiet = placementChange(pathOf(plain), plain, POT, -20);
  expect(quiet.trims).toEqual([]);
  expect(placementNoteworthy(quiet)).toBe(false);
});

it("covers every placement of every built-in system without double counting", () => {
  for (const s of MOCK_HARMONICS_SYSTEMS) {
    const config = { ...configFromSystem(s, true), amp_gain: "plus6" as const };
    const trimmed: HarmonicsConfig = {
      ...config,
      devices: config.devices.map((d, i) => d.kind === "amplifier" ? { ...d, trim_db: -(i + 1) } : d),
    };
    const path = pathOf(trimmed);
    const positions = [DIGITAL, POT, AFTER, ...path.devices.flatMap((d) => d.id ? [at(d.id)] : [])];
    for (const position of positions) {
      if (placementProblem(path.devices, position)) continue;
      const o = controlOffsets(path, position, "plus6");
      // Main enters at most once, and the gain with it (or alone at the Source after Harmonics).
      const counted = o.rows.filter((r) => r.trim.kind === "skipped");
      expect(counted.length).toBeLessThanOrEqual(1);
      const active = o.rows.reduce((sum, r) => sum + (r.trim.kind === "active" ? r.trim.db : 0), 0);
      const end = sumDb(o.load, 0)!;
      expect(end).toBeCloseTo(active + 6, 9);
    }
  }
});

it("rejects moves the wiring cannot play, and re-checks inside a queued edit", () => {
  // A line stage coupled to a regulated triode amp shares its solver: different rates only work with the knob between them.
  const pre = pathOf(cfg("tube_pre_ss_power")).devices[0] as Amplifier;
  const amp = pathOf(cfg("set_amp")).devices[0] as Amplifier;
  const model = amp.circuit!.model;
  if (model.kind !== "se_triode" || pre.circuit?.model.kind !== "line_stage") throw new Error("fixture");
  const preModel = pre.circuit.model;
  const coupled: HarmonicsPath = {
    ...pathOf(cfg("set_amp")),
    devices: [
      { ...pre, circuit: { ...pre.circuit, model: { ...preModel, follower: undefined, supply: { kind: "regulated" } as never, load: { kind: "resistor", ohm: 100_000 } as never } } },
      { ...amp, circuit: { ...amp.circuit!, model: { ...model, supply: { kind: "regulated" } as never }, solver_rate: "high" } },
    ],
  };
  const there = configFromPath(coupled, withVolumePosition(cfg("set_amp"), at("power")));
  const devices = pathOf(there).devices;
  expect(placementProblem(devices, at("power"))).toBeUndefined();
  expect(placementProblem(devices, DIGITAL)).toMatch(/same solver rate/);
  expect(placementProblem(devices, at("gone"))).toMatch(/no longer in the path/);
  // The move is refused on the path it lands on: a stale move leaves the config as it is.
  expect(movedConfig(there, DIGITAL, pathOf(there))).toBe(there);
  const plain = cfg("tube_preamps_class_a");
  const removed = configFromPath({ ...pathOf(plain), devices: pathOf(plain).devices.filter((d) => d.id !== "second_preamp") }, plain);
  expect(movedConfig(removed, at("second_preamp"), pathOf(removed))).toBe(removed);
  expect(movedConfig(plain, at("second_preamp"), pathOf(plain)).volume_position).toEqual(at("second_preamp"));
  expect(movedConfig(withVolumePosition(plain, POT), DIGITAL, pathOf(plain)).volume_position).toBeUndefined();
});

it("pins settled controls only, and drops the pin on another system, topology, load or connection", () => {
  expect(pinBlocked({ master: null, settled: true, draft: false, path: true })).toMatch(/not known/);
  expect(pinBlocked({ master: -20, settled: false, draft: false, path: true })).toMatch(/settle/);
  expect(pinBlocked({ master: -20, settled: true, draft: true, path: true })).toMatch(/apply/);
  expect(pinBlocked({ master: -20, settled: true, draft: false, path: true })).toBeUndefined();

  const path = pathOf(twoPre);
  const pin = capturePin(twoPre, path, -20, false, 4);
  expect(pin).toMatchObject({ master: -20, gain: "plus3", position: DIGITAL, source: -17, load: -33 });
  expect(pin.devices.second_preamp).toEqual({ model: "circuit", trim: { kind: "active", db: -10 }, sum: -33 });
  expect(livePin(pin, twoPre, path, 4)).toBe(pin);
  expect(pinMatches(pin, twoPre, path, -20)).toBe(true);
  // Settings that only move the markers keep the pin.
  const moved = withVolumePosition(withTrims(twoPre, { first_preamp: -3 }), at("power"));
  expect(livePin(pin, moved, pathOf(moved), 4)).toBe(pin);
  expect(pinMatches(pin, moved, pathOf(moved), -20)).toBe(false);
  expect(pinMatches(pin, twoPre, path, -19)).toBe(false);
  const otherModel = { ...twoPre, devices: twoPre.devices.map((d) => d.id === "power" && d.kind === "amplifier" ? { ...d, active_model: "approximation" as const } : d) };
  expect(livePin(pin, otherModel, pathOf(otherModel), 4)).toBe(pin);
  expect(pinMatches(pin, otherModel, pathOf(otherModel), -20)).toBe(false);
  // A reconnect, another load, another topology or another system clears it.
  expect(livePin(pin, twoPre, path, 5)).toBeNull();
  const speaker = { ...path, termination: { kind: "speaker" as const, load: { kind: "resistor" as const, ohm: 4 } } };
  const reloaded = configFromPath(speaker, twoPre);
  expect(livePin(pin, reloaded, pathOf(reloaded), 4)).toBeNull();
  const fewer = configFromPath({ ...path, devices: path.devices.filter((d) => d.id !== "first_preamp") }, twoPre);
  expect(livePin(pin, fewer, pathOf(fewer), 4)).toBeNull();
  const other = { ...twoPre, system: "tube_pre_ss_power" };
  expect(livePin(pin, other, pathOf(other), 4)).toBeNull();
  expect(livePin(pin, twoPre, undefined, 4)).toBeNull();
});

it("draws one signed scale for every value, 0 included", () => {
  expect(offsetScale([-17, -33, null])).toEqual({ min: -36, max: 0, ticks: [-36, -30, -24, -18, -12, -6, 0] });
  expect(offsetScale([3, -13])).toEqual({ min: -18, max: 6, ticks: [-18, -12, -6, 0, 6] });
  expect(offsetScale([])).toEqual({ min: -12, max: 0, ticks: [-12, -6, 0] });
  expect(offsetScale([-80]).ticks).toEqual([-84, -72, -60, -48, -36, -24, -12, 0]);
});
