import type { Status } from "../../api/types";
import { fmtMs } from "../format";

export const MIN_STAGE_OVERLAP_FRAMES = 64;
export const MAX_STAGE_OVERLAP_FRAMES = 8192;
export const STAGE_OVERLAP_PRESETS = [128, 256, 512] as const;

export function validStageOverlapFrames(frames: number): boolean {
  return Number.isInteger(frames) && frames >= MIN_STAGE_OVERLAP_FRAMES && frames <= MAX_STAGE_OVERLAP_FRAMES;
}

export function stageOverlapNote(
  requested: number,
  status: Pick<Status, "stage_overlap" | "output_rate"> | null,
  saving = false,
): string {
  const applied = status?.stage_overlap;
  if (status && applied?.state === "active" && applied.delay_out_frames > 0 && status.output_rate > 0) {
    return `Adds ${fmtMs(applied.delay_out_frames * 1000 / status.output_rate)} now`;
  }
  if (saving) return "Applying…";
  if (status && !applied) return "Unavailable on this engine";
  if (!requested) return "";
  if (applied?.requested_frames !== requested || applied.state !== "unavailable") return "Pending";
  return "Unavailable on this path";
}
