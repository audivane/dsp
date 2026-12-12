// Multi-device output ("Also play on"): pure helpers for the follower list
// on the Device page. The engine owns the list (`config.outputs.followers`)
// and reports each follower's state (`status.outputs`); these only decide
// what to offer and how to say it.

import type { DeviceInfo, EngineConfig, FollowerConfig, FollowerStatus, OutputEqMode, OutputsConfig } from "../../api/types";
import { isSameDevice, sameDeviceId } from "./devices";

/** Also the fixed limit on engines without a max_followers field. */
export const DEFAULT_MAX_FOLLOWERS = 3;

export function validFollowerLimit(value: unknown): value is number {
  return typeof value === "number" && Number.isInteger(value) && value >= 0 && value <= 0xffff_ffff;
}

export function parseFollowerLimit(text: string): number | null {
  const n = Number(text);
  return /^\d+$/.test(text) && validFollowerLimit(n) ? n : null;
}

/** The first N saved devices reserve slots, even when muted or unplugged. */
export function liveFollowers(outputs: OutputsConfig | undefined): FollowerConfig[] {
  return outputs?.followers.slice(0, outputs.max_followers ?? DEFAULT_MAX_FOLLOWERS) ?? [];
}

/** A confirmation is for exactly these outputs, in order, on this limit. */
export function followerLimitKey(outputs: OutputsConfig): string {
  return JSON.stringify([outputs.max_followers, outputs.followers.map((f) => [f.output_id, f.device])]);
}

/** The name to show if a smaller limit would park a calibrated device. */
export function blockingCalibration(cfg: EngineConfig, limit: number): string | null {
  const cal = cfg.calibration;
  if (!cal || cal.enabled === false) return null;
  const parked = cfg.outputs.followers.slice(limit);
  return cal.followers.some((f) => !f.removed && followerOn(f.device, parked)) ? cal.label || cal.path : null;
}

/**
 * The loaded calibration's last part beyond `limit`, if any: its label, that
 * device and the smallest limit that keeps every part playing.
 */
export function calibrationShortfall(cfg: EngineConfig, limit: number): { label: string; device: string; needed: number } | null {
  const cal = cfg.calibration;
  if (!cal) return null;
  const list = cfg.outputs.followers;
  for (let i = list.length - 1; i >= limit; i--) {
    if (cal.followers.some((p) => !p.removed && sameDeviceId(p.device, list[i].device))) return { label: cal.label || cal.path, device: list[i].device, needed: i + 1 };
  }
  return null;
}

/** Trim range, ms (`FOLLOWER_MAX_TRIM_MS`). */
export const FOLLOWER_TRIM_MS = 50;
/** Follower volume range, dB. */
export const FOLLOWER_MIN_DB = -120;
/** An enabled varispeed's top speed while any follower is configured. */
export const FOLLOWED_MAX_SPEED = 1.996;

/** One editable follower field set (`set_follower`'s optional fields). */
export type FollowerPatch = Partial<Pick<FollowerConfig, "enabled" | "trim_ms" | "volume_db" | "output_channels" | "follow_volume">>;

/**
 * A queued `set_follower`: fields to change, a removal, or an add. Only an
 * add may create a follower: a late edit of one that has gone (removed, or
 * renamed by a replug) is dropped instead of adding the old name back.
 * `ifOutputId` is the follower's ID when the edit was made (sent as
 * `if_output_id`): the engine refuses it once that device is another
 * follower or none, so an edit never lands on a re-added or renamed one.
 */
export type FollowerJob = FollowerPatch & { remove?: boolean; add?: boolean; ifOutputId?: string };

/**
 * A follower card's React key: its ID where the engine gives one, so a
 * follower replaced by another of the same device name gets a new card
 * (the old one's slider gesture and callbacks end with it), else its name.
 */
export function followerKey(config: FollowerConfig): string {
  return config.output_id ? `id:${config.output_id}` : `device:${config.device}`;
}

/** Which follower a job is for: an add, one ID, or (an engine without IDs) the device name. Jobs of different identities never merge. */
export function followerJobIdentity(job: FollowerJob): string {
  return job.add ? "add" : job.ifOutputId ? `id:${job.ifOutputId}` : "name";
}

