// Harmonics Listen: the control offsets along the path, the placement check
// shared by Listen and Edit, and the comparison pin. Pure: no store, no I/O.
//
// A control offset is the sum of the controls in front of a device's input,
// in dB: the Main volume, the amp's gain switch and the devices' trims,
// each counted once, the way the engine wires them
// (crates/dsp-core/src/harmonics/wiring.rs, `Path::trim_at` and `build`):
// - Digital: Main and the gain at the Source.
// - Passive pot: Main and the gain right before the first playback device;
//   that device's trim is skipped (the pot sits where its trim would).
// - A device's own pot: Main and the gain at that device instead of its
//   trim. Devices before it keep their drive.
// - After Harmonics: the gain at the Source; Main turns down after the path.
// Recording devices (tape) play before the Source at the record's level and
// never take a trim. Sensitivity, pads, loading, circuit gain, matching and
// headroom are not part of the sum.

import type { AbConfig, AmpGain, ChainConfig, HarmonicsConfig, HarmonicsVolumePosition } from "../../api/generated";
import { chainB } from "../ab/abPatch";
import { deepEqual } from "../chain";
import { isRecording, knobIndex, wiringProblem, type Amplifier, type HarmonicsPath, type PathDevice } from "./harmonicsDevices";
import { headroomCovered, slotRole, volumePosition, type SlotRole } from "./signalPath";

export const AMP_GAIN_DB: Record<AmpGain, number> = { unity: 0, plus3: 3, plus6: 6 };

/** A placement change that raises the final amplifier's control sum by this much or more warns. */
export const RAISE_WARN_DB = 0.5;

/** A control sum: fixed dB, plus the Main volume when `master`. */
export type ControlSum = { fixed: number; master: boolean };

/** How a device's drive relates to the volume. */
export type Drive = "recording" | "holds" | "volume" | "follows";

/** A device's stored trim and whether it plays. */
export type TrimState =
  | { kind: "active"; db: number }
  | { kind: "skipped"; db: number; by: "pot" | "device" }
  | { kind: "none" };

export type OffsetRow = {
  index: number;
  id: string | undefined;
  role: SlotRole;
  sum: ControlSum;
  drive: Drive;
  trim: TrimState;
};

export type Offsets = {
  /** At the Source (virtual DAC), after the recording devices. */
  source: ControlSum;
  rows: OffsetRow[];
  /** At the load's input. */
  load: ControlSum;
  /** Main turns down after the path (`after_harmonics`). */
  after: boolean;
  /** Where Main and the gain enter: the Source, a device row, the load, after the path, or nowhere (a pot on a missing device). */
  knob: "source" | "load" | "after" | "missing" | number;
  /** Row index of the last playback amplifier (the final amplifier), if any. */
  finalAmp: number | undefined;
};

const ZERO: ControlSum = { fixed: 0, master: false };
const add = (sum: ControlSum, db: number, master = false): ControlSum => ({ fixed: sum.fixed + db, master: sum.master || master });

/** A playback amplifier: one whose own pot can be the volume. */
export function isPlaybackAmp(device: PathDevice): device is Amplifier {
  return device.kind === "amplifier" && !isRecording(device);
}

