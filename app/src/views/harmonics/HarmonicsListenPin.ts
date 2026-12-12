// The one comparison pin, kept in memory for the session (never saved,
// never sent, never restored from). While a pin exists it watches the app
// store, so a system or preset load, a topology or load change, or a
// reconnect clears it even when the Harmonics page is not open.

import { useSyncExternalStore } from "react";
import type { HarmonicsConfig } from "../../api/generated";
import { defaultHarmonics } from "../../lib/effects";
import { pathFromConfig } from "../../lib/harmonics/harmonicsDevices";
import { livePin, type ListenPin } from "../../lib/harmonics/listen";
import { store } from "../../store/store";

/** What a pin is checked against: side A's Harmonics as shown (drafts included) and the connection. */
export type PinSource = {
  subscribe: (listener: () => void) => () => void;
  /** `token`: identities that change whenever `config` or `epoch` may have. */
  snapshot: () => { config: HarmonicsConfig; epoch: number; token: readonly unknown[] };
};

export type PinStore = {
  get: () => ListenPin | null;
  set: (next: ListenPin | null) => void;
  subscribe: (listener: () => void) => () => void;
};

export function createPinStore(source: () => PinSource): PinStore {
  let pin: ListenPin | null = null;
  let unwatch: (() => void) | null = null;
  let seen: readonly unknown[] | null = null;
  const listeners = new Set<() => void>();
  let src: PinSource | null = null;
  const check = () => {
    if (!pin || !src) return;
    const snap = src.snapshot();
    if (seen && seen.length === snap.token.length && seen.every((t, i) => t === snap.token[i])) return;
    seen = snap.token;
    if (!livePin(pin, snap.config, pathFromConfig(snap.config), snap.epoch)) set(null);
  };
  function set(next: ListenPin | null) {
    if (next === pin) return;
    pin = next;
    seen = null;
    if (next && !unwatch) {
      src = source();
      unwatch = src.subscribe(check);
    } else if (!next && unwatch) {
      unwatch();
      unwatch = null;
      src = null;
    }
    for (const listener of listeners) listener();
    check();
  }
  return {
    get: () => pin,
    set,
    subscribe(listener) {
      listeners.add(listener);
      return () => { listeners.delete(listener); };
    },
  };
}

function appSource(): PinSource {
  const st = store();
  return {
    subscribe: st.subscribe,
    snapshot: () => {
      const s = st.getState();
      return { config: st.stage("harmonics") ?? defaultHarmonics(), epoch: s.connEpoch, token: [s.config, s.stageDrafts, s.connEpoch] };
    },
  };
}

export const listenPin = createPinStore(appSource);

export function useListenPin(): ListenPin | null {
  return useSyncExternalStore(listenPin.subscribe, listenPin.get, listenPin.get);
}
