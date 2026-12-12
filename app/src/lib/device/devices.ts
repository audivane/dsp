/**
 * Device names as the pickers show them, and the "which DAC is which"
 * choice when identical DACs moved USB ports (`status.unresolved_devices`).
 */
import type { DeviceAssignment, DeviceInfo, UnresolvedDevice } from "../../api/types";

type Named = Pick<DeviceInfo, "name" | "id" | "suffix">;

/** "USB Audio (USB port 3)": the name, with what tells it apart from another card of its model. */
export function deviceName(d: Named): string {
  return d.suffix ? `${d.name} (${d.suffix})` : d.name;
}

/** "USB Audio (USB port 3) · hw:USB,0". */
export function deviceLabel(d: Named): string {
  return `${deviceName(d)} · ${d.id.replace(/^hw:CARD=([^,]+),DEV=(\d+)$/, "hw:$1,$2")}`;
}

/** A device string's card and PCM device, as the engine reads it (`card_token`). */
interface AlsaDevice {
  /** The card id as written, or its index (`hw:2,0`). */
  card: string;
  /** The PCM device; 0 when the string names none. */
  dev: number;
}

/**
 * `hw:CARD=USB,DEV=0`, `hw:USB,0`, `hw:2,1,0` and their `plughw:` forms:
 * the card and the PCM device, a subdevice ignored (it names the same
 * playback device). Null when the string names no ALSA device.
 */
function alsaDevice(device: string): AlsaDevice | null {
  const m = /^\s*(?:hw:|plughw:)\s*([^,]+)(?:,(.*))?$/i.exec(device.trim());
  if (!m) return null;
  const card = m[1].trim().replace(/^CARD=/i, "").trim();
  if (!card) return null;
  let dev = 0;
  for (const part of (m[2] ?? "").split(",")) {
    const upper = part.trim().toUpperCase();
    if (upper.startsWith("SUBDEV=")) break;
    const n = Number(upper.startsWith("DEV=") ? part.trim().slice(4) : part.trim());
    if (!Number.isInteger(n) || n < 0) return null;
    dev = n;
    break;
  }
  return { card, dev };
}

/**
 * Whether two device strings name the same playback device: the same card
 * id in any spelling (`hw:CARD=USB,DEV=0`, `hw:USB,0`, `hw:USB`) and the
 * same PCM device. A card named by its index (`hw:2,0`) only matches by
 * number, which needs the list's `index` ([`isSameDevice`]).
 */
export function sameDeviceId(a: string, b: string): boolean {
  const x = alsaDevice(a);
  const y = alsaDevice(b);
  return !!x && !!y && x.dev === y.dev && x.card.toLowerCase() === y.card.toLowerCase();
}

/**
 * Whether `id` names the device `d`: by card id in any spelling, or by the
 * card's index (`hw:2,0`) when the daemon reports it.
 */
export function isSameDevice(d: DeviceInfo, id: string): boolean {
  const a = alsaDevice(id);
  if (!a) return false;
  if (sameDeviceId(d.id, id)) return true;
  const own = alsaDevice(d.id);
  return !!own && a.dev === own.dev && /^\d+$/.test(a.card) && d.index !== undefined && d.index === Number(a.card);
}

/** A device id's name from the list (any spelling of it), else the id. */
export function nameOf(devices: readonly DeviceInfo[], id: string): string {
  const d = devices.find((x) => isSameDevice(x, id));
  return d ? deviceName(d) : id;
}

/** "Main output" or the follower's name. */
export function heldOutputName(u: UnresolvedDevice, devices: readonly DeviceInfo[]): string {
  return u.output === "master" ? "Main output" : `“Also play on” ${nameOf(devices, u.device)}`;
}

/** Where it was: "USB port 1.4.3". */
export function heldWas(u: UnresolvedDevice): string {
  const port = u.identity.port;
  if (!port) return u.identity.card;
  const chain = port.includes("-usb-0:") ? port.slice(port.lastIndexOf("-usb-0:") + 7) : port;
  return `USB port ${chain}`;
}

/** A first pick per held output: its own device when it is a candidate, else the first candidate nobody else picked. */
export function initialPicks(held: readonly UnresolvedDevice[]): string[] {
  const picks: string[] = [];
  for (const u of held) {
    const own = u.candidates.includes(u.device) && !picks.includes(u.device) ? u.device : undefined;
    picks.push(own ?? u.candidates.find((c) => !picks.includes(c)) ?? u.candidates[0] ?? "");
  }
  return picks;
}

/** The `assign_devices` request, or why it cannot be sent yet. */
export function assignments(held: readonly UnresolvedDevice[], picks: readonly string[]): DeviceAssignment[] | string {
  if (picks.some((p) => !p)) return "Pick a device for each output.";
  if (new Set(picks).size !== picks.length) return "Each output needs its own DAC.";
  return held.map((u, i) => ({ output: u.output, device: picks[i] }));
}
