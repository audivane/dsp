// "Your music" in the browser demo: what the rest of the app knows about it.
//
// The engine itself (`api/music`) is demo-only and reached through one gated
// dynamic import (`api/music/load.ts`). This file is always bundled and
// holds no audio code: the protocol call table the mock daemon enforces, the
// narrow interfaces the daemon and the store use to talk to the engine, and
// the build flag.

import type { Call } from "./generated/Call";
import type { AbConfig, AbSide, Meters } from "./types";

/** True only in a demo build made with `VITE_DSP_DEMO_MUSIC=1`. */
export function musicBuildEnabled(): boolean {
  return import.meta.env.VITE_DSP_DEMO_MUSIC === "1";
}

/**
 * How each protocol call behaves while "Your music" is on:
 *
 * - `real`: drives or reports the real render and playback (or, for config
 *   and status, describes them truthfully).
 * - `unaffected`: a read the mock answers as always. Nothing it returns is
 *   shown in this mode (its pages are hidden), and it changes nothing.
 * - `refused`: a hidden feature or a change to the simulated engine. The
 *   mock answers `BAD_STATE` with `MUSIC_REFUSAL`.
 *
 * Typed over the generated `Call` union, so a new protocol method does not
 * compile until it is classified here.
 */
const MUSIC_CALLS = {
  // Real: the A/B engine, level, volume and the truthful reads.
  status: "real",
  get_config: "real",
  set_ab: "real",
  ab_select: "real",
  ab_blind: "real",
  ab_measure: "real",
  set_volume: "real",
  set_volume_guarded: "real",
  meters: "real",
  subscribe: "real",

  // Unaffected reads.
  harmonics_presets: "unaffected",
  harmonics_systems: "unaffected",
  harmonics_circuit_presets: "unaffected",
  list_presets: "unaffected",
  get_preset: "unaffected",
  list_devices: "unaffected",
  list_streams: "unaffected",
  now_playing: "unaffected",
  get_follower_limit: "unaffected",
  get_output_eq: "unaffected",
  get_hardware_volume: "unaffected",
  list_stems_models: "unaffected",
  uploads_list: "unaffected",
  bundle_show: "unaffected",
  measure_status: "unaffected",

  // Refused: chain and engine edits.
  set_config: "refused",
  set_codec: "refused",
  set_crossfeed: "refused",
  set_eq: "refused",
  set_convolution: "refused",
  set_convolution_safety: "refused",
  set_upsampler: "refused",
  set_speaker: "refused",
  set_pitch: "refused",
  set_harmonics: "refused",
  set_limiter: "refused",
  set_dsp_enabled: "refused",
  set_output: "refused",
  set_formats: "refused",
  set_keep_dac_awake: "refused",
  set_lead_mode: "refused",
  set_rate: "refused",
  set_device: "refused",
  set_varispeed: "refused",
  set_stems: "refused",
  import_stems_model: "refused",
  remove_stems_model: "refused",
  set_max_followers: "refused",
  set_follower: "refused",
  set_output_eq: "refused",
  set_hardware_volume: "refused",
  step_hardware_volume: "refused",
  assign_devices: "refused",
  route: "refused",
  set_stream_volume: "refused",
  set_routing_mode: "refused",
  release_device: "refused",
  acquire_device: "refused",
  play_windows_input: "refused",
  shutdown: "refused",
  // Refused: presets would load simulated chains.
  save_preset: "refused",
  load_preset: "refused",
  blank_preset: "refused",
  delete_preset: "refused",
  rename_preset: "refused",
  import_apo: "refused",
  // Refused: simulated measurements, plots and the live panel.
  detect_tuning: "refused",
  harmonics_fit_sources: "refused",
  harmonics_stock_curve_gain: "refused",
  harmonics_fit_start: "refused",
  harmonics_fit_poll: "refused",
  harmonics_fit_cancel: "refused",
  harmonics_fit_apply: "refused",
  harmonics_custom_import: "refused",
  harmonics_custom_reset: "refused",
  harmonics_readout: "refused",
  harmonics_spectrum: "refused",
  harmonics_live: "refused",
  conv_response: "refused",
  upsampler_response: "refused",
  resolve_design: "refused",
  check_design: "refused",
  self_test: "refused",
  measure_play: "refused",
  measure_stop: "refused",
  measure_run: "refused",
  bundle_load: "refused",
  bundle_unload: "refused",
  bundle_ab: "refused",
  bundle_gain: "refused",
  bundle_enable: "refused",
  uploads_remove: "refused",
} as const satisfies Record<Call["method"], "real" | "unaffected" | "refused">;

export type MusicCallClass = (typeof MUSIC_CALLS)[keyof typeof MUSIC_CALLS];

/** The class of a method name, or null when the table does not know it. */
export function musicCallClass(method: string): MusicCallClass | null {
  return Object.prototype.hasOwnProperty.call(MUSIC_CALLS, method) ? MUSIC_CALLS[method as Call["method"]] : null;
}

export const MUSIC_REFUSAL = "Not available with your music in the browser demo";

