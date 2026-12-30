/**
 * Pure helpers for the "Your music" engine (`engine.ts`): side B's protocol
 * patch, the level numbers `status.ab` reports, meters read from the two
 * passages at the play position, the track overview and the blind export's
 * `origin` block. No Web Audio here.
 */

import systemData from "../../../../crates/protocol/catalog/harmonics_systems.json";
import type { AbConfig, HarmonicsSystem, Meters } from "../types";
import { MUSIC_SYSTEM_IDS, type MusicLevel, type MusicOrigin, type MusicSystemId, type MusicSystemInfo } from "../musicMode";
import { computeLevelGains } from "./level";
import { HARMONICS_LOCK } from "./lock";

const SYSTEMS = systemData as unknown as HarmonicsSystem[];

export function musicSystem(id: MusicSystemId): HarmonicsSystem {
  const system = SYSTEMS.find((s) => s.id === id);
  if (!system) throw new Error(`No catalog entry for system ${id}`);
  return system;
}

/** The two admitted systems with their catalog text, in picker order. */
export function musicSystems(): MusicSystemInfo[] {
  return MUSIC_SYSTEM_IDS.map((id) => {
    const s = musicSystem(id);
    return { id, name: s.name, gear: s.gear, sound: s.sound };
  });
}

/** Side B as the protocol sees it: chain A (every stage off) with the stock system's Harmonics on. */
export function musicSideB(id: MusicSystemId): Pick<AbConfig, "b" | "label"> {
  const system = musicSystem(id);
  return {
    b: { patch: { harmonics: { ...system.config, enabled: true } } },
    label: `Harmonics: ${system.name}`,
  };
}

/** The level-match offset the config asks for (dB added to B). */
export function configOffsetDb(ab: AbConfig): number {
  return ab.level.mode === "manual" || ab.level.mode === "measured" ? ab.level.offset_db : 0;
}

/**
 * Gains for a config: never boost, then one shared headroom cut. Auto keeps
 * the louder side's sample peak at or below -1 dBFS over the whole passage;
 * Fixed is the visitor's own cut.
 */
export function musicGains(ab: AbConfig, peakA: number, peakB: number): Omit<MusicLevel, "overs"> {
  const offset = configOffsetDb(ab);
  const auto = computeLevelGains(offset, peakA, peakB);
  const headroom = ab.headroom.mode === "fixed" ? Math.min(12, Math.max(0, ab.headroom.db)) : auto.headroom_db;
  // `+ 0` turns -0 into 0 for status readers.
  return { gain_a_db: auto.gain_a_db + 0, gain_b_db: auto.gain_b_db + 0, headroom_db: headroom + 0 };
}

/** Samples whose magnitude exceeds full scale after `linear`. */
export function oversAt(channels: readonly ArrayLike<number>[], linear: number): number {
  let count = 0;
  for (const channel of channels) {
    for (let i = 0; i < channel.length; i += 1) if (Math.abs(channel[i]! * linear) > 1) count += 1;
  }
  return count;
}

const FLOOR_DB = -120;

function toDb(linear: number): number {
  return linear > 0 ? Math.max(FLOOR_DB, 20 * Math.log10(linear)) : FLOOR_DB;
}

interface MeterInput {
  a: readonly Float32Array[];
  /** Side B, or null while only A plays. */
  b: readonly Float32Array[] | null;
  /** Play position, frames. */
  frame: number;
  /** Window length, frames (about 33 ms). */
  window: number;
  linearA: number;
  linearB: number;
  /** Current crossfade weight of B, 0..1. */
  weightB: number;
  /** Playback volume after the mix, linear. */
  volume: number;
  playing: boolean;
  /** During a blind run every field reads side A before its gain, so nothing depends on the side. */
  blind: boolean;
}

