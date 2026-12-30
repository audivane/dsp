import { expect, it } from "vitest";
import { MOCK_HARMONICS_SYSTEMS } from "../../api/mock/mockHarmonics";
import type { HarmonicsSystem } from "../../api/generated";
import { configFromSystem, loadsOf, stageModified } from "../effects";
import { pathFromConfig } from "./harmonicsDevices";
import {
  clipPointText, dacHeadroomText, DEFAULT_POT, headroomCovered, loadCalibrationText, driveFollows, potOf, potPosition, stripGroups, withDevicePot, withVolumePosition,
} from "./signalPath";

const system = (id: string): HarmonicsSystem => MOCK_HARMONICS_SYSTEMS.find((s) => s.id === id)!;
const path = (id: string) => pathFromConfig(system(id).config)!;
const loadImpedance = (s: HarmonicsSystem["config"]) => s.devices.find((d) => d.kind === "load")!.inputs[0].impedance;

it("groups the strip: recording first, then preamps and the power amp", () => {
  expect(stripGroups(path("set_amp"))).toEqual({ recording: [], chain: [0], hasPower: true, addPreAt: 0 });
  expect(stripGroups(path("tube_pre_ss_power"))).toEqual({ recording: [], chain: [0, 1], hasPower: true, addPreAt: 1 });
  expect(stripGroups(path("tape_then_tubes"))).toEqual({ recording: [0], chain: [1], hasPower: true, addPreAt: 1 });
  // A line stage alone: no power amp, a new preamp goes at the end.
  expect(stripGroups(path("tube_output_stage"))).toEqual({ recording: [], chain: [0], hasPower: false, addPreAt: 1 });
});

it("loads the Vintage stack with the tube line stage ahead of the classic Lin power amp", () => {
  const stack = path("tube_pre_vintage_ss_power");
  expect(stripGroups(stack)).toEqual({ recording: [], chain: [0, 1], hasPower: true, addPreAt: 1 });
  expect(stack.devices).toMatchObject([
    { circuit: { model: { kind: "line_stage" } } },
    { circuit: { model: { kind: "ss_feedback", front_end: "vintage" } } },
  ]);
});

it("knows which devices follow the volume in each position", () => {
  const p = path("tube_pre_ss_power");
  const pre = p.devices[0].id!;
  expect([0, 1].map((i) => driveFollows(p, { kind: "digital" }, i))).toEqual([true, true]);
  expect([0, 1].map((i) => driveFollows(p, { kind: "device", device: "power" }, i))).toEqual([false, true]);
  expect([0, 1].map((i) => driveFollows(p, { kind: "device", device: pre }, i))).toEqual([true, true]);
  expect([0, 1].map((i) => driveFollows(p, { kind: "after_harmonics" }, i))).toEqual([false, false]);
  // Tape is part of the record: it never follows.
  expect(driveFollows(path("tape_then_tubes"), { kind: "digital" }, 0)).toBe(false);
});

it("sets the volume position, leaving the default out", () => {
  const c = withVolumePosition(system("set_amp").config, { kind: "pot" });
  expect(c.volume_position).toEqual({ kind: "pot" });
  expect("volume_position" in withVolumePosition(c, { kind: "digital" })).toBe(false);
});

it("leaves a pot's default value and taper out", () => {
  expect(potOf(undefined)).toEqual(DEFAULT_POT);
  expect(potOf({ ohm: 10_000 })).toEqual({ ohm: 10_000, taper: "log" });
  expect(potPosition(DEFAULT_POT)).toEqual({ kind: "pot" });
  expect(potPosition({ ohm: 50_000, taper: "linear" })).toEqual({ kind: "pot", ohm: 50_000, taper: "linear" });
  const amp = { kind: "amplifier", pot: { ohm: 10_000 } };
  expect(withDevicePot(amp, DEFAULT_POT)).toEqual({ kind: "amplifier" });
  expect(withDevicePot(amp, { ohm: 250_000, taper: "log" })).toEqual({ kind: "amplifier", pot: { ohm: 250_000 } });
  expect(withDevicePot(amp, { ohm: 250_000, taper: "linear" }).pot).toEqual({ ohm: 250_000, taper: "linear" });
});

