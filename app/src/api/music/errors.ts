/** Shared error type for the offline "Your music" engine core. */

export type MusicErrorCode =
  | "demo-only"
  | "invalid-input"
  | "unsupported-rate"
  | "unsupported-channels"
  | "unsupported-system"
  | "source-too-short"
  | "passage-too-long"
  | "passage-out-of-range"
  | "silent-passage"
  | "latency-mismatch"
  | "lag-check-failed"
  | "cancelled"
  | "worker-unavailable"
  | "worker-failed"
  | "asset-invalid"
  | "cancelled-by-newer"
  | "render-failed";

export class MusicError extends Error {
  readonly code: MusicErrorCode;

  constructor(code: MusicErrorCode, message: string) {
    super(message);
    this.name = "MusicError";
    this.code = code;
  }
}

export function musicErrorText(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}
