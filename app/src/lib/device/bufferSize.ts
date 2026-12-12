// The engine's buffer size (`EngineConfig.quantum`): a target time stored as
// frames at 48 kHz. At each graph rate the engine runs the power of two
// nearest that time. Validation takes a power of two from `MIN_QUANTUM` to
// `MAX_QUANTUM`; the app offers the useful middle.

import { scaledQuantum } from "../upsampling/filterDesign";
import { fmtMs } from "../format";

export const DEFAULT_QUANTUM = 1024;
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

/** The target time of a setting, ms (frames at 48 kHz). */
export function targetMs(quantum: number): number {
  return (quantum / 48000) * 1000;
}

/** A setting's label: its target time, such as "21 ms". */
export function bufferLabel(quantum: number): string {
  return fmtMs(targetMs(quantum));
}

/** The frames one buffer holds at `rate`, as the engine scales it. */
export function bufferFrames(quantum: number, rate: number): number {
  return rate > 0 ? scaledQuantum(quantum, rate) : quantum;
}

/** How long one buffer lasts at `rate`, ms, with the engine's scaling (a power of two at every rate). */
export function bufferMs(quantum: number, rate: number): number {
  if (!(rate > 0)) return targetMs(quantum);
  return (bufferFrames(quantum, rate) / rate) * 1000;
}
