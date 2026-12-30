/**
 * Web Audio player for "Your music".
 *
 * Graph (both sides share one AudioContext timeline):
 *
 *   srcA (Original) -> levelA -> fadeA \
 *                                       -> master (volume) -> destination
 *   srcB (Harmonics) -> levelB -> fadeB /
 *
 * Both sources start together at the same `when` and `offset`, so they stay
 * sample-locked for the whole passage; A/B selection only changes
 * complementary fade gains. A switch uses the app's equal-gain raised-cosine
 * crossfade (10 ms, 64-point curve): `wB = from + (to - from)(0.5 - 0.5 cos
 * (pi t))`, `wA = 1 - wB`, matching `Fade` in `dsp-core/src/chain/ab.rs`.
 * The 64 points are scheduled as `setValueAtTime(p0, when)` followed by
 * `linearRampToValueAtTime` events rather than a `setValueCurveAtTime` curve,
 * so `cancelScheduledValues(when)` cleanly removes an in-progress fade in
 * every browser. A switch during a fade starts from the weight computed from
 * our own schedule, cancels scheduled values and then schedules the new ramps
 * (which also works in Firefox, where `cancelAndHoldAtTime` is missing).
 */

import { dbToLinear } from "./level";
import { MusicError } from "./errors";

const CROSSFADE_MS = 10;
const CROSSFADE_POINTS = 64;
/** Level/volume moves settle in about 20 ms. */
export const GAIN_RAMP_MS = 20;

export interface CrossfadeCurves {
  readonly a: Float32Array;
  readonly b: Float32Array;
}

/**
 * Complementary raised-cosine curves from `fromWeightB` to `toWeightB`.
 * `a` is `1 - b` at every point; the 64-point default matches the engine's
 * 10 ms `Fade`.
 */
function crossfadeCurves(
  fromWeightB: number,
  toWeightB: number,
  points: number = CROSSFADE_POINTS,
): CrossfadeCurves {
  if (!Number.isInteger(points) || points < 2) {
    throw new MusicError("invalid-input", "A crossfade curve needs at least two points.");
  }
  if (!Number.isFinite(fromWeightB) || !Number.isFinite(toWeightB)) {
    throw new MusicError("invalid-input", "Crossfade weights must be finite.");
  }
  const a = new Float32Array(points);
  const b = new Float32Array(points);
  for (let i = 0; i < points; i += 1) {
    const t = i / (points - 1);
    const shape = 0.5 - 0.5 * Math.cos(Math.PI * t);
    const weightB = fromWeightB + (toWeightB - fromWeightB) * shape;
    const weightA = 1 - weightB;
    b[i] = weightB;
    a[i] = weightA;
  }
  return { a, b };
}

/** Mutable model of the current fade schedule (used to read the current weight). */
interface FadeModel {
  fromB: number;
  toB: number;
  start: number;
  duration: number;
}

function weightAt(model: FadeModel, time: number): number {
  if (model.duration <= 0 || time >= model.start + model.duration) return model.toB;
  if (time <= model.start) return model.fromB;
  const t = (time - model.start) / model.duration;
  const shape = 0.5 - 0.5 * Math.cos(Math.PI * t);
  return model.fromB + (model.toB - model.fromB) * shape;
}

export type PlayerSide = "a" | "b";

export interface MusicPlayerLevel {
  readonly gainADb: number;
  readonly gainBDb: number;
  /** Positive shared from-headroom cut, dB. */
  readonly headroomDb?: number;
}

export class MusicPlayer {
  readonly #context: BaseAudioContext;
  readonly #levelA: GainNode;
  readonly #levelB: GainNode;
  readonly #fadeA: GainNode;
  readonly #fadeB: GainNode;
  readonly #master: GainNode;

  #a: AudioBuffer | null = null;
  #b: AudioBuffer | null = null;
  #sources: { a: AudioBufferSourceNode; b: AudioBufferSourceNode } | null = null;
  #playing = false;
  #startedAt = 0;
  #offset = 0;
  #loop = false;
  #selected: PlayerSide = "a";
  #fade: FadeModel = { fromB: 0, toB: 0, start: 0, duration: 0 };
  #level: MusicPlayerLevel = { gainADb: 0, gainBDb: 0, headroomDb: 0 };
  #volumeDb = 0;
  #muted = false;
  #crossfadeMs: number;
  #duration = 0;
  #disposed = false;

