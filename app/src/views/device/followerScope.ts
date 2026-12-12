// "Also play on": what the main volume and mute reach, and why a follower is
// silent, from the engine's own reports. Pure presentation: no guesses where
// the status does not say.

import type { EngineConfig, SinkChoice } from "../../api/types";
import { followerChip, followerLateNote, type FollowerChip, type FollowerRow } from "../../lib/device/followers";

/** What the cards read besides each follower's own status. */
export interface ScopeContext {
  /** The main mute as the engine reports it; null when unknown. */
  mainMuted: boolean | null;
  activeSink: SinkChoice | null | undefined;
  dspEnabled: boolean | undefined;
  /** The loaded calibration, as saved. */
  calibration: EngineConfig["calibration"];
}

/**
 * The label of a switched-off room calibration that silences this follower,
 * or null. Mirrors the engine's rule: a part that is not removed, on this
 * exact device.
 */
export function calibrationOffLabel(calibration: EngineConfig["calibration"], device: string): string | null {
  if (!calibration || calibration.enabled !== false) return null;
  return calibration.followers.some((p) => !p.removed && p.device === device) ? calibration.label || calibration.path : null;
}

/** Whether a follower takes the main volume, mute and balance, by its live status when there is one. */
export function rowFollowsMain(row: FollowerRow): boolean {
  if (row.parked) return false;
  return (row.status ? row.status.follow_volume : row.config.follow_volume) === true;
}

/**
 * The status chip, with the reason it is silent where the engine's reports
 * tell it: a switched-off calibration, its own switch, the Direct path, DSP
 * off, or the main mute reaching a linked device. Independent devices keep
 * their own chip under the main mute.
 */
export function followerScopeChip(row: FollowerRow, ctx: ScopeContext): FollowerChip {
  const base = followerChip(row.status, row.parked);
  const s = row.status;
  if (row.parked || !s) return base;
  if (s.state === "muted") {
    const cal = calibrationOffLabel(ctx.calibration, s.device);
    if (cal)
      return {
        text: "Calibration off",
        tone: "idle",
        title: `In sync but not heard: the room calibration “${cal}” is switched off, which silences the devices it calibrates whatever their own switch says.${s.enabled ? "" : " Its own switch is off too, so turning the calibration on alone does not make it heard."}`,
      };
    if (!s.enabled) return { text: "Off here", tone: "idle", title: base.title };
    if (ctx.activeSink === "direct")
      return { text: "Direct path", tone: "idle", title: "In sync but not heard: the main device plays the Direct path, which other devices do not play." };
    if (ctx.dspEnabled === false) return { text: "DSP off", tone: "idle", title: "In sync but not heard: DSP is off, and other devices play only through DSP." };
    return { text: "Muted", tone: "idle", title: "In sync but not heard right now, for example while the alignment settles. The engine does not report why." };
  }
  if ((s.state === "locked" || s.state === "unaligned") && s.follow_volume === true && ctx.mainMuted === true) {
    const muted = "In sync, silenced by the main mute because it follows the main volume.";
    return s.state === "unaligned"
      ? { text: `Main muted, ${base.text}`, tone: "warn", title: `${muted} ${followerLateNote(s.offset_ms)}` }
      : { text: "Main muted", tone: "idle", title: muted };
  }
  return base;
}

/**
 * A saved change the engine has not reported yet (its switch or its link to
 * the main volume), or null once the status agrees. Levels and delays show
 * on their sliders.
 */
export function followerPending(row: FollowerRow): string | null {
  const s = row.status;
  if (row.parked || !s) return null;
  if (row.config.enabled !== s.enabled) return row.config.enabled ? "Turning on" : "Turning off";
  if (typeof row.config.follow_volume === "boolean" && row.config.follow_volume !== s.follow_volume)
    return row.config.follow_volume ? "Linking to the main volume" : "Unlinking from the main volume";
  return null;
}

/** "A, B and C"; with `fold`, more than three names read as a count. */
function list(names: readonly string[], fold: boolean): string {
  if (fold && names.length > 3) return `${names.length} devices`;
  if (names.length < 2) return names[0] ?? "";
  return `${names.slice(0, -1).join(", ")} and ${names[names.length - 1]}`;
}

/**
 * One line on what the main volume, mute and balance control: the main
 * output and the linked devices; the independent ones listed apart. Names
 * keep their own casing and never need grammar of their own. Null without
 * devices in use. More than three names fold into a count; `title` has them
 * all.
 */
export function mainScopeLine(rows: readonly FollowerRow[], nameOf: (device: string) => string, mainMuted: boolean | null): { text: string; title: string } | null {
  const live = rows.filter((r) => !r.parked);
  if (live.length === 0) return null;
  const linked = live.filter(rowFollowsMain).map((r) => nameOf(r.config.device));
  const own = live.filter((r) => !rowFollowsMain(r)).map((r) => nameOf(r.config.device));
  const say = (fold: boolean) => {
    const reach = !linked.length ? "the main output only" : fold && linked.length > 3 ? `the main output and ${linked.length} linked devices` : list(["the main output", ...linked], false);
    const muted = mainMuted === true ? "Main mute is on. " : "";
    return `${muted}Main volume, mute and balance control ${reach}.${own.length ? ` Independent volume: ${list(own, fold)}.` : ""}`;
  };
  return { text: say(true), title: say(false) };
}