/** The control offsets of `path` with the volume at `position` and the gain switch at `gain`. */
export function controlOffsets(path: HarmonicsPath, position: HarmonicsVolumePosition, gain: AmpGain = "unity"): Offsets {
  const gainDb = AMP_GAIN_DB[gain];
  const { devices } = path;
  const at = knobIndex(devices, position);
  const after = position.kind === "after_harmonics";
  // The engine's knob for a passive pot with no playback device sits right before the load.
  const knob: Offsets["knob"] = position.kind === "digital" ? "source" : after ? "after"
    : at !== undefined ? at : position.kind === "pot" ? "load" : "missing";
  let sum = ZERO;
  let source = ZERO;
  let sourceDone = false;
  const enterSource = () => {
    if (sourceDone) return;
    sourceDone = true;
    if (knob === "source") sum = add(sum, gainDb, true);
    else if (after) sum = add(sum, gainDb);
    source = sum;
  };
  const rows: OffsetRow[] = devices.map((device, index) => {
    const role = slotRole(device);
    if (role === "recording") return { index, id: device.id, role, sum: ZERO, drive: "recording", trim: { kind: "none" } };
    enterSource();
    if (device.kind === "load_box") {
      return { index, id: device.id, role, sum, drive: rowDrive(knob, index), trim: { kind: "none" } };
    }
    const stored = device.trim_db ?? 0;
    let trim: TrimState;
    if (knob === index) {
      sum = add(sum, gainDb, true);
      trim = { kind: "skipped", db: stored, by: position.kind === "pot" ? "pot" : "device" };
    } else {
      sum = add(sum, stored);
      trim = { kind: "active", db: stored };
    }
    return { index, id: device.id, role, sum, drive: knob === index && position.kind === "device" ? "volume" : rowDrive(knob, index), trim };
  });
  enterSource();
  const load = knob === "load" ? add(sum, gainDb, true) : sum;
  const playback = rows.filter((row) => row.role === "preamp" || row.role === "power");
  return { source, rows, load, after, knob, finalAmp: playback.at(-1)?.index };
}

function rowDrive(knob: Offsets["knob"], index: number): Drive {
  if (knob === "source") return "follows";
  if (typeof knob === "number") return index >= knob ? "follows" : "holds";
  return "holds";
}

/** A sum in dB with Main at `master`; null when it counts Main and Main is unknown. */
export function sumDb(sum: ControlSum, master: number | null): number | null {
  if (!sum.master) return sum.fixed;
  return master === null ? null : sum.fixed + master;
}

/** Why the volume cannot sit at `position` in this device list: a missing or unplayable pot, or wiring it would break. */
export function placementProblem(devices: readonly PathDevice[], position: HarmonicsVolumePosition): string | undefined {
  if (position.kind === "device") {
    const device = devices.find((d) => d.id === position.device);
    if (!device) return "That device is no longer in the path.";
    if (!isPlaybackAmp(device)) return "Only a preamp or power amp has its own pot.";
  }
  return wiringProblem(devices, knobIndex(devices, position));
}

/** `config` with the volume moved to `position`, or unchanged when the move is no longer valid on it (a queued edit on a newer path). */
export function movedConfig(config: HarmonicsConfig, position: HarmonicsVolumePosition, path: HarmonicsPath | undefined): HarmonicsConfig {
  if (!path || placementProblem(path.devices, position)) return config;
  const { volume_position: _old, ...rest } = config;
  void _old;
  return position.kind === "digital" ? rest : { ...rest, volume_position: position };
}

export type TrimChange = { index: number; id: string | undefined; db: number; now: "applies" | "skipped" };

export type PlacementChange = {
  from: HarmonicsVolumePosition;
  to: HarmonicsVolumePosition;
  /** The final amplifier's row index. */
  amp: number | undefined;
  /** Its control sum after minus before, dB; null when that depends on an unknown Main volume. */
  raiseDb: number | null;
  /** The move takes Main into or out of that sum: the change depends on Main's level. */
  masterDependent: boolean;
  /** Raised by at least `RAISE_WARN_DB`, or by an amount that cannot be known. */
  warn: boolean;
  /** Nonzero stored trims that start or stop playing. */
  trims: TrimChange[];
  /** The learned virtual DAC headroom: a cut at any volume now, or given back by the volume now. */
  headroom: { learnedDb: number; now: "cut" | "covered" } | null;
};

/**
 * Whether the volume covers the virtual DAC headroom on every chain that
 * plays, before and after the move (`headroomCovered` over side A and, with
 * A/B on, side B); null where that is not known. Only then can a headroom
 * change be stated.
 */
export type HeadroomCoverage = { learnedDb: number; before: boolean | null; after: boolean | null };

/**
 * What moving the volume from where `config` has it to `to` does to the
 * control sums: the change at the final amplifier, trims that start or stop
 * applying, and (with headroom learned and coverage known on both sides)
 * whether the volume still covers the virtual DAC headroom. `master`: Main
 * in dB, null while unknown.
 */
