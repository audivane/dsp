// The Harmonics page's signal path as the strip shows it: Recording, the
// Source (virtual DAC), preamps, the power amp and the load, where the volume
// sits among them, and the load kept across system presets.

import type { ChainConfig, HarmonicsConfig, LoadCalibrationStatus, HarmonicsPot, HarmonicsPotTaper, HarmonicsVolumePosition } from "../../api/generated";
import { fmtDb } from "../format";
import { isRecording, type HarmonicsPath } from "./harmonicsDevices";

type Device = HarmonicsPath["devices"][number];

/** What a device is in the strip: a recording device, a line-level gain device, a speaker-level amp, or a load box. */
export type SlotRole = "recording" | "preamp" | "power" | "loadbox";

export function slotRole(device: Device): SlotRole {
  if (device.kind === "load_box") return "loadbox";
  if (isRecording(device)) return "recording";
  return device.output.level === "speaker" ? "power" : "preamp";
}

export const ROLE_NAME: Record<SlotRole, string> = {
  recording: "Recording",
  preamp: "Preamp",
  power: "Power amp",
  loadbox: "Load box",
};

/** The strip's groups: recording devices (they lead the path), then the rest in signal order. */
export function stripGroups(path: HarmonicsPath): { recording: number[]; chain: number[]; hasPower: boolean; addPreAt: number } {
  const recording: number[] = [];
  const chain: number[] = [];
  path.devices.forEach((device, index) => (slotRole(device) === "recording" && chain.length === 0 ? recording : chain).push(index));
  const firstPower = chain.find((index) => slotRole(path.devices[index]) === "power");
  return {
    recording,
    chain,
    hasPower: firstPower !== undefined,
    // A new preamp goes right before the first power amp, or at the end of the path.
    addPreAt: firstPower ?? path.devices.length,
  };
}

/** The volume position, the default (digital) spelled out. */
export function volumePosition(config: Pick<HarmonicsConfig, "volume_position">): HarmonicsVolumePosition {
  return config.volume_position ?? { kind: "digital" };
}

/** The config with the volume at `position` (digital, the default, is left out). */
export function withVolumePosition(config: HarmonicsConfig, position: HarmonicsVolumePosition): HarmonicsConfig {
  const { volume_position: _old, ...rest } = config;
  void _old;
  return position.kind === "digital" ? rest : { ...rest, volume_position: position };
}

/**
 * Whether a device's drive follows the volume: every gain device after the
 * volume point does (digital and the passive pot sit before them all), a
 * recording device never does, and nothing does with the volume after Harmonics.
 */
export function driveFollows(path: HarmonicsPath, position: HarmonicsVolumePosition, index: number): boolean {
  const device = path.devices[index];
  if (!device || slotRole(device) === "recording") return false;
  if (position.kind === "after_harmonics") return false;
  if (position.kind === "device") {
    const at = path.devices.findIndex((d) => d.id === position.device);
    return at >= 0 && index >= at;
  }
  return true;
}

/** A pot's track range, ohms (the engine's `HARMONICS_POT_OHM_RANGE`). */
export const POT_OHM_MIN = 1_000;
export const POT_OHM_MAX = 1_000_000;

/** A real pot spelled out: the default is 100 kΩ log. */
export type Pot = { ohm: number; taper: HarmonicsPotTaper };
export const DEFAULT_POT: Pot = { ohm: 100_000, taper: "log" };

export function potOf(pot: { ohm?: number; taper?: HarmonicsPotTaper } | undefined): Pot {
  return { ohm: pot?.ohm ?? DEFAULT_POT.ohm, taper: pot?.taper ?? DEFAULT_POT.taper };
}

/** A device with its own pot set, left out at the default. */
export function withDevicePot<T extends { pot?: HarmonicsPot }>(device: T, pot: Pot): T {
  const { pot: _old, ...rest } = device;
  void _old;
  if (pot.ohm === DEFAULT_POT.ohm && pot.taper === DEFAULT_POT.taper) return rest as T;
  return { ...rest, pot: pot.taper === DEFAULT_POT.taper ? { ohm: pot.ohm } : { ohm: pot.ohm, taper: pot.taper } } as T;
}