  constructor(context: BaseAudioContext, options: { crossfadeMs?: number } = {}) {
    this.#context = context;
    this.#crossfadeMs = options.crossfadeMs ?? CROSSFADE_MS;
    this.#levelA = context.createGain();
    this.#levelB = context.createGain();
    this.#fadeA = context.createGain();
    this.#fadeB = context.createGain();
    this.#master = context.createGain();
    this.#levelA.connect(this.#fadeA);
    this.#levelB.connect(this.#fadeB);
    this.#fadeA.connect(this.#master);
    this.#fadeB.connect(this.#master);
    this.#master.connect(context.destination);
    this.#levelA.gain.value = 1;
    this.#levelB.gain.value = 1;
    this.#fadeA.gain.value = 1;
    this.#fadeB.gain.value = 0;
    this.#master.gain.value = 1;
  }

  get context(): BaseAudioContext {
    return this.#context;
  }
  get duration(): number {
    return this.#duration;
  }
  get playing(): boolean {
    return this.#playing;
  }
  get selected(): PlayerSide {
    return this.#selected;
  }
  get loop(): boolean {
    return this.#loop;
  }

  /** Load the two sample-aligned AudioBuffers (same rate/frames/channels, e.g. mono or stereo). */
  loadBuffers(a: AudioBuffer, b: AudioBuffer): void {
    this.#assertAlive();
    if (a.sampleRate !== b.sampleRate || a.length !== b.length || a.numberOfChannels !== b.numberOfChannels) {
      throw new MusicError(
        "invalid-input",
        "Original and Harmonics buffers must share sample rate, frame count and channel count.",
      );
    }
    const position = this.#playing ? this.position() : this.#offset;
    this.#a = a;
    this.#b = b;
    this.#duration = a.duration;
    if (this.#playing) {
      this.#stopSources();
      this.#offset = Math.min(position, this.#duration);
      this.#startSources(this.#context.currentTime, this.#offset);
    } else {
      this.#offset = Math.min(this.#offset, this.#duration);
    }
  }

