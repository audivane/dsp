// The tray's "Pair a phone…": go to the Device page and bring the phone
// control section into view, opened. The section reads the request count.

import { useSyncExternalStore } from "react";

let count = 0;
const listeners = new Set<() => void>();

export function requestPhoneSection(): void {
  count++;
  for (const fn of listeners) fn();
}

/** How many times the section was asked for (0: never). */
export function usePhoneSectionRequests(): number {
  return useSyncExternalStore(
    (fn) => {
      listeners.add(fn);
      return () => listeners.delete(fn);
    },
    () => count,
  );
}
