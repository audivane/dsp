// Browser audio outputs and the sink id chosen through `set_device`.
// S7's audio module registers the AudioContext.setSinkId handler.

export interface BrowserAudioDevice {
  id: string;
  label: string;
  default: boolean;
}

export type SinkHandler = (id: string) => Promise<number> | number;

let sinkHandler: SinkHandler | null = null;
let requestedSinkId = "default";

/** Register the AudioContext.setSinkId handler (S7); returns 0 or a negative error. */
export function setSinkHandler(handler: SinkHandler | null): void {
  sinkHandler = handler;
}

export function lastRequestedSinkId(): string {
  return requestedSinkId;
}

/** Apply a `device_set` request. Without an audio context yet, remember it. */
export async function applySinkId(id: string): Promise<number> {
  requestedSinkId = id || "default";
  if (!sinkHandler) return 0;
  try {
    const r = await sinkHandler(requestedSinkId);
    return Number.isInteger(r) ? r : 0;
  } catch {
    return -2; // EACCES: the browser refused the sink
  }
}

/** `navigator.mediaDevices.enumerateDevices()` audio outputs plus the browser default. */
export async function listBrowserAudioDevices(): Promise<BrowserAudioDevice[]> {
  let raw: MediaDeviceInfo[] = [];
  try {
    const md = typeof navigator !== "undefined" ? navigator.mediaDevices : undefined;
    if (md && typeof md.enumerateDevices === "function") {
      raw = await md.enumerateDevices();
    }
  } catch {
    raw = [];
  }
  const outputs = raw.filter((d) => d.kind === "audiooutput");
  const namedDefault = outputs.find((d) => d.deviceId === "default");
  const out: BrowserAudioDevice[] = [
    {
      id: "default",
      label: (namedDefault && namedDefault.label) || "Browser default",
      default: true,
    },
  ];
  let n = 1;
  for (const d of outputs) {
    if (!d.deviceId || d.deviceId === "default") continue;
    out.push({
      id: d.deviceId,
      label: d.label || `Speaker ${n}`,
      default: false,
    });
    n++;
  }
  return out;
}