it("keeps the load in use across systems unless the system carries one", () => {
  const set = system("set_amp");
  const mine = configFromSystem(set);
  const planar = { ...mine, devices: mine.devices.map((d) => (d.kind === "load" ? { ...d, inputs: [{ ...d.inputs[0], impedance: { kind: "archetype" as const, id: "headphone_planar" } }] } : d)) };
  const ab = system("class_ab_ss_amp");
  const next = configFromSystem(ab, true, loadsOf(planar));
  expect(loadImpedance(next)).toEqual({ kind: "archetype", id: "headphone_planar" });
  expect(stageModified(next, ab)).toBe(false);
  expect(stageModified({ ...next, dc_block: !next.dc_block }, ab)).toBe(true);
  const carrying = { ...ab, carries_load: true };
  expect(loadImpedance(configFromSystem(carrying, true, loadsOf(planar)))).toEqual(loadImpedance(ab.config));
});

it("words the clip point and the DAC headroom", () => {
  expect(clipPointText(-3.04, { kind: "digital" })).toEqual({ value: "−3.0 dB", sub: "on the volume" });
  expect(clipPointText(1.2, { kind: "digital" }).value).toBe("Above the top");
  expect(clipPointText(undefined, { kind: "pot" }).value).toBe("-");
  const probe = { status: "no_crossing" as const, channels: 2, rate_hz: 48000 };
  expect(clipPointText(undefined, { kind: "digital" }, probe).value).toBe("No crossing");
  expect(clipPointText(-1, { kind: "digital" }, { ...probe, status: "unavailable" }).value).toBe("-");
  const upstream = { ...probe, upstream_compression_db: 5.834 };
  expect(clipPointText(undefined, { kind: "device", device: "power" }, upstream).value).toBe("Upstream");
  expect(clipPointText(-1, { kind: "device", device: "power" }, { ...upstream, status: "crossing" }).value).toBe("Upstream");
  expect(clipPointText(-3, { kind: "after_harmonics" }).sub).toBe("volume after the amp");
  expect(dacHeadroomText(0, -10)).toBeNull();
  expect(dacHeadroomText(1.5, -10)).toBe("DAC headroom 1.5 dB, given back");
  expect(dacHeadroomText(1.5, -0.5)).toBe("DAC headroom 1.5 dB, 0.5 given back");
  expect(dacHeadroomText(1.5, 0)).toBe("DAC headroom 1.5 dB, none given back");
  expect(dacHeadroomText(1.5, -10, false)).toBe("DAC headroom 1.5 dB, cut at any volume");
});

it("words the load calibration", () => {
  expect(loadCalibrationText(null)).toBeNull();
  expect(loadCalibrationText({ load_calibration_db: -0.32, load_calibration_pending: false })).toBe("Load calibration −0.3 dB");
  expect(loadCalibrationText({ load_calibration_db: -0.3, load_calibration_pending: true })).toBe("Load calibration measuring");
});

it("knows where the volume covers the DAC headroom", () => {
  const harmonics = system("set_amp").config;
  expect(headroomCovered([{ harmonics: undefined }])).toBe(true);
  expect(headroomCovered([{ harmonics }])).toBe(true);
  expect(headroomCovered([{ harmonics: { ...harmonics, enabled: false, volume_position: { kind: "pot" } } }])).toBe(true);
  const pot = { harmonics: { ...harmonics, volume_position: { kind: "pot" as const } } };
  expect(headroomCovered([pot])).toBe(false);
  // An A/B pair with one such side cuts both.
  expect(headroomCovered([{ harmonics: undefined }, pot])).toBe(false);
});