/** The two systems phase 1 renders (the pinned artifact's allowlist). */
export const MUSIC_SYSTEM_IDS = ["set_amp", "class_a_ss_amp"] as const;
export type MusicSystemId = (typeof MUSIC_SYSTEM_IDS)[number];

/** The level numbers the daemon reports for the current pair. */
export interface MusicLevel {
  gain_a_db: number;
  gain_b_db: number;
  /** Positive shared cut, dB. */
  headroom_db: number;
  /** Samples over full scale on each side after its gains, over the whole passage. */
  overs: { a: number; b: number };
}

/**
 * What the mock daemon asks of the music engine while the mode is on. The
 * daemon keeps the protocol state (config, side, blind mask) and calls these
 * to make it audible.
 */
export interface MusicDelegate {
  /** Side B the engine has rendered and offers now, or null (none yet, or rendering). */
  expectedB(): Pick<AbConfig, "b" | "label"> | null;
  /** The measured offset over the whole passage for the offered pair. */
  measurement(): { offset_db: number; seconds: number } | null;
  /** True while a render runs (side B may change). */
  rendering(): boolean;
  /** True while the engine is decoding or preparing a passage (the offered pair may be withdrawn). */
  busy(): boolean;
  /** Apply the config's level match and headroom to the gains. */
  applyLevel(ab: AbConfig | null): void;
  /** The gains and overs `status.ab` reports for this config. */
  level(ab: AbConfig): MusicLevel;
  /** Switch sides with the app's crossfade; starts playback when stopped. */
  select(side: AbSide, crossfadeMs: number): void;
  setBlind(blind: boolean): void;
  setVolume(volumeDb: number, muted: boolean): void;
  meters(blind: boolean): Meters;
  playing(): boolean;
  sampleRate(): number | null;
}

/** What the engine tells the daemon. */
export interface MusicDaemonHooks {
  /** The offered side B changed or went away (a new passage or system). */
  pairChanged(): void;
  /** Playback started or stopped. */
  playingChanged(): void;
}

export type MusicPassagePhase = "file" | "decoding" | "picking" | "preparing" | "ready";

export interface MusicSystemInfo {
  id: MusicSystemId;
  name: string;
  gear: string;
  sound: string;
}

export interface MusicRenderProgress {
  systemId: MusicSystemId;
  phase: "loading" | "constructing" | "rendering" | "analysing";
  done: number;
  total: number;
  /** Projected seconds left, once the speed probe has measured. */
  etaSeconds: number | null;
  band: "continue" | "show-eta" | "stop" | null;
}

/** The engine's state for the Your music view (plain data, copied into the store). */
export interface MusicSnapshot {
  phase: MusicPassagePhase;
  file: { name: string; seconds: number; channels: 1 | 2; sampleRate: number } | null;
  /** Peak level per column of the whole track, 0..1. */
  overview: number[] | null;
  /** The passage being picked (seconds). */
  draft: { start: number; seconds: number };
  /** The passage in use, once chosen. */
  passage: { start: number; seconds: number; clippedSamples: number } | null;
  auditioning: boolean;
  systemId: MusicSystemId;
  render: MusicRenderProgress | null;
  /** A shorter passage to offer on a slow device (15 then 10 s). */
  offer: 15 | 10 | null;
  /** The render was stopped because this device is too slow for it. */
  tooSlow: boolean;
  /** The pair on offer: side B is rendered, measured and checked. */
  pair: {
    systemId: MusicSystemId;
    renderSeconds: number;
    realtimeFactor: number | null;
    polarityInverted: boolean;
    measured: boolean;
  } | null;
  playing: boolean;
  loop: boolean;
  error: string | null;
}

/** What the store's music slice uses. */
export interface MusicEngineHandle extends MusicDelegate {
  snapshot(): MusicSnapshot;
  subscribe(listener: () => void): () => void;
  attach(hooks: MusicDaemonHooks): void;
  systems(): MusicSystemInfo[];
  pickFile(file: File): Promise<void>;
  setDraft(start: number, seconds?: number): void;
  audition(on: boolean): void;
  usePassage(): Promise<void>;
  changePassage(): Promise<void>;
  /** Re-cut the passage at a shorter length (the slow-device offer) and render again. */
  shortenPassage(seconds: 15 | 10): Promise<void>;
  pickSystem(id: MusicSystemId): void;
  cancelRender(): void;
  play(): void;
  pause(): void;
  seek(seconds: number): void;
  setLoop(loop: boolean): void;
  position(): number;
  duration(): number;
  /** The export's `origin` block for a blind run on this pair. */
  origin(ab: AbConfig | null): MusicOrigin | null;
  dispose(): void;
}

/** `origin` in a blind export from Your music (`audivane-blind-1` stays the format). */
export interface MusicOrigin {
  kind: "dsp-demo-browser";
  side_a: string;
  side_b: string;
  artifact_sha256: string;
  abi: number;
  passage: { start_s: number; seconds: number; rate: number; channels: number };
  level: { method: string; offset_db: number; headroom_db: number };
  not_shown: string;
}