export function placementChange(path: HarmonicsPath, config: HarmonicsConfig, to: HarmonicsVolumePosition, master: number | null, coverage?: HeadroomCoverage): PlacementChange {
  const from = volumePosition(config);
  const gain = config.amp_gain ?? "unity";
  const before = controlOffsets(path, from, gain);
  const after = controlOffsets(path, to, gain);
  const amp = after.finalAmp;
  let raiseDb: number | null = null;
  let masterDependent = false;
  if (amp !== undefined) {
    const a = before.rows[amp].sum;
    const b = after.rows[amp].sum;
    masterDependent = a.master !== b.master;
    raiseDb = !masterDependent ? b.fixed - a.fixed : master === null ? null : sumDb(b, master)! - sumDb(a, master)!;
  }
  const warn = amp !== undefined && (raiseDb === null || raiseDb >= RAISE_WARN_DB - 1e-9);
  const trims: TrimChange[] = [];
  after.rows.forEach((row, index) => {
    const was = before.rows[index].trim;
    if (row.trim.kind === was.kind || row.trim.kind === "none" || was.kind === "none") return;
    const db = row.trim.db;
    if (db !== 0) trims.push({ index, id: row.id, db, now: row.trim.kind === "active" ? "applies" : "skipped" });
  });
  const known = coverage && coverage.learnedDb > 0.05 && coverage.before !== null && coverage.after !== null;
  const headroom = known && coverage.before !== coverage.after
    ? { learnedDb: coverage.learnedDb, now: coverage.after ? "covered" as const : "cut" as const } : null;
  return { from, to, amp, raiseDb, masterDependent, warn, trims, headroom };
}

/**
 * Whether the volume covers the DAC headroom with side A's Harmonics at
 * `harmonics`: side A and, with A/B on, side B (which may inherit A's
 * Harmonics) must both have the volume before the virtual DAC. Null
 * without a config to tell.
 */
export function coverageWith(chain: ChainConfig | null | undefined, ab: AbConfig | null | undefined, abOn: boolean, harmonics: HarmonicsConfig): boolean | null {
  if (!chain) return null;
  const a = { ...chain, harmonics };
  if (!abOn) return headroomCovered([a]);
  if (!ab) return null;
  return headroomCovered([a, chainB(ab, a)]);
}

/** Whether a placement change has anything to tell: a warning, a trim change or a headroom change. */
export function placementNoteworthy(change: PlacementChange): boolean {
  return change.warn || change.trims.length > 0 || change.headroom !== null;
}

/**
 * What a pin compares against: the system, the devices in order (kind, role,
 * level) and every load in the path. A change to any of them clears the pin.
 */
export function pinKey(config: HarmonicsConfig, path: HarmonicsPath): string {
  return JSON.stringify([
    config.system ?? null,
    path.devices.map((d) => d.kind === "load_box"
      ? [d.id ?? null, "load_box", d.load, d.pad_db, d.incomingOhm ?? null]
      : [d.id ?? null, slotRole(d), d.output.level, d.input.impedance_ohm, d.incomingOhm ?? null]),
    path.termination,
    path.terminalOhm ?? null,
  ]);
}

/**
 * Who a device is, beyond its id: the system, topology and loads
 * (`pinKey`) and the device's own preset and circuit. Two systems can both
 * have a device called "power"; a gesture begun on one must not land on
 * the other. Null when `id` is not an amplifier in the path.
 */
export function deviceOwner(config: HarmonicsConfig, path: HarmonicsPath | undefined, id: string): string | null {
  const device = path?.devices.find((d) => d.id === id);
  if (!path || device?.kind !== "amplifier") return null;
  return JSON.stringify([pinKey(config, path), id, device.preset ?? null, device.circuit?.model.kind ?? null, !!device.approximation]);
}

