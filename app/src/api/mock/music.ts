// "Your music" in the mock daemon. While a music engine is attached, the
// daemon keeps its protocol state (config, side, blind mask, level) and the
// engine makes it audible: A is the visitor's passage, B its offline
// Harmonics render. Calls for hidden features are refused (`MUSIC_CALLS`).
// With no engine attached nothing here runs, and the mock behaves as always.

import { clone } from "./fixtures";
import { flatChain } from "./model";
import { DaemonError, ErrorCode } from "../transport";
import { MUSIC_REFUSAL, musicCallClass, type MusicDelegate } from "../musicMode";
import type { Call } from "../generated/Call";
import type { AbConfig, AbStatus, EngineConfig, NowPlaying, Status, StreamInfo } from "../types";
import type { MockDaemon } from "./daemon";

/** What entering the mode set aside, restored when it ends. */
export interface MusicSaved {
  config: EngineConfig;
  streams: StreamInfo[];
  nowPlaying: NowPlaying | null;
  abSide: MockDaemon["abSide"];
}

/** The engine config while the mode is on: every stage off, no A/B until side B is rendered. */
export function musicConfig(base: EngineConfig): EngineConfig {
  const chain = flatChain();
  chain.eq = null;
  chain.harmonics = null;
  return {
    ...clone(base),
    dsp_enabled: true,
    chain,
    ab: null,
    active_preset: null,
    active_part_presets: {},
  };
}

