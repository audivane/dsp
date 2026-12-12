// The DACs' own hardware levels (`get_hardware_volume`,
// `set_hardware_volume`): one plain slider per card, independent of the
// software volume. The engine stores nothing; the card keeps the level.

import type { DeviceInfo, HardwareVolume } from "../../api/types";
import { nameOf } from "../device/devices";
import type { Taper } from "./taper";

/**
 * Writes for each card, one in flight at a time, the latest value winning:
 * a drag sends many values, and only the newest one waiting goes out when
 * the write before it answers. `onReply` gets each reply (the card read
 * back), `onError` a failed write's message.
 */
export interface HwWriter<T> {
  push(device: string, change: T): void;
  discardWaiting(device: string): void;
  /** A write is running or waiting for `device`. */
  busy(device: string): boolean;
}

export function hwWriter<T>(
  send: (device: string, change: T) => Promise<HardwareVolume>,
  onReply: (v: HardwareVolume, settled: boolean, change: T, device: string) => void,
  onError: (device: string, message: string, change: T) => void,
): HwWriter<T> {
  const inFlight = new Set<string>();
  const waiting = new Map<string, T>();
  const run = (device: string, change: T) => {
    inFlight.add(device);
    send(device, change).then(
      (v) => {
        inFlight.delete(device);
        const next = waiting.get(device);
        // Settled: nothing newer is waiting, so the reply is what the card ends at.
        onReply(v, next === undefined, change, device);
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
        else onError(device, e instanceof Error ? e.message : String(e), change);
      },
    );
  };
  return {
    push(device, change) {
      if (inFlight.has(device)) waiting.set(device, change);
      else run(device, change);
    },
    discardWaiting: (device) => { waiting.delete(device); },
    busy: (device) => inFlight.has(device) || waiting.has(device),
  };
}

export type HwChange = { level_db: number } | { up: boolean };

type HwWrite = { change: HwChange; gesture: symbol; cardToken: string; commit: boolean };
type HwGesture = { id: symbol; expired?: boolean; timeout?: ReturnType<typeof setTimeout> };

export const HW_COMMIT_TIMEOUT_MS = 2000;

/** Keep the draft until the card answers or the display deadline passes. */
export function hwGestures(
  send: (device: string, cardToken: string, change: HwChange) => Promise<HardwareVolume>,
  onReadback: (device: string, v: HardwareVolume) => void,
  onError: (device: string, message: string) => void,
  onDraftEnd: (device: string) => void,
) {
  let revision = 0;
  const changed = new Map<string, number>();
  let tokens = new Map<string, string>();
  const gestures = new Map<string, HwGesture>();
  const advance = (device: string) => changed.set(device, ++revision);
  const finish = (device: string) => {
    clearTimeout(gestures.get(device)?.timeout);
    gestures.delete(device);
    advance(device);
  };
  const writer = hwWriter<HwWrite>(
    (device, write) => send(device, write.cardToken, write.change),
    (v, settled, write, device) => {
      const current = gestures.get(device);
      if (current?.id !== write.gesture || v.card_token !== write.cardToken) return;
      if (!v.available || v.level_db == null || v.superseded) return;
      advance(device);
      onReadback(device, v);
      if (settled && write.commit) {
        finish(device);
        if (!current.expired) onDraftEnd(device);
      }
    },
    (device, message, write) => {
      if (gestures.get(device)?.id === write.gesture) onError(device, message);
    },
  );
  return {
    syncCards(cards: readonly HardwareVolume[]) {
      const next = new Map<string, string>();
      for (const card of cards) {
        if (card.card_token) next.set(card.device, card.card_token);
      }
      const replaced = new Set<string>();
      for (const [device, token] of tokens) {
        if (next.get(device) === token) continue;
        writer.discardWaiting(device);
        finish(device);
        replaced.add(device);
      }
      tokens = next;
      return replaced;
    },
    begin(device: string, cardToken: string) {
      if (tokens.get(device) !== cardToken) return null;
      writer.discardWaiting(device);
      clearTimeout(gestures.get(device)?.timeout);
      const id = Symbol();
      advance(device);
      gestures.set(device, { id });
      return id;
    },
    change(device: string, gesture: unknown, change: HwChange, mode: "drag" | "commit") {
      const cardToken = tokens.get(device);
      const current = gestures.get(device);
      if (!cardToken || !current || current.id !== gesture || current.timeout !== undefined) return false;
      const commit = mode === "commit";
      if (commit) current.timeout = setTimeout(() => {
        current.expired = true;
        advance(device);
        onDraftEnd(device);
      }, HW_COMMIT_TIMEOUT_MS);
      writer.push(device, { change, gesture: current.id, cardToken, commit });
      return true;
    },
    pollRevision: () => revision,
    acceptsPoll(device: string, started: number) {
      const gesture = gestures.get(device);
      return (!gesture || gesture.expired === true) && (changed.get(device) ?? 0) <= started;
    },
    reset() {
      for (const device of tokens.keys()) writer.discardWaiting(device);
      for (const device of gestures.keys()) finish(device);
      tokens.clear();
    },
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
