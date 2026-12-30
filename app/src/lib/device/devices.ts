/**
 * Device names as the pickers show them, and the "which DAC is which"
 * choice when identical DACs moved USB ports (`status.unresolved_devices`).
 */
import type { DeviceAssignment, DeviceInfo, UnresolvedDevice } from "../../api/types";

type Named = Pick<DeviceInfo, "name" | "id" | "suffix">;

export function deviceName(d: Named): string {
  return d.suffix ? `${d.name} (${d.suffix})` : d.name;
}

/**
 * "USB Audio (USB port 3) · hw:USB,0". A Windows endpoint shows its
 * friendly name, plus the end of its endpoint ID when another entry of
 * `list` has the same name ("Speakers · ID …3f9a2c").
 */
export function deviceLabel(d: Named, list?: readonly Named[]): string {
  if (isEndpointId(d.id)) {
    const twin = list?.some((x) => x.id !== d.id && deviceName(x) === deviceName(d));
    return twin ? `${deviceName(d)} / ID …${shortEndpointId(d.id)}` : deviceName(d);
  }
  return `${deviceName(d)} / ${d.id.replace(/^hw:CARD=([^,]+),DEV=(\d+)$/, "hw:$1,$2")}`;
}

interface AlsaDevice {
  card: string;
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
 * `{0.0.0.XXXXXXXX}.{8-4-4-4-12}`: a Windows render endpoint ID, as the
 * engine stores a Windows output. Capture endpoints (`{0.0.1.*}`) and
 * friendly names are not.
 */
const ENDPOINT_ID = /^\{0\.0\.0\.[0-9a-f]{8}\}\.\{[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\}$/i;

function shortEndpointId(id: string): string {
  return id.trim().slice(-7, -1).toLowerCase();
}

export function isEndpointId(device: string): boolean {
  return ENDPOINT_ID.test(device.trim());
}

/**
 * Whether two device strings name the same playback device without a
 * device list. ALSA: the same card id in any spelling (`hw:CARD=USB,DEV=0`,
 * `hw:USB,0`, `hw:USB`) and the same PCM device; a card named by its index
 * (`hw:2,0`) only matches by number, which needs the list's `index`
 * ([`isSameDevice`]). Windows endpoint IDs match in any case of their hex.
 * Any other string (a Windows friendly name) matches only itself exactly,
 * never an ALSA spelling or an endpoint ID: which endpoint a friendly
 * name means needs the list ([`isSameDevice`]).
 */
export function sameDeviceId(a: string, b: string): boolean {
  const x = alsaDevice(a);
  const y = alsaDevice(b);
  if (x || y) return !!x && !!y && x.dev === y.dev && x.card.toLowerCase() === y.card.toLowerCase();
  const p = a.trim();
  const q = b.trim();
  if (!p || !q) return false;
  if (isEndpointId(p) || isEndpointId(q)) return isEndpointId(p) && isEndpointId(q) && p.toLowerCase() === q.toLowerCase();
  return p === q;
}

/**
 * Whether `id` names the device `d`: by card id in any spelling, or by the
 * card's index (`hw:2,0`) when the daemon reports it. On Windows `d.id` is
 * an endpoint ID: `id` names it by that ID in any case, or by its exact
 * friendly name when no other entry of `list` has that name (as the engine
 * resolves one). Without `list` a friendly name matches nothing.
 */
export function isSameDevice(d: DeviceInfo, id: string, list?: readonly DeviceInfo[]): boolean {
  if (sameDeviceId(d.id, id)) return true;
  const a = alsaDevice(id);
  if (a) {
    const own = alsaDevice(d.id);
    return !!own && a.dev === own.dev && /^\d+$/.test(a.card) && d.index !== undefined && d.index === Number(a.card);
  }
  const name = id.trim();
  if (!list || !name || !isEndpointId(d.id) || isEndpointId(name) || d.name !== name) return false;
  return list.filter((x) => x.name === name).length === 1;
}

/**
 * The entry of `devices` that `id` names, in any spelling the engine
 * resolves: an exact or equivalent ID first, then a unique friendly name.
 */
export function findDevice(devices: readonly DeviceInfo[], id: string): DeviceInfo | undefined {
  return devices.find((x) => sameDeviceId(x.id, id)) ?? devices.find((x) => isSameDevice(x, id, devices));
}

/**
 * Whether two device strings name the same device: the same ID in any
 * spelling, or the same entry of `devices` (a Windows output saved by its
 * unique friendly name and the same output by ID).
 */
export function sameListedDevice(devices: readonly DeviceInfo[], a: string, b: string): boolean {
  if (sameDeviceId(a, b)) return true;
  const x = findDevice(devices, a);
  return !!x && x === findDevice(devices, b);
}

/**
 * A device id's name from the list (any spelling of it), else the id. Two
 * Windows outputs with one friendly name get the end of their IDs.
 */
export function nameOf(devices: readonly DeviceInfo[], id: string): string {
  const d = findDevice(devices, id);
  if (d) return isEndpointId(d.id) ? deviceLabel(d, devices) : deviceName(d);
  // A saved Windows output that is not listed now (unplugged or disabled).
  return isEndpointId(id) ? `Output ID …${shortEndpointId(id)}` : id;
}

export function heldOutputName(u: UnresolvedDevice, devices: readonly DeviceInfo[]): string {
  return u.output === "master" ? "Main output" : `“Also play on” ${nameOf(devices, u.device)}`;
}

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

export function assignments(held: readonly UnresolvedDevice[], picks: readonly string[]): DeviceAssignment[] | string {
  if (picks.some((p) => !p)) return "Pick a device for each output.";
  if (new Set(picks).size !== picks.length) return "Each output needs its own DAC.";
  return held.map((u, i) => ({ output: u.output, device: picks[i] }));
}