/** Merge two queued jobs for one follower identity: a removal wins over edits before it; only an add after a removal re-adds. */
export function mergeFollowerJobs(older: FollowerJob, newer: FollowerJob): FollowerJob {
  if (newer.remove || older.remove) return newer;
  return { ...older, ...newer };
}

/** The first-enable note of a follower this window added that is still muted, or null. */
export function freshFollowerNote(config: FollowerConfig): string | null {
  if (config.enabled) return null;
  if (config.output_id && config.follow_volume) return "Added muted, following the main volume at the main output's level. Turn it on to hear it.";
  if (config.follow_volume) return "Added muted, following the main volume. Turn it on to hear it.";
  return "Added muted, on its own volume. Turning it on checks its level against the main output first.";
}

/**
 * Whether the follower follows the main volume (main volume changes move it
 * too, on top of its own level); null when the engine predates
 * `follow_volume` (its followers keep their own level, and the toggle is not
 * offered).
 */
export function followsVolume(config: FollowerConfig): boolean | null {
  return typeof config.follow_volume === "boolean" ? config.follow_volume : null;
}

/**
 * Whether a follower plays Harmonics: its effective chain's, as the engine
 * reports it, else its patch's word on it, else the main chain's.
 */
export function followerHarmonicsOn(config: FollowerConfig, status: FollowerStatus | undefined, mainOn: boolean): boolean {
  if (status?.chain) return !!status.chain.harmonics?.enabled;
  const patch = config.chain_patch;
  if (patch && "harmonics" in patch) {
    const h = patch.harmonics as { enabled?: boolean } | null;
    return h === null ? false : typeof h?.enabled === "boolean" ? h.enabled : mainOn;
  }
  return mainOn;
}

/**
 * What following the main volume means for a follower without Harmonics
 * while the main output plays through an amp: it tracks the mains below the
 * amp's clip, and above it the mains compress while it does not.
 */
export function followerAmpNote(follows: boolean | null, followerHarmonics: boolean, mainHarmonics: boolean): string | null {
  if (!follows || followerHarmonics || !mainHarmonics) return null;
  return "Follows the main volume plus its offset, with no amp of its own: it tracks the mains below the amp's clip point. Above it the mains compress and this output does not, as with a separate sub amp.";
}

/** Whether a configured device string names this list entry, in any spelling the engine resolves. */
function isDevice(d: DeviceInfo, id: string): boolean {
  return isSameDevice(d, id);
}

/**
 * Devices that can be added as a follower: every listed device except the
 * main one (by id, or marked `active`) and the ones already following.
 * Empty when the list is full.
 */
export function followerCandidates(devices: readonly DeviceInfo[], mainDevice: string, followers: readonly FollowerConfig[], limit = DEFAULT_MAX_FOLLOWERS): DeviceInfo[] {
  if (followers.length >= limit) return [];
  return devices.filter((d) => !d.active && !isDevice(d, mainDevice) && !followers.some((f) => isDevice(d, f.device)));
}

/** Why nothing can be added, or null when something can. */
export function addBlockedReason(candidates: readonly DeviceInfo[], followers: readonly FollowerConfig[], limit = DEFAULT_MAX_FOLLOWERS): string | null {
  if (limit === 0) return "Main output only.";
  if (followers.length >= limit) return "Extra output limit reached.";
  if (candidates.length === 0) return "No other device to add. Plug one in and refresh the list.";
  return null;
}

/** The follower whose device the main output would move to, or null. */
export function followerOn(device: string, followers: readonly FollowerConfig[]): FollowerConfig | null {
  return followers.find((f) => sameDeviceId(f.device, device)) ?? null;
}

/** A row of the list: the config entry (with any draft) and its status, matched by device. */
export interface FollowerRow {
  config: FollowerConfig;
  status: FollowerStatus | null;
  parked: boolean;
  /**
   * The level its volume slider shows: a draft while one is pending, else
   * the level it plays at (`level_db`: following, the main volume's changes
   * move it), else its `volume_db`.
   */
  level: number;
}

