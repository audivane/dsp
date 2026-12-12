// What the master volume does to a Harmonics path's readouts.

import type { HarmonicsConfig } from "../../api/types";
import { pathFromConfig } from "./harmonicsDevices";

/**
 * The volume a readout request is keyed on (to the nearest dB, so a drag
 * asks again at most once per dB): the master volume drives every playing
 * path where its volume position puts it, so a path's figures move with
 * it. Null without a path or a volume.
 */
export function readoutVolumeKey(config: HarmonicsConfig, volume: number | null | undefined): number | null {
  if (typeof volume !== "number" || !Number.isFinite(volume)) return null;
  if (!pathFromConfig(config)) return null;
  return Math.round(volume);
}

/**
 * The refresh key of one layer's plot from the engine (the tape layer's
 * loop): the layer, the stage's DC blocker, its volume position and the
 * volume ([`readoutVolumeKey`]).
 */
export function layerPlotKey(stage: HarmonicsConfig, freq: number, volume: number | null | undefined, rate: number | null = null): string {
  return JSON.stringify([stage, freq, readoutVolumeKey(stage, volume), rate]);
}
