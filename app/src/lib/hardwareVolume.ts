// The DACs' own hardware levels (`get_hardware_volume`,
// `set_hardware_volume`): one plain slider per card, independent of the
// software volume. The engine stores nothing; the card keeps the level.

import type { DeviceInfo, HardwareVolume } from "../api/types";
import { nameOf } from "./devices";
import type { Taper } from "./taper";

/**
 * Writes for each card, one in flight at a time, the latest value winning:
 * a drag sends many values, and only the newest one waiting goes out when
 * the write before it answers. `onReply` gets each reply (the card read
 * back), `onError` a failed write's message.
 */
export interface HwWriter {
  push(device: string, db: number): void;
  /** A write is running or waiting for `device`. */
  busy(device: string): boolean;
}

export function hwWriter(
  send: (device: string, db: number) => Promise<HardwareVolume>,
  onReply: (v: HardwareVolume, settled: boolean) => void,
  onError: (device: string, message: string) => void,
): HwWriter {
  const inFlight = new Set<string>();
  const waiting = new Map<string, number>();
  const run = (device: string, db: number) => {
    inFlight.add(device);
    send(device, db).then(
      (v) => {
        inFlight.delete(device);
        const next = waiting.get(device);
        // Settled: nothing newer is waiting, so the reply is what the card ends at.
        onReply(v, next === undefined);
        if (next !== undefined) {
          waiting.delete(device);
          run(device, next);
        }
      },
      (e: unknown) => {
        inFlight.delete(device);
        const next = waiting.get(device);
        waiting.delete(device);
        if (next !== undefined) run(device, next);
        else onError(device, e instanceof Error ? e.message : String(e));
      },
    );
  };
  return {
    push(device, db) {
      if (inFlight.has(device)) waiting.set(device, db);
      else run(device, db);
    },
    busy: (device) => inFlight.has(device) || waiting.has(device),
  };
}

/** The card's outputs by name ("USB Audio"), each name once. */
export function hwLabel(v: HardwareVolume, devices: readonly DeviceInfo[]): string {
  const outs = v.outputs.length ? v.outputs : [v.device];
  return outs.map((o) => nameOf(devices, o)).filter((n, i, all) => all.indexOf(n) === i).join(", ");
}

/** A straight dB taper over the card's range. */
export function hwTaper(min: number, max: number): Taper {
  const lo = Math.min(min, max);
  const hi = Math.max(min, max);
  const clamp = (v: number, a: number, b: number) => Math.max(a, Math.min(b, v));
  return {
    min: lo,
    max: hi,
    db: (p) => lo + (hi - lo) * clamp(p, 0, 1),
    pos: (d) => (hi === lo ? 1 : (clamp(d, lo, hi) - lo) / (hi - lo)),
  };
}