export const musicMethods = {
  /** Attach the engine: save the simulated state, switch to the music config. */
  musicEnter(engine: MusicDelegate) {
    if (this.music) this.musicLeave();
    if (this.abMeasure) this.abMeasureEnd(null);
    this.musicSaved = {
      config: clone(this.config),
      streams: clone(this.streams),
      nowPlaying: clone(this.nowPlaying),
      abSide: this.abSide,
    };
    this.music = engine;
    this.config = musicConfig(this.config);
    this.abSide = "a";
    this.abBlind = false;
    this.abOvers = { a: 0, b: 0 };
    this.abMeasureError = null;
    this.streams = [];
    this.nowPlaying = null;
    engine.setBlind(false);
    engine.setVolume(this.volume.volume_db, this.volume.muted);
    this.emitConfig();
    this.emit({ event: "streams", data: this.visibleStreams() });
    this.emit({ event: "now_playing", data: null });
    this.emitStatus(true);
  },

  /** Detach the engine and restore the simulated state exactly as it was. */
  musicLeave() {
    const saved = this.musicSaved;
    this.music = null;
    this.musicSaved = null;
    this.abBlind = false;
    this.abOvers = { a: 0, b: 0 };
    if (this.abMeasure) this.abMeasureEnd(null);
    this.abMeasureError = null;
    if (saved) {
      this.config = saved.config;
      this.streams = saved.streams;
      this.nowPlaying = saved.nowPlaying;
      this.abSide = saved.abSide;
    }
    this.emitConfig();
    this.emit({ event: "streams", data: this.visibleStreams() });
    this.emit({ event: "now_playing", data: this.nowPlaying });
    this.emitStatus(true);
  },

  /** The engine's side B changed or went away: A/B is off until the slice sends `set_ab` again. */
  musicPairChanged() {
    if (!this.music) return;
    const expected = this.music.expectedB();
    const ab = this.config.ab;
    if (ab && expected && JSON.stringify(ab.b) === JSON.stringify(expected.b)) return;
    if (!ab) {
      this.emitStatus();
      return;
    }
    this.config.ab = null;
    this.abSide = "a";
    this.abBlind = false;
    this.abOvers = { a: 0, b: 0 };
    this.music.setBlind(false);
    this.music.select("a", 0);
    this.music.applyLevel(null);
    this.emitConfig();
  },

  /** Refuse a hidden feature's call. Returns true when the call is the music engine's to handle. */
  musicGuard(call: Call): boolean {
    if (!this.music) return false;
    const cls = musicCallClass(call.method);
    if (cls === "refused" || cls === null) throw new DaemonError(ErrorCode.BAD_STATE, MUSIC_REFUSAL);
    return cls === "real";
  },

  /** `set_ab` with your music: only the rendered side B, and no analytic level match. */
  musicSetAb(params: AbConfig | null): AbStatus {
    const engine = this.music!;
    if (params == null) throw new DaemonError(ErrorCode.BAD_STATE, "A/B stays on with your music: side B is the Harmonics render of your passage");
    const expected = engine.expectedB();
    if (!expected) throw new DaemonError(ErrorCode.BAD_STATE, "Side B is still rendering");
    if (JSON.stringify(params.b) !== JSON.stringify(expected.b)) {
      throw new DaemonError(ErrorCode.BAD_STATE, "Side B is the Harmonics render of your passage; other sides are not available here");
    }
    let level = params.level;
    if (level.mode === "analytic") this.bad("Analytic level matching is not available with your music: use Measured, Manual or Off");
    if (level.mode === "manual" && !(Number.isFinite(level.offset_db) && Math.abs(level.offset_db) <= 60)) this.bad("offset_db must be within ±60 dB");
    if (level.mode === "measured") {
      const m = engine.measurement();
      if (!m) throw new DaemonError(ErrorCode.BAD_STATE, "no match: this passage is too quiet to measure");
      level = { mode: "measured", offset_db: Math.round(m.offset_db * 100) / 100, seconds: Math.round(m.seconds * 10) / 10 };
    }
    const headroom = params.headroom ?? { mode: "auto" };
    if (headroom.mode === "fixed" && !(headroom.db >= 0 && headroom.db <= 12)) this.bad("headroom must be 0 to 12 dB");
    if (this.abMeasure) this.abMeasureEnd(null);
    this.config.ab = { b: clone(expected.b), label: expected.label, level, headroom };
    this.abOvers = { a: 0, b: 0 };
    this.abBlind = false;
    engine.setBlind(false);
    engine.applyLevel(this.config.ab);
    engine.select(this.abSide, 0);
    this.emitConfig();
    return this.abStatus();
  },

  /** `ab_measure` with your music: the whole passage was measured when B rendered, so a start locks at once. */
  musicMeasure(p: { cancel?: boolean; accept?: boolean }): AbStatus | null {
    const engine = this.music!;
    if (!this.config.ab) throw new DaemonError(ErrorCode.INVALID_PARAMS, "A/B is not configured");
    if (p.cancel && p.accept) throw new DaemonError(ErrorCode.INVALID_PARAMS, "ab_measure: cancel and accept exclude each other");
    if (p.cancel) {
      this.emitStatus();
      return this.status().ab;
    }
    if (p.accept) throw new DaemonError(ErrorCode.BAD_STATE, "no A/B level measurement is running");
    if (this.abBlind) throw new DaemonError(ErrorCode.BAD_STATE, "a blind test is running: the level is locked");
    const m = engine.measurement();
    if (!m) {
      this.abMeasureError = "no match: this passage is too quiet to measure";
      this.emitStatus();
      return this.status().ab;
    }
    this.abMeasureError = null;
    this.abMeasureLock(m.offset_db, m.seconds);
    return this.status().ab;
  },

  /** `ab_blind` with your music: a run starts only on a finished, level-matched pair. */
  musicBlind(enabled: boolean) {
    const engine = this.music!;
    if (enabled) {
      if (!this.config.ab) throw new DaemonError(ErrorCode.INVALID_PARAMS, "A/B is not configured");
      const expected = engine.expectedB();
      if (engine.rendering() || engine.busy() || !expected || JSON.stringify(expected.b) !== JSON.stringify(this.config.ab.b)) {
        throw new DaemonError(ErrorCode.BAD_STATE, "Side B is not ready for a blind test yet");
      }
    }
    this.abBlind = enabled && !!this.config.ab;
    engine.setBlind(this.abBlind);
  },

  /** `status.ab` with your music: the real gains, shared headroom and overs. */
  musicAbStatus(): AbStatus | null {
    const ab = this.config.ab;
    if (!ab || !this.music) return null;
    const blind = this.abBlind;
    const offset = ab.level.mode === "manual" || ab.level.mode === "measured" ? ab.level.offset_db : 0;
    const level = this.music.level(ab);
    return {
      enabled: true,
      current: blind ? null : this.abSide,
      blind,
      offset_db: offset,
      gain_a_db: level.gain_a_db,
      gain_b_db: level.gain_b_db,
      headroom_db: level.headroom_db,
      headroom_bound_db: null,
      overs: blind ? { a: 0, b: 0 } : { ...level.overs },
      level: ab.level,
      measuring: null,
      measure_error: this.abMeasureError,
      error: null,
    };
  },

  /** What status reports while the mode is on: no simulated load, rates or errors. */
  musicStatus(st: Status): Status {
    const engine = this.music!;
    const rate = engine.sampleRate() ?? st.graph_rate;
    return {
      ...st,
      state: engine.playing() ? "playing" : "ready",
      error: null,
      graph_rate: rate,
      output_rate: rate,
      rate_ratio: { up: 1, down: 1 },
      dsp_load: 0,
      rt_load_max: 0,
      xruns: 0,
      latency_ms: 0,
      filter_latency_ms: 0,
      overload: null,
      ab: this.musicAbStatus(),
    };
  },
} satisfies ThisType<MockDaemon>;

export type MusicSlice = typeof musicMethods;
