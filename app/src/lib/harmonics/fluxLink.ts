import type { LayerSettings } from "./harmonicsDevices";
// A flux layer that follows the output stage's transformer: the mirror of
// `audivane_protocol::flux_link` (docs/control-plane.md, flux layers). The
// editor and explainers show the fields the engine runs with.
import type { FluxLayer, OutputStage } from "../../api/types";
import { FLUX_CAL, FLUX_CORNER, FLUX_H3 } from "../effects";
import { coreCornersHz } from "./outputStage";

/** Core size range: the full-power low corner over the bass corner. */
export const FLUX_POWER_RATIO = { min: 1, max: 20 } as const;
/** Default core sizes: a gapped single-ended transformer, an ungapped push-pull one. */
export const FLUX_SINGLE_ENDED_POWER_RATIO = 4.8;
export const FLUX_PUSH_PULL_POWER_RATIO = 6;
/** H3 of a full-power sine at the full-power low corner, dBc (1 %). */
export const FLUX_FULL_POWER_H3_DB = -40;
/** Headroom range: how far 0 dBFS sits below rated power, dB. */
export const FLUX_HEADROOM = { min: 0, max: 30 } as const;
/** dB of H3 per dB of level below a core's knee. */
export const FLUX_H3_DB_PER_DB = 2;

const clamp = (x: number, r: { min: number; max: number }) => Math.min(r.max, Math.max(r.min, x));

/** |P(j f)| of the analog shelf. */
function shelfMag(corner: number, gain: number, f: number): number {
  const lo = corner / gain;
  return Math.sqrt((f * f + corner * corner) / (f * f + lo * lo));
}

/** The small-signal H3 shape |P(f)|³ / |P(3f)|, dB. */
function h3ShapeDb(corner: number, gain: number, f: number): number {
  const p = shelfMag(corner, gain, f);
  return 20 * Math.log10((p * p * p) / shelfMag(corner, gain, 3 * f));
}

/** Whether the stage's output stage has a transformer the layer could follow. */
export function hasTransformer(stage: OutputStage | null | undefined): boolean {
  return !!stage && stage.enabled && stage.low_hz !== null && stage.low_hz !== undefined;
}

/** The bass corner the layer follows (`null`: link off, or no transformer). */
export function followedLowHz(l: FluxLayer, stage: OutputStage | null | undefined): number | null {
  if (!l.follow_output?.enabled || !hasTransformer(stage)) return null;
  return stage!.low_hz!;
}

/** The full-power low corner of a linked layer, Hz (`null`: not linked). */
export function fullPowerHz(l: FluxLayer, stage: OutputStage | null | undefined): number | null {
  const low = followedLowHz(l, stage);
  return low === null ? null : l.follow_output!.power_ratio * low;
}

/**
 * A transformer layer resolved against the stage's core corners, as
 * `FluxLayer::resolved_transformer`: the core turns at `f_core` and reads
 * 1 % THD at rated power at `power_ratio × f_open`, less by the feedback's
 * cut in the source impedance, for a sine `headroom_db` above full scale.
 */
function resolveTransformer(l: FluxLayer, [fCore, fOpen]: [number, number]): FluxLayer {
  const link = l.follow_output!;
  const fp = link.power_ratio * fOpen;
  const cal = clamp(fp, FLUX_CAL);
  const target = FLUX_FULL_POWER_H3_DB + 20 * Math.log10(fCore / fOpen) - 60 * Math.log10(cal / fp);
  return {
    ...l,
    corner_hz: clamp(fCore, FLUX_CORNER),
    target_h3_db: clamp(target, FLUX_H3),
    calibration_hz: cal,
    calibration_level_db: link.headroom_db ?? 0,
    calibration_thd: true,
  };
}

/** The layer the engine runs: its own fields, or derived from the transformer when linked. */
export function resolveFlux(l: FluxLayer, stage: OutputStage | null | undefined): FluxLayer {
  const low = followedLowHz(l, stage);
  if (low === null) return l;
  if (l.transformer) return resolveTransformer(l, coreCornersHz(stage!) ?? [low, low]);
  const gain = Math.pow(10, l.max_boost_db / 20);
  const corner = clamp(low * gain, FLUX_CORNER);
  const fp = l.follow_output!.power_ratio * low;
  const cal = clamp(fp, FLUX_CAL);
  const headroom = l.follow_output!.headroom_db ?? 0;
  const target = FLUX_FULL_POWER_H3_DB - FLUX_H3_DB_PER_DB * headroom + h3ShapeDb(corner, gain, cal) - h3ShapeDb(corner, gain, fp);
  return { ...l, corner_hz: corner, target_h3_db: clamp(target, FLUX_H3), calibration_hz: cal };
}

/** The config with every linked flux layer resolved (the same object when none follows). */
export function resolveFluxLinks<T extends LayerSettings>(c: T): T {
  if (!c.layers.some((l) => l.kind === "flux" && followedLowHz(l, c.output_stage) !== null)) return c;
  return { ...c, layers: c.layers.map((l) => (l.kind === "flux" ? { ...resolveFlux(l, c.output_stage), kind: "flux" as const } : l)) };
}
