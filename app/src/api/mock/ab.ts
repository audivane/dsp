// A/B: both sides' status and level, the level measurement, and the mock's
// simulated overloads and track change.

import { chainB } from "./model";
import { clone } from "./fixtures";
import { profileChannelResponseDb } from "../../lib/eq/eqmath";
import type { AbStatus, ChainConfig, OverloadReport } from "../types";
import type { MockDaemon } from "./daemon";

export const abMethods = {
  /**
   * Like the daemon after a second over real time: the upsampler is
   * switched off in the engine (the saved config is kept) and an
   * `overload` event goes to status subscribers. Mock only (tests, demo).
   */
  simulateOverload(load = 1.4) {
    const upsampling = this.config.chain.upsampler.target !== "off";
    const pct = `${Math.round(load * 100)}%`;
    this.overloadEpisodes += 1;
    this.overload = {
      stage: upsampling ? "upsampler" : "chain",
      output_rate: this.status().output_rate,
      load,
      action: upsampling ? "upsampler_off" : "bypass",
      message: upsampling
        ? `The engine switched the upsampler off: it needed more CPU than real time allows (load ${pct}). Your setting is kept; lower the taps or the output rate.`
        : `The engine switched DSP off: the chain needed more CPU than real time allows (load ${pct}). Your settings are kept; make the chain lighter.`,
      episode: this.overloadEpisodes,
      applied: true,
      source_rate: this.status().graph_rate,
    };
    this.emit({ event: "overload", data: clone(this.overload) as OverloadReport });
    this.emitStatus();
  },
  /**
   * The fallback's first step while A/B is on: A/B off, chain A kept (the
   * config keeps side B). Mock only (tests, demo).
   */
  simulateAbOverload(load = 1.4) {
    if (!this.config.ab) return this.simulateOverload(load);
    this.overloadEpisodes += 1;
    this.overload = {
      stage: "ab",
      output_rate: this.status().output_rate,
      load,
      action: "ab_off",
      message: `The engine turned A/B off and kept chain A: both sides together needed more CPU than real time allows (load ${Math.round(load * 100)}%). Your settings are kept; a new side B (a lighter filter, say) tries again.`,
      episode: this.overloadEpisodes,
      applied: true,
      source_rate: this.status().graph_rate,
    };
    this.abSide = "a";
    this.emit({ event: "overload", data: clone(this.overload) as OverloadReport });
    this.emitStatus();
  },
  /** Overs counted to each side, as after limiter events (until the next `set_ab` or `ab_select`). Mock only. */
  simulateAbOvers(a: number, b: number) {
    this.abOvers = { a, b };
    this.emitStatus();
  },
  abPair(): string | null {
    const ab = this.config.ab;
    return ab ? JSON.stringify([this.config.chain, ab.b, ab.headroom]) : null;
  },
  abMeasureStart(max: number) {
    this.abMeasureEnd(null);
    const silent = this.measureSilentB || (typeof location !== "undefined" && new URLSearchParams(location.search).get("measure") === "silent");
    const timer = setInterval(() => this.abMeasureTick(), 250);
    this.abMeasure = { seconds: 0, max, target: this.abOffset(), offset: null, stable: false, history: [], pair: this.abPair() ?? "", timer };
    if (silent) this.abMeasure.target = Number.NaN;
  },
  abMeasureEnd(error: string | null) {
    if (this.abMeasure) clearInterval(this.abMeasure.timer);
    this.abMeasure = null;
    this.abMeasureError = error;
  },
  abMeasureLock(offset: number, seconds: number) {
    this.abMeasureEnd(null);
    if (this.config.ab) this.config.ab.level = { mode: "measured", offset_db: Math.round(offset * 100) / 100, seconds: Math.round(seconds * 10) / 10 };
    this.music?.applyLevel(this.config.ab);
    this.emitConfig();
  },
  /** One control-plane tick: 2 s more of contributing audio. */
  abMeasureTick() {
    const m = this.abMeasure;
    if (!m || !this.running) return;
    if (m.stable && m.offset !== null) return this.abMeasureLock(m.offset, m.seconds);
    m.seconds = Math.min(m.max, m.seconds + 2);
    if (!Number.isNaN(m.target)) {
      m.offset = m.target + 0.9 * Math.exp(-m.seconds / 5) * Math.cos(m.seconds * 0.8);
      m.history.push([m.seconds, m.offset]);
      const recent = m.history.filter(([t]) => t >= m.seconds - 10).map(([, o]) => o);
      m.stable = m.seconds >= 20 && Math.max(...recent) - Math.min(...recent) < 0.1;
    }
    if (m.seconds >= m.max) {
      if (m.offset === null) {
        this.abMeasureEnd(`no match: B stayed silent over ${m.seconds.toFixed(0)} s of A`);
        this.emitStatus();
      } else this.abMeasureLock(m.offset, m.seconds);
      return;
    }
    this.emitStatus();
  },
  /** Mock only: the player moves to another track (a running measurement is cancelled). */
  simulateTrackChange(title = "Hammers") {
    if (this.nowPlaying) this.nowPlaying = { ...this.nowPlaying, title };
    this.emit({ event: "now_playing", data: this.nowPlaying });
    if (this.abMeasure) this.abMeasureEnd("cancelled: the track changed");
    this.emitStatus();
  },
  /** Never boost: the louder side is cut (no shared headroom in the mock). */
  abStatus(): AbStatus {
    if (this.music && this.config.ab) return this.musicAbStatus()!;
    const o = this.abOffset();
    const gain_a_db = Math.min(0, -o);
    if (!this.config.ab) this.abBlind = false;
    const blind = this.abBlind;
    return {
      enabled: true,
      current: blind ? null : this.abSide,
      blind,
      offset_db: o,
      gain_a_db,
      gain_b_db: Math.min(0, gain_a_db + o),
      headroom_db: 0,
      headroom_bound_db: null,
      overs: blind ? { a: 0, b: 0 } : { ...this.abOvers },
      level: this.config.ab?.level ?? { mode: "analytic", weighting: "k" },
      measuring: this.abMeasure
        ? { seconds: this.abMeasure.seconds, offset_db: this.abMeasure.offset === null ? null : Math.round(this.abMeasure.offset * 1000) / 1000, stable: this.abMeasure.stable, max_seconds: this.abMeasure.max }
        : null,
      measure_error: this.abMeasureError,
      error: null,
    };
  },
  abOffset(): number {
    const ab = this.config.ab;
    if (!ab) return 0;
    if (ab.level.mode === "off") return 0;
    if (ab.level.mode === "manual" || ab.level.mode === "measured") return ab.level.offset_db;
    const loud = (c: ChainConfig) => {
      const eq = c.eq;
      if (!eq) return 0;
      const freqs = [100, 300, 1000, 3000, 6000];
      const l = profileChannelResponseDb(eq, 0, 48000, freqs);
      const r = profileChannelResponseDb(eq, 1, 48000, freqs);
      return (l.reduce((a, b) => a + b, 0) + r.reduce((a, b) => a + b, 0)) / (2 * freqs.length);
    };
    return Math.round((loud(this.config.chain) - loud(chainB(ab, this.config.chain))) * 10) / 10;
  },
} satisfies ThisType<MockDaemon>;

export type AbSlice = typeof abMethods;