/** Meters at the play position, plus how many output samples reached full scale per channel. */
export function musicMeters(input: MeterInput): { meters: Meters; clipped: number[] } {
  const channels = input.a.length;
  const silent = (): { meters: Meters; clipped: number[] } => ({
    meters: {
      peak_db: Array(channels).fill(FLOOR_DB),
      rms_db: Array(channels).fill(FLOOR_DB),
      clipped: 0,
      clipped_ch: Array(channels).fill(0),
      input_peak_db: Array(channels).fill(FLOOR_DB),
      chain_peak_db: [],
      xruns: 0,
      dsp_load: 0,
    },
    clipped: Array(channels).fill(0),
  });
  const frames = input.a[0]?.length ?? 0;
  if (!input.playing || frames === 0) return silent();
  const end = Math.min(frames, Math.max(0, Math.round(input.frame)));
  const start = Math.max(0, end - Math.max(1, Math.round(input.window)));
  if (end <= start) return silent();
  const wB = input.blind || !input.b ? 0 : Math.min(1, Math.max(0, input.weightB));
  const gA = input.blind ? 1 : input.linearA * (1 - wB);
  const gB = input.blind || !input.b ? 0 : input.linearB * wB;
  const peak: number[] = [];
  const rms: number[] = [];
  const inPeak: number[] = [];
  const chainPeak: number[] = [];
  const clipped: number[] = [];
  for (let c = 0; c < channels; c += 1) {
    const a = input.a[c]!;
    const b = input.b?.[c];
    let pin = 0;
    let pch = 0;
    let sum = 0;
    let over = 0;
    for (let i = start; i < end; i += 1) {
      const x = a[i]!;
      const y = gA * x + (b ? gB * b[i]! : 0);
      const out = y * input.volume;
      const ax = Math.abs(x);
      const ay = Math.abs(y);
      if (ax > pin) pin = ax;
      if (ay > pch) pch = ay;
      sum += out * out;
      if (Math.abs(out) >= 1) over += 1;
    }
    inPeak.push(toDb(pin));
    chainPeak.push(toDb(pch));
    peak.push(toDb(pch * input.volume));
    rms.push(toDb(Math.sqrt(sum / (end - start))));
    clipped.push(input.blind ? 0 : over);
  }
  return {
    meters: {
      peak_db: peak,
      rms_db: rms,
      clipped: 0,
      clipped_ch: Array(channels).fill(0),
      input_peak_db: inPeak,
      chain_peak_db: chainPeak,
      xruns: 0,
      dsp_load: 0,
    },
    clipped,
  };
}

/** Peak level per column over all channels (0..1), for the passage picker. */
export function overviewPeaks(channels: readonly Float32Array[], columns: number): number[] {
  const frames = channels[0]?.length ?? 0;
  const out: number[] = [];
  if (frames === 0 || columns < 1) return out;
  for (let col = 0; col < columns; col += 1) {
    const start = Math.floor((col * frames) / columns);
    const end = Math.max(start + 1, Math.floor(((col + 1) * frames) / columns));
    let peak = 0;
    for (const channel of channels) {
      for (let i = start; i < end && i < frames; i += 1) {
        const v = Math.abs(channel[i]!);
        if (v > peak) peak = v;
      }
    }
    out.push(Math.min(1, peak));
  }
  return out;
}

/** Start (whole seconds) of the loudest window of `seconds` by overview energy. */
export function loudestStart(overview: readonly number[], trackSeconds: number, seconds: number): number {
  const latest = Math.max(0, trackSeconds - seconds);
  if (overview.length === 0 || latest <= 0) return 0;
  const perCol = trackSeconds / overview.length;
  const width = Math.max(1, Math.round(seconds / perCol));
  let best = 0;
  let bestSum = -1;
  for (let s = 0; s + width <= overview.length; s += 1) {
    let sum = 0;
    for (let i = s; i < s + width; i += 1) sum += overview[i]! * overview[i]!;
    if (sum > bestSum) {
      bestSum = sum;
      best = s;
    }
  }
  return Math.min(latest, Math.max(0, Math.floor(best * perCol)));
}

/** The draft passage clamped to the track on a 1 s grid. */
export function clampDraft(trackSeconds: number, start: number, seconds: number): { start: number; seconds: number } {
  const length = Math.min(seconds, trackSeconds);
  const latest = Math.max(0, trackSeconds - length);
  const s = Number.isFinite(start) ? Math.round(start) : 0;
  return { start: Math.min(latest, Math.max(0, s)), seconds: length };
}

export interface OriginInput {
  ab: AbConfig;
  systemId: MusicSystemId;
  startSeconds: number;
  seconds: number;
  sampleRate: number;
  channels: number;
  headroomDb: number;
}

const LEVEL_METHOD: Record<string, string> = {
  measured: "K-weighted, gated on A, whole passage",
  manual: "Manual offset",
  off: "No level match",
};

/** The blind export's `origin` block (design-demo-opus.md 3.5). Never the file name or an audio hash. */
export function musicOrigin(input: OriginInput): MusicOrigin {
  const round = (v: number, digits: number) => Math.round(v * 10 ** digits) / 10 ** digits;
  return {
    kind: "dsp-demo-browser",
    side_a: "Original: the passage as decoded by this browser, clipped at full scale",
    side_b: `Harmonics: isolated stage, stock system ${input.systemId}, drive 0 dB, rendered offline on this device`,
    artifact_sha256: HARMONICS_LOCK.sha256,
    abi: HARMONICS_LOCK.abi,
    passage: { start_s: round(input.startSeconds, 3), seconds: round(input.seconds, 3), rate: input.sampleRate, channels: input.channels },
    level: { method: LEVEL_METHOD[input.ab.level.mode] ?? input.ab.level.mode, offset_db: round(configOffsetDb(input.ab), 2), headroom_db: round(input.headroomDb, 2) },
    not_shown: "the output device or its volume, that other cues were hidden, or how closely the result carries to the native engine on other material",
  };
}
