// The engine's bounds for the volume settings (control-plane.md, "Volume,
// balance, and mute"), checked before anything is sent so the message sits
// beside the field it is about.

import type { VolumeConfig, VolumeStatus } from "../../api/types";
import type { SliderMark } from "../../components/FineSlider";
import { fmtDb } from "../format";

export type VolumeSettings = Omit<VolumeConfig, "volume_db" | "balance_db" | "muted">;
export type VolumeField = "ceiling" | "rise" | "stream";

export const VOLUME_BOUNDS = {
  ceiling: { min: -120, max: 0 },
  rise: { min: 0, max: 1000 },
  stream: { min: -120, max: 0 },
} as const;

const inRange = (v: number | null, f: VolumeField) => v === null || (Number.isFinite(v) && v >= VOLUME_BOUNDS[f].min && v <= VOLUME_BOUNDS[f].max);

/** The message for one field's value, or null. */
export function volumeFieldProblem(field: VolumeField, v: number | null): string | null {
  const { min, max } = VOLUME_BOUNDS[field];
  if (field === "rise" && v === null) return `Enter ${min} to ${max} dB/s.`;
  if (!inRange(v, field)) return field === "rise" ? `Must be ${min} to ${max} dB/s.` : `Must be ${min} to ${max} dB.`;
  return null;
}

/** The first field the engine would refuse, with why, or null. */
export function volumeSettingsProblem(v: VolumeSettings): { field: VolumeField; text: string } | null {
  const checks: [VolumeField, number | null][] = [
    ["ceiling", v.max_volume_db],
    ["rise", v.guard.max_rise_db_per_s],
    ["stream", v.guard.stream_max_db],
  ];
  for (const [field, value] of checks) {
    const text = volumeFieldProblem(field, value);
    if (text) return { field, text };
  }
  return null;
}

/** The rise rate "No rise limit" goes back to when nothing was remembered, dB/s. */
export const DEFAULT_RISE_DB_PER_S = 6;

/**
 * The guard with the rise limit turned off (`max_rise_db_per_s` 0: only the
 * caps apply) or back on at `restore` (the last non-zero rate, else 6 dB/s).
 */
export function guardRiseLimit<G extends { max_rise_db_per_s: number }>(guard: G, limited: boolean, restore: number | null): G {
  if (!limited) return { ...guard, max_rise_db_per_s: 0 };
  if (guard.max_rise_db_per_s > 0) return guard;
  const r = restore !== null && Number.isFinite(restore) && restore > 0 && restore <= VOLUME_BOUNDS.rise.max ? restore : DEFAULT_RISE_DB_PER_S;
  return { ...guard, max_rise_db_per_s: r };
}

/** The volume slider's marker where the playing Harmonics amp starts to
 *  clip (the selected A/B side's), from the engine's measurement of the
 *  built path with its Gain. Informational: nothing stops the volume. */
export function clipMarks(v: Pick<VolumeStatus, "amp_clip_db"> | null | undefined): SliderMark[] | undefined {
  const db = v?.amp_clip_db;
  if (db === undefined || db === null || !Number.isFinite(db)) return undefined;
  return [
    {
      db,
      over: true,
      title: `The amp clips above here (${fmtDb(db, 1)} dB): from this volume up, a full-scale recording drives the amp in Circuit Lab into clipping at its current Gain. Moves with Gain, the A/B side's level and the learned DAC headroom where the volume does not cover it.`,
    },
  ];
}

/** The DAC's own playback switch is off: nothing plays until it is turned on in the system mixer. */
export function hardwareMuteText(v: Pick<VolumeStatus, "hardware_muted"> | null | undefined): string | null {
  return v?.hardware_muted ? "The DAC's own mute is on, so nothing plays. Turn it on in your system mixer (Audivane never changes the DAC's mute)." : null;
}