/** A short stable hash of `text` (FNV-1a), for keys. */
export function shortHash(text: string): string {
  let h = 0x811c9dc5;
  for (let i = 0; i < text.length; i++) {
    h ^= text.charCodeAt(i);
    h = Math.imul(h, 0x01000193);
  }
  return (h >>> 0).toString(36);
}

export type PinDevice = { model: Amplifier["active_model"] | null; trim: TrimState; sum: number };

/** Settled controls captured for comparison. Read-only: nothing is ever restored from it. */
export type ListenPin = {
  key: string;
  epoch: number;
  master: number;
  muted: boolean;
  position: HarmonicsVolumePosition;
  gain: AmpGain;
  source: number;
  load: number;
  devices: Record<string, PinDevice>;
};

/** Why the controls cannot be pinned now, if they cannot. */
export function pinBlocked(s: { master: number | null; settled: boolean; draft: boolean; path: boolean }): string | undefined {
  if (!s.path) return "This path cannot be shown here.";
  if (s.master === null) return "Main volume is not known yet.";
  if (!s.settled) return "Wait for the volume to settle.";
  if (s.draft) return "Wait for the last change to apply.";
}

export function capturePin(config: HarmonicsConfig, path: HarmonicsPath, master: number, muted: boolean, epoch: number): ListenPin {
  const position = volumePosition(config);
  const gain = config.amp_gain ?? "unity";
  const offsets = controlOffsets(path, position, gain);
  const devices: Record<string, PinDevice> = {};
  for (const row of offsets.rows) {
    const device = path.devices[row.index];
    if (!row.id) continue;
    devices[row.id] = { model: device.kind === "amplifier" ? device.active_model : null, trim: row.trim, sum: sumDb(row.sum, master)! };
  }
  return {
    key: pinKey(config, path), epoch, master, muted, position, gain, devices,
    source: sumDb(offsets.source, master)!, load: sumDb(offsets.load, master)!,
  };
}

/** The pin, if it still compares with this system, topology, loads and connection. */
export function livePin(pin: ListenPin | null, config: HarmonicsConfig, path: HarmonicsPath | undefined, epoch: number): ListenPin | null {
  if (!pin || !path || pin.epoch !== epoch || pin.key !== pinKey(config, path)) return null;
  return pin;
}

/** Whether the current controls equal the pinned ones (nothing to compare). */
export function pinMatches(pin: ListenPin, config: HarmonicsConfig, path: HarmonicsPath, master: number | null): boolean {
  if (master === null || Math.abs(master - pin.master) > 0.005) return false;
  if (!deepEqual(volumePosition(config), pin.position) || (config.amp_gain ?? "unity") !== pin.gain) return false;
  return path.devices.every((device) => {
    if (!device.id) return true;
    const pinned = pin.devices[device.id];
    if (!pinned) return false;
    const trim = device.kind === "amplifier" ? device.trim_db ?? 0 : 0;
    const model = device.kind === "amplifier" ? device.active_model : null;
    return pinned.model === model && (pinned.trim.kind === "none" || pinned.trim.db === trim);
  });
}

/** A round signed scale covering every value, 0 included, in steps of 6 or 12 dB. */
export function offsetScale(values: readonly (number | null)[]): { min: number; max: number; ticks: number[] } {
  const known = values.filter((v): v is number => v !== null && Number.isFinite(v));
  const lo = Math.min(-12, ...known);
  const hi = Math.max(0, ...known);
  const span = hi - lo;
  const step = span > 48 ? 12 : 6;
  // `|| 0`: never a -0 end.
  const min = step * Math.floor(lo / step + 1e-9) || 0;
  const max = step * Math.ceil(hi / step - 1e-9) || 0;
  const ticks: number[] = [];
  for (let t = min; t <= max + 1e-9; t += step) ticks.push(t);
  return { min, max, ticks };
}

/** Where `db` lands on `scale`, 0 to 100. */
export function scalePct(scale: { min: number; max: number }, db: number): number {
  const span = scale.max - scale.min || 1;
  return Math.max(0, Math.min(100, ((db - scale.min) / span) * 100));
}