export function followerRows(
  followers: readonly FollowerConfig[],
  status: readonly FollowerStatus[] | undefined,
  drafts: Readonly<Record<string, FollowerPatch>> = {},
  limit = DEFAULT_MAX_FOLLOWERS,
): FollowerRow[] {
  const byDevice = new Map(status?.map((s) => [s.device, s]));
  return followers.map((f, index) => {
    // Config and status can arrive in either order. Never show stale live readings.
    if (index >= limit) return { config: { ...f, enabled: false }, parked: true, status: null, level: f.volume_db };
    const draft = drafts[f.device] ?? {};
    const current = byDevice.get(f.device);
    const st = current?.state === "parked" ? null : current ?? null;
    const config = { ...f, ...draft };
    const playing = config.follow_volume && typeof st?.level_db === "number" && Number.isFinite(st.level_db) ? st.level_db : config.volume_db;
    return { config, parked: false, status: st, level: draft.volume_db ?? playing };
  });
}

export type ChipTone = "ok" | "warn" | "bad" | "idle";

export interface FollowerChip {
  text: string;
  tone: ChipTone;
  title: string;
}

/** The status chip of one follower. */
export function followerChip(s: FollowerStatus | null, parked = false): FollowerChip {
  if (parked || s?.state === "parked") return { text: "Parked", tone: "idle", title: "Outside the extra output limit. Its settings are saved and it returns muted when a slot opens." };
  if (!s) return { text: "Starting", tone: "idle", title: "Waiting for the engine to report this device." };
  switch (s.state) {
    case "off":
      return s.error
        ? { text: "Off", tone: "bad", title: `It could not start: ${s.error}` }
        : { text: "Off", tone: "idle", title: "Not running: the engine is stopped or has released the DAC." };
    case "opening":
      return { text: "Opening", tone: "idle", title: "Opening the device." };
    case "locking":
      return { text: "Locking", tone: "warn", title: "Playing, muted, while its clock is brought in sync with the main device. It is heard once in sync." };
    case "locked":
      return { text: "In sync", tone: "ok", title: "In sync with the main device and heard." };
    case "muted":
      return {
        text: "Muted",
        tone: "idle",
        title: s.enabled
          ? "In sync but not heard: the main device plays the Direct path or with DSP off, which followers do not play."
          : "In sync but not heard: it is turned off here. It keeps its device and stays in sync, so turning it on is instant.",
      };
    case "unaligned":
      return {
        text: `${fmtMs(s.offset_ms, 0)} ms late`,
        tone: "warn",
        title: `In sync and heard. ${followerLateNote(s.offset_ms)}`,
      };
    case "lost":
      return { text: "Lost", tone: "bad", title: `The device is gone or failed${s.error ? ` (${s.error})` : ""}. It reopens when it is back.` };
  }
}

/**
 * How late an unaligned follower plays, and what may help. The engine
 * reports the lateness, not its cause, so this names both possibilities.
 */
export function followerLateNote(offsetMs: number): string {
  return `It plays ${fmtMs(offsetMs, 1)} ms later than the main device: the main output's alignment or this device's chain compensation does not cover all of its delay. A smaller period on this device may bring it back in line.`;
}

/**
 * A follower's time from the player to its DAC, ms, on the same basis as the
 * main device's end-to-end latency (`status.latency_ms`): in sync it plays
 * that much later than the main device as its delay plus `offset_ms`. Null
 * while it is not in sync or the main latency is unknown.
 */
export function followerEndToEndMs(s: FollowerStatus | null, mainLatencyMs: number | null | undefined): number | null {
  if (!s || !mainLatencyMs || mainLatencyMs <= 0) return null;
  if (s.state !== "locked" && s.state !== "muted" && s.state !== "unaligned") return null;
  return mainLatencyMs + s.trim_ms + s.offset_ms;
}

/** The tooltip of a follower's detail line: what its latency figure means, and its own path. */
export function followerLatencyTitle(s: FollowerStatus | null, mainLatencyMs: number | null | undefined): string | undefined {
  if (!s || followerEndToEndMs(s, mainLatencyMs) === null) return undefined;
  const path = s.latency_ms > 0 ? ` Its own path, from where it picks the source up to its DAC: ${fmtMs(s.latency_ms, 1)} ms.` : "";
  return `From the player to this DAC, the same measure as the main device's latency in the status bar (that plus this device's delay${s.offset_ms > 0 ? " and how late it is" : ""}).${path}`;
}