  /** Start both sides together at `when` (default now) from `offsetSeconds`. */
  play(when: number = this.#context.currentTime, offsetSeconds: number = this.#offset): void {
    this.#assertAlive();
    if (this.#a === null || this.#b === null) {
      throw new MusicError("invalid-input", "Load both buffers before playing.");
    }
    if (this.#playing) this.#stopSources();
    const offset = this.#clampOffset(offsetSeconds);
    this.#setFadeImmediate(this.#selected === "b" ? 1 : 0, when);
    this.#offset = offset;
    this.#startSources(when, offset);
  }

  pause(): void {
    if (!this.#playing) return;
    this.#offset = this.position();
    this.#stopSources();
  }

  stop(): void {
    if (this.#playing) this.#stopSources();
    this.#offset = 0;
  }

  seek(offsetSeconds: number): void {
    this.#assertAlive();
    const offset = this.#clampOffset(offsetSeconds);
    this.#offset = offset;
    if (this.#playing) {
      this.#stopSources();
      const when = this.#context.currentTime;
      const currentB = weightAt(this.#fade, when);
      this.#setFadeImmediate(currentB, when);
      this.#startSources(when, offset);
    }
  }

  setLoop(loop: boolean): void {
    this.#loop = loop;
    if (this.#sources !== null) {
      for (const source of [this.#sources.a, this.#sources.b]) {
        source.loop = loop;
        source.loopStart = 0;
        source.loopEnd = this.#duration;
      }
    }
  }

  /** Position within the passage, seconds (wraps when looping). */
  position(): number {
    if (!this.#playing || this.#duration <= 0) return this.#offset;
    const elapsed = Math.max(0, this.#context.currentTime - this.#startedAt);
    const pos = this.#offset + elapsed;
    if (this.#loop) {
      return pos >= this.#duration ? pos % this.#duration : pos;
    }
    return Math.min(this.#duration, pos);
  }

  /** Current B weight at `now` (or context time), read from our own fade model. */
  currentWeightB(time: number = this.#context.currentTime): number {
    return weightAt(this.#fade, time);
  }

  /**
   * Switch sides. Both sides always play; only fade gains move, with the app's
   * raised-cosine crossfade over `crossfadeMs` (default 10 ms). Calling during
   * a fade starts from the current weight.
   */
  select(side: PlayerSide, crossfadeMs: number = this.#crossfadeMs): void {
    this.#assertAlive();
    if (side !== "a" && side !== "b") {
      throw new MusicError("invalid-input", `Unknown A/B side ${String(side)}.`);
    }
    if (!Number.isFinite(crossfadeMs) || crossfadeMs < 0) {
      throw new MusicError("invalid-input", "Crossfade time must be finite and non-negative.");
    }
    const when = this.#context.currentTime;
    const target = side === "b" ? 1 : 0;
    const current = weightAt(this.#fade, when);
    this.#selected = side;

    if (crossfadeMs === 0 || target === current) {
      this.#setFadeImmediate(target, when);
      return;
    }
    const duration = crossfadeMs / 1000;
    const curves = crossfadeCurves(current, target, CROSSFADE_POINTS);

    // Firefox lacks cancelAndHoldAtTime: hold from our own model instead.
    // Ramps cancel cleanly with cancelScheduledValues(when); a value curve
    // scheduled before `when` can stay active and reject new events.
    for (const [param, curve] of [
      [this.#fadeA.gain, curves.a],
      [this.#fadeB.gain, curves.b],
    ] as const) {
      param.cancelScheduledValues(when);
      param.setValueAtTime(curve[0]!, when);
      for (let i = 1; i < curve.length; i += 1) {
        const time = when + duration * (i / (curve.length - 1));
        param.linearRampToValueAtTime(curve[i]!, time);
      }
    }
    this.#fade = { fromB: current, toB: target, start: when, duration };
  }

  /** Level-match gains (never boost) and the shared headroom cut (positive dB). */
  setLevel(level: MusicPlayerLevel): void {
    this.#assertAlive();
    this.#level = level;
    const headroom = level.headroomDb ?? 0;
    this.#setGainNode(this.#levelA, dbToLinear(level.gainADb - headroom));
    this.#setGainNode(this.#levelB, dbToLinear(level.gainBDb - headroom));
  }

  get level(): MusicPlayerLevel {
    return this.#level;
  }

  /** Playback volume after the A/B mix and level gains. Never boosts above 0 dB. */
  setVolume(volumeDb: number, muted = this.#muted): void {
    this.#assertAlive();
    this.#volumeDb = Number.isFinite(volumeDb) ? volumeDb : 0;
    this.#muted = muted;
    const linear = muted ? 0 : dbToLinear(Math.min(0, this.#volumeDb));
    this.#setGainNode(this.#master, linear);
  }

  dispose(): void {
    if (this.#disposed) return;
    this.#disposed = true;
    if (this.#playing) this.#stopSources();
    for (const node of [this.#levelA, this.#levelB, this.#fadeA, this.#fadeB, this.#master]) {
      try {
        node.disconnect();
      } catch {
        // Already disconnected.
      }
    }
    this.#a = null;
    this.#b = null;
  }

  #assertAlive(): void {
    if (this.#disposed) throw new MusicError("invalid-input", "The music player was disposed.");
  }

  #clampOffset(offset: number): number {
    if (!Number.isFinite(offset) || offset < 0) return 0;
    return Math.min(offset, this.#duration);
  }

  #startSources(when: number, offset: number): void {
    const a = this.#context.createBufferSource();
    const b = this.#context.createBufferSource();
    a.buffer = this.#a;
    b.buffer = this.#b;
    for (const source of [a, b]) {
      source.loop = this.#loop;
      source.loopStart = 0;
      source.loopEnd = this.#duration;
    }
    a.connect(this.#levelA);
    b.connect(this.#levelB);
    // Both start with the same timeline timestamp and offset: sample-locked.
    a.start(when, offset);
    b.start(when, offset);
    this.#sources = { a, b };
    this.#playing = true;
    this.#startedAt = when;
  }

  #stopSources(): void {
    const sources = this.#sources;
    this.#sources = null;
    this.#playing = false;
    if (sources !== null) {
      for (const source of [sources.a, sources.b]) {
        try {
          source.stop();
        } catch {
          // Already ended.
        }
        try {
          source.disconnect();
        } catch {
          // Already disconnected.
        }
      }
    }
  }

  #setFadeImmediate(weightB: number, time: number): void {
    this.#fadeA.gain.cancelScheduledValues(time);
    this.#fadeB.gain.cancelScheduledValues(time);
    this.#fadeA.gain.setValueAtTime(1 - weightB, time);
    this.#fadeB.gain.setValueAtTime(weightB, time);
    this.#fade = { fromB: weightB, toB: weightB, start: time, duration: 0 };
  }

  #setGainNode(node: GainNode, value: number): void {
    const now = this.#context.currentTime;
    const param = node.gain;
    if (this.#playing) {
      param.cancelScheduledValues(now);
      param.setTargetAtTime(value, now, GAIN_RAMP_MS / 3000);
    } else {
      param.cancelScheduledValues(now);
      param.setValueAtTime(value, now);
    }
  }
}
