// The pairing interface the invite card and the device list work on. The
// browser served by the web gateway implements it with its own socket
// (`webPairing`, the `pair_new` / `devices_list` / ... calls); the desktop
// app with its phone control commands (api/phone.ts).

import type { WebTransport } from "./web";

/** One way to reach this computer: the pairing link and its QR code (an SVG, or null when the link is too long to encode). */
export interface PairingLink {
  url: string;
  qr_svg: string | null;
}

/** A pairing code for the next device. */
export interface PairingInvite {
  code: string;
  expires_in_s: number;
  /** At least one. Several when the computer has several addresses. */
  links: PairingLink[];
}

/** A paired device. Times in Unix seconds (`last_seen` 0: never). */
export interface PairedDevice {
  id: string;
  name: string;
  created: number;
  last_seen: number;
  online: boolean;
  /** The browser showing this page (the browser only). */
  current?: boolean;
}

export interface Pairing {
  devices(): Promise<PairedDevice[]>;
  rename(id: string, name: string): Promise<void>;
  unpair(id: string): Promise<void>;
  /** Unpair every device at once. Absent where the list does not offer it. */
  unpairAll?(): Promise<void>;
  invite(): Promise<PairingInvite>;
  cancelInvite(code: string): Promise<void>;
  /** Called whenever the list may have changed. Returns a stop function. */
  onDevicesChanged(fn: () => void): () => void;
}

/** The browser's pairing: the gateway's own calls, unchanged. */
export function webPairing(t: WebTransport): Pairing {
  return {
    devices: () => t.devicesList(),
    rename: (id, name) => t.deviceRename(id, name),
    unpair: (id) => t.deviceRevoke(id),
    invite: async () => {
      const inv = await t.pairNew();
      return { code: inv.code, expires_in_s: inv.expires_in_s, links: [{ url: inv.url, qr_svg: inv.qr_svg }] };
    },
    cancelInvite: (code) => t.pairCancel(code),
    onDevicesChanged: (fn) => t.onDevicesChanged(fn),
  };
}
