import type { HarmonicsClipProbe, HarmonicsClipReadout, HarmonicsConfig } from "../../api/generated";
import { deepEqual } from "../chain";
import { knobIndex, pathFromConfig, playingInputGainDb, wiringProblem, withPlayingInputGainDb } from "./harmonicsDevices";
import { driveFollows, slotRole, upstreamLimited, volumePosition } from "./signalPath";

const roundDb = (db: number) => Math.round(db * 100) / 100;

export function withPostGain(config: HarmonicsConfig, db: number): HarmonicsConfig {
  if (!Number.isFinite(db) || Math.abs(db) > 24) throw new Error("Output compensation would exceed ±24 dB.");
  const { post_gain_db: _gain, ...rest } = config;
  return db === 0 ? rest : { ...rest, post_gain_db: db };
}

function quietGain(probe: HarmonicsClipProbe): number {
  const db = probe.quiet_gain_db;
  if (db == null || !Number.isFinite(db)) throw new Error("Cannot match levels without a quiet reference tone.");
  return db;
}

// Mirror load_cal::system_of and the terminal load used by with_load_of.
// A new reference needs to settle on the playing chain before matching.
function loadReference(config: HarmonicsConfig) {
  const load = config.devices.find(d => d.kind === "load");
  let imported = false;
  const devices = config.devices.map(d => {
    if (d.kind !== "amplifier") return [d.id, d.kind];
    const model = d.circuit?.model;
    const deck = model?.kind === "custom" ? [model.nodes, model.ports,
      model.parts.map(p => [p.id, p.kind, "pins" in p ? p.pins : undefined])] : undefined;
    const hash = d.approximation?.circuit_fit?.source_hash;
    const quick = hash?.startsWith("quick-v1-") ? hash : undefined;
    if (d.import_revision != null || deck || quick) imported = true;
    return [d.id, d.kind, d.import_revision, deck, quick];
  });
  return [config.system, load?.inputs[0]?.impedance, load?.sections,
    imported || !config.system ? [devices, config.edges] : undefined];
}

export type CalibrationReceipt = { config: HarmonicsConfig; context: string };
export function calibrationState(receipt: CalibrationReceipt, context: string,
  installed: HarmonicsConfig | null | undefined, draft: HarmonicsConfig | null | undefined, refused: boolean) {
  if (refused || receipt.context !== context || !deepEqual(receipt.config, draft === undefined ? installed : draft)) return "discard";
  return draft === undefined ? "confirmed" : "pending";
}

/** Only the final result can be installed. All trials run off the playing path. */
export async function calibrateGain(
  candidate: HarmonicsConfig, target: number, matchTo: HarmonicsConfig | undefined, rate: number | undefined,
  measure: (trial: HarmonicsConfig) => Promise<HarmonicsClipReadout>,
): Promise<HarmonicsConfig> {
  const path = pathFromConfig(candidate);
  const index = path?.devices.findLastIndex(d => slotRole(d) === "power") ?? -1;
  const amp = path?.devices[index];
  if (!path || amp?.kind !== "amplifier" || !driveFollows(path, volumePosition(candidate), index)) {
    throw new Error("Place the volume before the final power amp to calibrate it.");
  }
  const probeAt = async (trial: HarmonicsConfig) => {
    const r = await measure({ ...trial, enabled: true, amp_protection: "off" });
    const probe = r.clip_probe;
    rate ||= r.rate_hz;
    if (r.stale || !probe || !rate || rate !== r.rate_hz || rate !== probe.rate_hz || probe.channels !== Math.min(2, path.channels.count)
      || (probe.status !== "crossing" && probe.status !== "no_crossing")) {
      throw new Error("No reliable measurement at the current rate and channel count.");
    }
    return { probe, clip: r.amp_clip_db };
  };
  if (matchTo && matchTo !== candidate && !deepEqual(loadReference(matchTo), loadReference(candidate))) {
    throw new Error("The load calibration reference changed. Let it settle, then calibrate the new path.");
  }
  let reference = matchTo && matchTo !== candidate ? quietGain((await probeAt(matchTo)).probe) : undefined;
  let gain = playingInputGainDb(amp);
  let trial = candidate;
  let previous: number | undefined;
  let step = 6;
  let low = -Infinity, high = Infinity;
  for (let n = 0; n < 10; n++) {
    const { probe, clip } = await probeAt(trial);
    if (upstreamLimited(probe)) throw new Error("Compression before the volume control limits this path. Reduce the upstream drive first.");
    if (matchTo) reference ??= quietGain(probe);

    let next: number;
    if (probe.status === "no_crossing") {
      // A completed sweep with no crossing can need *more* drive. Never
      // infer this from a missing value or a rejected measurement.
      low = gain;
      next = Math.min(40, gain + step);
      step *= 2;
    } else {
      if (clip == null || !Number.isFinite(clip)) throw new Error("The clip measurement was incomplete.");
      const delta = clip - target;
      if (Math.abs(delta) <= 0.15) {
        if (reference == null) return trial;
        return withPostGain(trial, roundDb((trial.post_gain_db ?? 0) + reference - quietGain(probe)));
      }
      // If the last amp has stopped moving the crossing, another stage
      // may be setting it. Do not keep increasing the drive.
      if (previous != null && Math.abs(clip - previous) < 0.05) break;
      previous = clip;
      if (delta > 0) low = gain;
      else high = gain;
      next = gain + delta;
    }
    if (next <= low || next >= high) next = (low + high) / 2;
    next = roundDb(Math.max(-60, Math.min(40, next)));
    if (!Number.isFinite(next) || next === gain) break;
    gain = next;
    // Preserve imported device order, jack IDs and load references. Only
    // the selected amp's active sensitivity changes, even in a trial.
    trial = { ...candidate, devices: candidate.devices.map(d =>
      d.kind === "amplifier" && d.id === amp.id ? withPlayingInputGainDb(d, gain) : d) };
    const updated = pathFromConfig(trial);
    if (!updated) throw new Error("Cannot read the adjusted signal path.");
    const problem = wiringProblem(updated.devices, knobIndex(updated.devices, trial.volume_position));
    if (problem) throw new Error(problem);
  }
  throw new Error("Target out of reach. Check which device compresses first and adjust its drive.");
}
