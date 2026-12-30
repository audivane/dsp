// The engine's buffer size (`EngineConfig.quantum`): a target time stored as
// frames at 48 kHz. At each graph rate the engine runs the power of two
// nearest that time. Validation takes a power of two from `MIN_QUANTUM` to
// `MAX_QUANTUM`; the app offers the useful middle.

import type { EngineConfig, FilterPreset, Status, UpsamplerConfig } from "../../api/types";
import { codecChoice, codecDelayFrames } from "../liveCodec";
import { isKernel, scaledQuantum, upsamplerEngineBlock } from "../upsampling/filterDesign";
import { presetEntry } from "../upsampling/filterPresets";
import { isRecommendedUpsampler } from "../upsampling/upsamplerRecommended";
import { fmtMs } from "../format";

export const DEFAULT_QUANTUM = 256;
export const DEFAULT_ALSA_PERIODS = 3;
export const MIN_QUANTUM = 32;
export const MAX_QUANTUM = 8192;
/** The sizes offered in the app, smallest first. */
export const QUANTUM_CHOICES = [128, 256, 512, 1024, 2048, 4096] as const;

/** A value the engine accepts: a power of two from 32 to 8192. */
export function validQuantum(q: number): boolean {
  return Number.isInteger(q) && q >= MIN_QUANTUM && q <= MAX_QUANTUM && (q & (q - 1)) === 0;
}

/** The offered sizes, plus the current one when it was set elsewhere (config.json or the CLI). */
export function quantumChoices(current: number): number[] {
  const all: number[] = [...QUANTUM_CHOICES];
  if (!all.includes(current)) all.push(current);
  return all.sort((a, b) => a - b);
}

/** The frames one buffer holds at `rate`, as the engine scales it. */
export function bufferFrames(quantum: number, rate: number): number {
  return rate > 0 ? scaledQuantum(quantum, rate) : quantum;
}

export function processingBlockTiming(cfg: EngineConfig, status: Status | null) {
  const graphRate = status && status.state !== "idle" ? status.graph_rate : 0;
  const rate = graphRate > 0 ? graphRate : status?.effective_default_rate ?? cfg.rate.default_rate;
  const duration = (q: number) => fmtMs((1000 * bufferFrames(q, rate)) / rate);
  return { rate, duration };
}

function hasFirBlock(u: UpsamplerConfig) {
  if (u.design) return isKernel(u.design);
  if (isRecommendedUpsampler(u)) return true;
  const family = u.preset && presetEntry(u.preset as FilterPreset)?.family;
  return family && !["block", "interp", "cascade"].includes(family);
}

// The driver samples delay just before writing a period. Subtract only
// that queue, keeping the measured device offset and active DSP delay.
export function blockEstimateLabel(cfg: EngineConfig, status: Status | null, q: number, periods: number): string {
  const { rate } = processingBlockTiming(cfg, status);
  const block = (size: number) => bufferFrames(size, rate);
  const queue = (periods - 1) * block(q) * 1000 / rate;
  if (!status || status.state !== "playing" || !status.graph_rate || !(status.latency_ms > 0)) {
    return `≈ ${fmtMs(queue)} queue`;
  }
  const currentPeriods = cfg.alsa_periods ?? DEFAULT_ALSA_PERIODS;
  if (q === cfg.quantum && periods === currentPeriods) return `≈ ${fmtMs(status.latency_ms)} total`;
  const actual = status.alsa_buffer;
  const queued = actual && status.output_rate > 0
    ? Math.max(0, actual.buffer_frames - actual.period_frames) * 1000 / status.output_rate
    : (currentPeriods - 1) * block(cfg.quantum) * 1000 / rate;
  const processing = status.active_sink === "dsp" && status.dsp_enabled;
  const speed = status.varispeed?.active && status.varispeed.speed > 0 ? status.varispeed.speed : 1;
  const stems = processing ? status.stems : undefined;
  const alignment = processing ? status.outputs?.alignment_ms ?? 0 : 0;
  const floor = (status.filter_latency_ms ?? 0) + (alignment + (stems?.latency_ms ?? 0)) / speed;
  let other = Math.max(floor, status.latency_ms - queued);
  if (processing && cfg.quantum !== q) {
    // Stems keeps one or two cycles of worker lead. The reported deadline
    // already includes a possible second cycle from the runtime guard.
    if (stems && stems.deadline_ms > 0 && stems.latency_ms > 0) {
      other += stems.deadline_ms * (block(q) / block(cfg.quantum) - 1) / speed;
    }
    if (!status.ab?.enabled && !status.upsampler_fallback_now) {
      const { codec, upsampler } = cfg.chain;
      if (codec?.enabled && rate === 48000) {
        const choice = codecChoice(codec);
        other += (codecDelayFrames(choice, q) - codecDelayFrames(choice, cfg.quantum)) / 48;
      }
      if (status.ratio > 1 && hasFirBlock(upsampler)) {
        other += (upsamplerEngineBlock(q, rate) - upsamplerEngineBlock(cfg.quantum, rate)) * 1000 / rate;
      }
    }
  }
  return `≈ ${fmtMs(queue + Math.max(0, other))} total`;
}
