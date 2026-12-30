// "NAME is now paired with Audivane DSP": while the main window is open, the
// watch on the gateway reports each change and the device list is read
// again; a device that was not there before is announced in the app's toast
// (the app has no desktop notifications). The first list read is the
// baseline, so devices paired earlier are never announced.

import type { PairedDevice } from "../../api/pairing";
import type { PhoneControl } from "../../api/phone";

export function pairedNotice(name: string): string {
  return `${name} is now paired with Audivane DSP`;
}

/** Devices in `next` that `known` does not have. */
export function newDevices(known: Set<string> | null, next: PairedDevice[]): PairedDevice[] {
  return known ? next.filter((d) => !known.has(d.id)) : [];
}

/** Start the watch and announce new devices. Returns a stop function. */
export function startPhoneNotices(pc: PhoneControl, say: (text: string) => void): () => void {
  let known: Set<string> | null = null;
  let live = true;
  let chain = Promise.resolve();
  const load = () => {
    chain = chain.then(async () => {
      try {
        const list = await pc.pairing.devices();
        if (!live) return;
        for (const d of newDevices(known, list)) say(pairedNotice(d.name));
        known = new Set(list.map((d) => d.id));
      } catch {
        // Off, or an older gateway: nothing to announce.
      }
    });
  };
  const off = pc.onEvent((e) => {
    if (e === "devices" || e === "up") load();
  });
  pc.startWatch();
  load();
  return () => {
    live = false;
    off();
  };
}
