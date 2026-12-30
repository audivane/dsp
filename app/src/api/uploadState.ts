// Finished uploads on the box: a signal for open Uploads panels and the
// paths this tab uploaded recently ("Just added" until applied).

const listeners = new Set<() => void>();
const recent = new Map<string, number>();

export const RECENT_UPLOAD_MS = 10 * 60 * 1000;

export function onUploadsChanged(fn: () => void): () => void {
  listeners.add(fn);
  return () => listeners.delete(fn);
}

export function notifyUploadsChanged(): void {
  for (const fn of [...listeners]) fn();
}

export function markUploaded(path: string, at = Date.now()): void {
  recent.set(path, at);
}

/** This tab uploaded `path` in the last ten minutes and it is still fresh. */
export function wasUploadedRecently(path: string, now = Date.now()): boolean {
  const at = recent.get(path);
  if (at === undefined) return false;
  if (now - at > RECENT_UPLOAD_MS || now < at) {
    recent.delete(path);
    return false;
  }
  return true;
}