/** The passive pot position, its default value and taper left out. */
export function potPosition(pot: Pot): HarmonicsVolumePosition {
  return {
    kind: "pot",
    ...(pot.ohm !== DEFAULT_POT.ohm ? { ohm: pot.ohm } : {}),
    ...(pot.taper !== DEFAULT_POT.taper ? { taper: pot.taper } : {}),
  };
}

/** Gain devices whose own pot can be the volume (amplifiers, not recording devices), as indices. */
export function potDevices(path: HarmonicsPath): number[] {
  return path.devices.flatMap((device, index) => {
    const role = slotRole(device);
    return device.id && (role === "preamp" || role === "power") ? [index] : [];
  });
}

/** One line for where the volume sits. */
export function positionText(position: HarmonicsVolumePosition, deviceName?: string): string {
  switch (position.kind) {
    case "digital":
      return "Digital, before Harmonics";
    case "pot":
      return "Passive pot";
    case "device":
      return deviceName ? `${deviceName}'s own pot` : "A device's own pot";
    case "after_harmonics":
      return "After Harmonics";
  }
}

/** How far up the engine's clip probe turns the knob, dB (its margin plus a step): no clip by then reads as none on the volume. */
export const CLIP_PROBE_TOP_DB = 3;

/**
 * The readout for the clip point on the volume, from the engine's
 * measurement (dB on the knob). A measured readout without a clip means the
 * amp did not compress up to the probe's top: it does not clip on the volume.
 */
export function clipPointText(clipDb: number | null | undefined, position: HarmonicsVolumePosition, measured = clipDb != null): { value: string; sub: string } {
  if (position.kind === "after_harmonics") return { value: "Fixed drive", sub: "volume after the amp" };
  if (!measured) return { value: "-", sub: "not measured" };
  if (clipDb == null || !Number.isFinite(clipDb)) return { value: "Above the top", sub: `no clip up to +${CLIP_PROBE_TOP_DB} dB on the volume` };
  if (clipDb > 0) return { value: "Above the top", sub: `${fmtDb(clipDb, 1)} dB on the volume` };
  return { value: `${fmtDb(clipDb, 1)} dB`, sub: "on the volume" };
}

/**
 * Whether the volume covers the virtual DAC headroom on the chains playing
 * (side A, and side B with A/B on). It does where it sits before the virtual
 * DAC: without Harmonics, or with the Harmonics volume digital. At a pot, a
 * device's pot or after Harmonics the headroom is a cut that stays whatever
 * the volume, and an A/B pair with such a side cuts both sides alike.
 */
export function headroomCovered(chains: readonly (Pick<ChainConfig, "harmonics"> | null | undefined)[]): boolean {
  return chains.every((chain) => {
    const harmonics = chain?.harmonics;
    return !harmonics?.enabled || volumePosition(harmonics).kind === "digital";
  });
}

/**
 * The virtual DAC headroom under the volume bar: what the music asked for
 * (`learned`) and, where the volume covers it (`covered`), how much of it the
 * volume gives back at `volumeDb` (all of it once the volume is at least that
 * far down); elsewhere a cut at any volume. Null while nothing is learned.
 */
export function dacHeadroomText(learnedDb: number | null | undefined, volumeDb: number | null, covered = true): string | null {
  if (learnedDb == null || !(learnedDb > 0.05)) return null;
  const learned = Math.round(learnedDb * 10) / 10;
  if (!covered) return `DAC headroom ${learned.toFixed(1)} dB, cut at any volume`;
  const back = volumeDb === null ? 0 : Math.min(learned, Math.max(0, -volumeDb));
  const text = `DAC headroom ${learned.toFixed(1)} dB`;
  if (back >= learned - 0.05) return `${text}, given back`;
  if (back < 0.05) return `${text}, none given back`;
  return `${text}, ${back.toFixed(1)} given back`;
}

/** The output calibration for the load in use, small under the level readout: its gain, or "measuring" while pending. */
export function loadCalibrationText(cal: LoadCalibrationStatus | null | undefined): string | null {
  if (!cal) return null;
  if (cal.load_calibration_pending) return "Load calibration measuring";
  return `Load calibration ${fmtDb(cal.load_calibration_db, 1)} dB`;
}