/** The short detail line under a follower: clock, offset, latency, counters. Null before it plays. */
export function followerDetail(s: FollowerStatus | null, mainLatencyMs?: number | null): string | null {
  if (!s || s.state === "parked" || s.state === "off" || s.state === "opening" || s.state === "lost") return s?.state === "lost" && s.error ? s.error : null;
  const parts = [`clock ${fmtPpm(s.ppm)} ppm`];
  if (s.offset_ms > 0) parts.push(`${fmtMs(s.offset_ms, 1)} ms late`);
  const e2e = followerEndToEndMs(s, mainLatencyMs);
  if (e2e !== null) parts.push(`${fmtMs(e2e, 1)} ms latency`);
  if (s.device_rate > 0) parts.push(`${(s.device_rate / 1000).toLocaleString("en-US", { maximumFractionDigits: 1 })} kHz`);
  parts.push(`${s.xruns} ${s.xruns === 1 ? "xrun" : "xruns"}`);
  if (s.skips > 0) parts.push(`${s.skips} ${s.skips === 1 ? "skip" : "skips"}`);
  if (s.class_ab_work_cap === "reduced") parts.push("Class AB solver work reduced");
  return parts.join(" · ");
}

/** The chain fields a follower's own chain changes, in words. */
const CHAIN_FIELD: Record<string, string> = {
  convolution: "convolution",
  eq: "EQ",
  upsampler: "upsampler",
  limiter: "limiter",
  output: "output",
  crossfeed: "crossfeed",
  harmonics: "harmonics",
  dc_block: "DC blocker",
  pitch: "pitch",
};

/**
 * "Own chain: convolution differs" when the follower plays its own chain
 * (a `chain_patch` over chain A), null when it plays chain A. The status
 * names what differs; before it reports, the patch's own fields stand in.
 */
export function ownChainLabel(config: FollowerConfig, s: FollowerStatus | null): string | null {
  if (!config.chain_patch) return null;
  const fields = s?.own_chain ?? Object.keys(config.chain_patch);
  if (fields.length === 0) return "Own chain: same as the main chain";
  const names = fields.map((f) => CHAIN_FIELD[f] ?? f.replace(/_/g, " "));
  return `Own chain: ${names.join(", ")} ${names.length === 1 ? "differs" : "differ"}`;
}

function fmtMs(v: number, digits: number): string {
  return v.toFixed(digits);
}

/** +12.3 / −4.0 */
export function fmtPpm(ppm: number): string {
  const v = Math.round(ppm * 10) / 10;
  return (v > 0 ? "+" : v < 0 ? "−" : "±") + Math.abs(v).toFixed(1);
}

/** 1.5 → "+1.5 ms", −2 → "−2.0 ms". */
export function fmtTrim(ms: number): string {
  return `${ms > 0 ? "+" : ms < 0 ? "−" : ""}${Math.abs(ms).toFixed(1)} ms`;
}

/** The speed-cap note, when followers are configured and varispeed is on. */
export function speedCapNote(followers: number, varispeedOn: boolean): string | null {
  if (followers === 0) return null;
  return `Varispeed tops out at ${FOLLOWED_MAX_SPEED}× while other devices play${varispeedOn ? " (it is on now)" : ""}: each one corrects its clock on top of the speed.`;
}

/** How a follower's EQ mode reads on its card and in the EQ page. */
export const OUTPUT_EQ_MODE_LABEL: Record<OutputEqMode, string> = {
  inherit: "Main EQ",
  off: "Off",
  own: "Own",
  custom: "Custom",
};

export const OUTPUT_EQ_MODE_TITLE: Record<OutputEqMode, string> = {
  inherit: "Plays the main output's EQ and follows every change to it.",
  off: "Plays no EQ.",
  own: "Plays its own EQ, edited here. Changes to the main EQ leave it alone.",
  custom: "Plays the main EQ with changes of its own set outside this page. Make it its own to edit it here, or return it to the main EQ.",
};
