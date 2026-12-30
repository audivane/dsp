// The local file player of the in-page engine: the contract between the
// player implementation (engine side, S8b) and the player view (S9).
//
// The player is not part of the daemon protocol. It feeds the engine's DSP
// endpoint like a desktop app playing into Audivane, so `now_playing`,
// `list_streams` and the status bar keep working through the protocol.

import type { PlayerStems, StemTier } from "./player-stems";
import type { PhysicalDesign } from "../../lib/physicalDesign";
import type { EngineConfig } from "../types";

export interface WavExportOptions {
  /** Model and mixer snapshot. A stem index selects one dry stereo output. */
  stems?: PlayerStems;
  stemIndex?: number;
  destination: boolean;
  tail: boolean;
  speaker?: File;
  physicalDesign?: PhysicalDesign;
  matchLevel?: boolean;
  driveDb: number;
  trimDb: number;
}

/** One track in the queue, as read from the file's own tags and header. */
export interface PlayerTrack {
  /** Engine path of the mounted file, `/music/<n>`. */
  path: string;
  /** The picked file's name, shown when the file has no title tag. */
  fileName: string;
  title: string | null;
  artist: string | null;
  album: string | null;
  /** Track number as written in the file (for example "7/12"). */
  track: string | null;
  /** Codec or container, for example "FLAC", "MP3", "AAC". */
  format: string;
  /** The file's own sample rate; the engine never resamples before DSP. */
  sampleRate: number;
  channels: number;
  /** Bits per sample for lossless files, null for lossy. */
  bitDepth: number | null;
  /** Seconds, or null when the file does not declare its length. */
  duration: number | null;
  /** An object URL for embedded cover art, or null. Revoked on queue clear. */
  coverUrl: string | null;
}

export type RepeatMode = "off" | "all" | "one";

export interface PlayerState {
  queue: PlayerTrack[];
  /** Index into `queue` of the current track, or -1 when the queue is empty. */
  index: number;
  playing: boolean;
  /** Seconds into the current track, as heard (after queued output latency). */
  position: number;
  /** True while the player waits for decoded audio or for render ahead. */
  buffering: boolean;
  /** 0..1 progress while a deep output lead fills before playback, else null. */
  bufferingProgress: number | null;
  repeat: RepeatMode;
  shuffle: boolean;
  /** Last error for the current track (unreadable file, unsupported format), or null. */
  error: string | null;
}

export interface EnginePlayer {
  prepareStems?(tier: StemTier, signal: AbortSignal): Promise<void>;
  setStems?(mix: PlayerStems | null): void;
  /** Render one mounted track offline. Leave the queue and live chain unchanged. */
  exportWav?(trackPath: string, cfg: EngineConfig, options: WavExportOptions, signal: AbortSignal): Promise<Blob>;
  /** Mount picked files read-only, read their tags and append them to the queue. */
  add(files: File[]): Promise<PlayerTrack[]>;
  /** Remove one track, or clear the whole queue when `index` is omitted. */
  remove(index?: number): void;
  /** Move a track within the queue. */
  move(from: number, to: number): void;
  /** Start playing `index` from the start (or from `position` seconds). */
  playIndex(index: number, position?: number): void;
  play(): void;
  pause(): void;
  /** Seek within the current track, in seconds. */
  seek(position: number): void;
  next(): void;
  previous(): void;
  setRepeat(mode: RepeatMode): void;
  setShuffle(on: boolean): void;
  state(): PlayerState;
  /** Subscribe to state changes (position updates at most 10 per second). Returns an unsubscribe function. */
  subscribe(listener: (state: PlayerState) => void): () => void;
}
