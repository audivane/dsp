// What the web transport shows outside the app's own views: the upload in
// progress, the copy fallback's dialog and the notices of the pairing gate.
// A tiny external store, read by `views/web/WebOverlays.tsx`.

import { useSyncExternalStore } from "react";

export interface UploadProgress {
  name: string;
  loaded: number;
  total: number;
  /** Set uploads: files done and files in the set. */
  filesDone?: number;
  filesTotal?: number;
  /** Stops the upload or abandons the set (the picker then resolves to null). */
  cancel: () => void;
}

export interface WebUiState {
  upload: UploadProgress | null;
  /** Text the clipboard refused: shown selectable in a dialog. */
  copy: string | null;
}

let state: WebUiState = { upload: null, copy: null };
const listeners = new Set<() => void>();

export function setWebUi(patch: Partial<WebUiState>): void {
  state = { ...state, ...patch };
  for (const l of listeners) l();
}

export function useWebUi<T>(select: (s: WebUiState) => T): T {
  return useSyncExternalStore(
    (fn) => {
      listeners.add(fn);
      return () => listeners.delete(fn);
    },
    () => select(state),
  );
}
