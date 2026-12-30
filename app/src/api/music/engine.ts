/**
 * `MusicEngine`: "Your music" beside the mock daemon.
 *
 * It owns the playback AudioContext, the two-side player, the render worker
 * and the render cache. The mock daemon delegates the A/B calls to it
 * (`MusicDelegate`), so the app's own `ab_select`, `ab_blind`, `set_ab`,
 * `ab_measure`, `status.ab` and meters act on real audio. The store's music
 * slice drives the file, passage and system (`MusicEngineHandle`).
 *
 * Side A is "Original": the chosen passage as decoded by the browser,
 * clipped at full scale. Side B is the isolated Harmonics stage for a stock
 * system at full drive, rendered offline over the whole passage. B is offered
 * only once it is fully rendered, measured and aligned; there is no
 * progressive playback.
 */

import type { AbConfig, AbSide, Meters } from "../types";
import type {
  MusicDaemonHooks,
  MusicEngineHandle,
  MusicLevel,
  MusicOrigin,
  MusicSnapshot,
  MusicSystemId,
  MusicSystemInfo,
} from "../musicMode";
import { renderCacheKey, RenderCache, RENDER_CACHE_MAX_ENTRIES } from "./cache";
import { preparePassage, toAudioBuffer, type DecodedAudio, type MusicPassage } from "./decode";
import { MusicError, musicErrorText } from "./errors";
import { dbToLinear, type LevelMeasurement } from "./level";
import { expectedLatencyFrames, HARMONICS_LOCK, isSupportedRate } from "./lock";
import { MusicPlayer } from "./player";
import type { RenderDoneMessage, RenderProgressMessage } from "./protocol";
import { fallbackPassageSeconds } from "./speed";
import {
  clampDraft,
  loudestStart,
  musicGains,
  musicMeters,
  musicOrigin,
  musicSideB,
  musicSystems,
  overviewPeaks,
  oversAt,
} from "./session";
import { MusicRenderWorkerClient } from "./workerClient";

/** Longest track decoded for picking (desktop, about 280 MB of float samples at 48 kHz stereo). */
export const MUSIC_MAX_TRACK_SECONDS = 12 * 60;
/** Largest file read. */
export const MUSIC_MAX_FILE_BYTES = 200 * 1024 * 1024;
export const MUSIC_PASSAGE_SECONDS = 30;
const OVERVIEW_COLUMNS = 600;
const METER_WINDOW_SECONDS = 0.033;

interface CachedRender {
  systemId: MusicSystemId;
  buffer: AudioBuffer;
  wet: Float32Array[];
  peaks: { a: number; b: number };
  level: LevelMeasurement | null;
  polarityInverted: boolean;
  renderSeconds: number;
  realtimeFactor: number | null;
}

export interface MusicEngineOptions {
  /** Test seam: the playback context. Default: a real AudioContext at 44.1 or 48 kHz. */
  createContext?: () => AudioContext;
  /** Test seam: the render worker client. */
  client?: MusicRenderWorkerClient;
}

function initialSnapshot(): MusicSnapshot {
  return {
    phase: "file",
    file: null,
    overview: null,
    draft: { start: 0, seconds: MUSIC_PASSAGE_SECONDS },
    passage: null,
    auditioning: false,
    systemId: "set_amp",
    render: null,
    offer: null,
    tooSlow: false,
    pair: null,
    playing: false,
    loop: true,
    error: null,
  };
}

function defaultContext(): AudioContext {
  const Ctor = window.AudioContext ?? (window as unknown as { webkitAudioContext: typeof AudioContext }).webkitAudioContext;
  let context = new Ctor({ latencyHint: "playback" });
  if (!isSupportedRate(context.sampleRate)) {
    void context.close();
    // Render, playback and analysis share one rate, so Web Audio never resamples one side.
    context = new Ctor({ latencyHint: "playback", sampleRate: 48_000 });
  }
  return context;
}

export class MusicEngine implements MusicEngineHandle {
  readonly #createContext: () => AudioContext;
  readonly #client: MusicRenderWorkerClient;
  readonly #cache = new RenderCache<CachedRender>(RENDER_CACHE_MAX_ENTRIES);
  readonly #listeners = new Set<() => void>();
  #hooks: MusicDaemonHooks | null = null;
  #snap: MusicSnapshot = initialSnapshot();
  #context: AudioContext | null = null;
  #player: MusicPlayer | null = null;
  #fileBytes: ArrayBuffer | null = null;
  #track: AudioBuffer | null = null;
  #passage: MusicPassage | null = null;
  #passageStart = 0;
  #bufferA: AudioBuffer | null = null;
  #planarA: Float32Array[] = [];
  #active: { key: string; entry: CachedRender } | null = null;
  #renderToken = 0;
  #rendering = false;
  /** Bumped by every async passage operation so a stale one stops after its await. */
  #generation = 0;
  #blind = false;
  #linear = { a: 1, b: 1 };
  #volumeDb = 0;
  #muted = false;
  #clipped: number[] = [0, 0];
  #oversKey = "";
  #overs = { a: 0, b: 0 };
  #audition: { source: AudioBufferSourceNode; gain: GainNode } | null = null;
  #disposed = false;
  readonly #onPageHide = () => this.pause();

  constructor(options: MusicEngineOptions = {}) {
    this.#createContext = options.createContext ?? defaultContext;
    this.#client = options.client ?? new MusicRenderWorkerClient();
    if (typeof window !== "undefined") window.addEventListener("pagehide", this.#onPageHide);
  }

  snapshot(): MusicSnapshot {
    return this.#snap;
  }

  subscribe(listener: () => void): () => void {
    this.#listeners.add(listener);
    return () => this.#listeners.delete(listener);
  }

  attach(hooks: MusicDaemonHooks): void {
    this.#hooks = hooks;
  }

  systems(): MusicSystemInfo[] {
    return musicSystems();
  }

  #update(patch: Partial<MusicSnapshot>): void {
    if (this.#disposed) return;
    this.#snap = { ...this.#snap, ...patch };
    for (const listener of this.#listeners) listener();
  }

  #fail(error: unknown, patch: Partial<MusicSnapshot> = {}): void {
    this.#update({ ...patch, error: musicErrorText(error) });
  }

  #assertNotBlind(): void {
    if (this.#blind) throw new MusicError("invalid-input", "A blind test is running: finish or abandon it first.");
  }

  #begin(): number {
    this.#generation += 1;
    return this.#generation;
  }

  #live(token: number): boolean {
    return !this.#disposed && token === this.#generation;
  }

  #ensureContext(): AudioContext {
    if (this.#disposed) throw new MusicError("cancelled", "The music engine was disposed.");
    if (this.#context === null) this.#context = this.#createContext();
    return this.#context;
  }

  async pickFile(file: File): Promise<void> {
    this.#assertNotBlind();
    if (this.#disposed) return;
    if (file.size > MUSIC_MAX_FILE_BYTES) {
      this.#update({ error: "This file is larger than 200 MB. Pick a shorter file or cut it first." });
      return;
    }
    const token = this.#begin();
    this.audition(false);
    this.#reset();
    this.#update({ ...initialSnapshot(), systemId: this.#snap.systemId, loop: this.#snap.loop, phase: "decoding", file: { name: file.name, seconds: 0, channels: 2, sampleRate: 0 } });
    try {
      const bytes = await file.arrayBuffer();
      if (!this.#live(token)) return;
      this.#fileBytes = bytes;
      await this.#decode(bytes, file.name, null, token);
      if (!this.#live(token)) return;
    } catch (error: unknown) {
      if (!this.#live(token)) return;
      this.#fail(error, { phase: "file", file: null });
    }
  }

  async #decode(bytes: ArrayBuffer, name: string, keep: { start: number; seconds: number } | null, inherited?: number): Promise<void> {
    if (this.#disposed) return;
    const token = inherited ?? this.#begin();
    const context = this.#ensureContext();
    let buffer: AudioBuffer;
    try {
      // decodeAudioData detaches its input: decode a copy so a re-pick can decode again.
      buffer = await context.decodeAudioData(bytes.slice(0));
    } catch (error: unknown) {
      if (!this.#live(token)) return;
      throw new MusicError("invalid-input", `This browser could not decode the file (${musicErrorText(error)}). Try a WAV, FLAC, MP3 or AAC file.`);
    }
    if (!this.#live(token)) return;
    if (buffer.numberOfChannels < 1 || buffer.numberOfChannels > 2) {
      throw new MusicError("unsupported-channels", `This file has ${String(buffer.numberOfChannels)} channels. Only mono and stereo files work here.`);
    }
    if (buffer.duration > MUSIC_MAX_TRACK_SECONDS) {
      throw new MusicError("passage-too-long", "This track is longer than 12 minutes. Pick a shorter file or cut it first.");
    }
    if (buffer.duration < 1) throw new MusicError("source-too-short", "This file is shorter than a second.");
    this.#track = buffer;
    const channels: Float32Array[] = [];
    for (let c = 0; c < buffer.numberOfChannels; c += 1) channels.push(buffer.getChannelData(c));
    const overview = overviewPeaks(channels, OVERVIEW_COLUMNS);
    const seconds = Math.min(MUSIC_PASSAGE_SECONDS, buffer.duration);
    const draft = keep
      ? clampDraft(buffer.duration, keep.start, keep.seconds)
      : clampDraft(buffer.duration, loudestStart(overview, buffer.duration, seconds), seconds);
    this.#update({
      phase: "picking",
      file: { name, seconds: buffer.duration, channels: buffer.numberOfChannels as 1 | 2, sampleRate: buffer.sampleRate },
      overview,
      draft,
      error: null,
    });
  }

  setDraft(start: number, seconds: number = this.#snap.draft.seconds): void {
    const track = this.#track;
    if (!track) return;
    const draft = clampDraft(track.duration, start, seconds);
    this.#update({ draft });
    if (this.#audition) this.audition(true);
  }

  audition(on: boolean): void {
    if (this.#audition) {
      const { source, gain } = this.#audition;
      this.#audition = null;
      source.onended = null;
      try {
        source.stop();
      } catch {
        /* already ended */
      }
      source.disconnect();
      gain.disconnect();
    }
    if (!on) {
      if (this.#snap.auditioning) this.#update({ auditioning: false });
      return;
    }
    const track = this.#track;
    if (!track || this.#blind) return;
    const context = this.#ensureContext();
    this.pause();
    void context.resume();
    const source = context.createBufferSource();
    const gain = context.createGain();
    gain.gain.value = this.#muted ? 0 : dbToLinear(Math.min(0, this.#volumeDb));
    source.buffer = track;
    source.connect(gain);
    gain.connect(context.destination);
    const { start, seconds } = this.#snap.draft;
    source.onended = () => {
      if (this.#audition?.source === source) this.audition(false);
    };
    source.start(context.currentTime, start, seconds);
    this.#audition = { source, gain };
    this.#update({ auditioning: true });
  }

  async usePassage(): Promise<void> {
    this.#assertNotBlind();
    const track = this.#track;
    if (!track) return;
    this.audition(false);
    const { start, seconds } = this.#snap.draft;
    const rate = track.sampleRate;
    const startFrame = Math.round(start * rate);
    const frames = Math.min(track.length - startFrame, Math.round(seconds * rate));
    const planar: Float64Array[] = [];
    for (let c = 0; c < track.numberOfChannels; c += 1) {
      const source = track.getChannelData(c);
      const copy = new Float64Array(frames);
      for (let i = 0; i < frames; i += 1) copy[i] = source[startFrame + i]!;
      planar.push(copy);
    }
    // The full decode is only kept while picking: "Change passage" decodes the file again.
    this.#track = null;
    await this.#setPassage(planar, rate, start);
  }

  async changePassage(): Promise<void> {
    this.#assertNotBlind();
    const bytes = this.#fileBytes;
    const file = this.#snap.file;
    if (!bytes || !file) return;
    this.pause();
    this.#update({ phase: "decoding", error: null });
    try {
      const keep = this.#snap.passage ? { start: this.#snap.passage.start, seconds: this.#snap.draft.seconds } : this.#snap.draft;
      await this.#decode(bytes, file.name, keep);
    } catch (error: unknown) {
      this.#fail(error, { phase: this.#passage ? "ready" : "file" });
    }
  }

  async shortenPassage(seconds: 15 | 10): Promise<void> {
    this.#assertNotBlind();
    const passage = this.#passage;
    if (!passage) return;
    const frames = Math.min(passage.frames, Math.round(seconds * passage.sampleRate));
    const planar = passage.dry.map((channel) => channel.slice(0, frames));
    this.#update({ draft: { start: this.#passageStart, seconds } });
    await this.#setPassage(planar, passage.sampleRate, this.#passageStart);
  }

  async #setPassage(planar: Float64Array[], rate: number, start: number): Promise<void> {
    if (this.#disposed) return;
    const token = this.#begin();
    this.#update({ phase: "preparing", error: null, offer: null, tooSlow: false });
    try {
      const decoded: DecodedAudio = { sampleRate: rate, channels: planar.length as 1 | 2, frames: planar[0]!.length, planar };
      const passage = await preparePassage(decoded, 0, decoded.frames);
      if (!this.#live(token)) return;
      // A blind run must never have the offered pair withdrawn underneath it.
      this.#assertNotBlind();
      const context = this.#ensureContext();
      this.#cancelRender();
      this.#cache.clear();
      this.#withdrawPair();
      this.#passage = passage;
      this.#passageStart = start;
      this.#bufferA = toAudioBuffer(context, passage.dry, passage.sampleRate);
      this.#planarA = Array.from({ length: this.#bufferA.numberOfChannels }, (_, c) => this.#bufferA!.getChannelData(c));
      this.#player?.dispose();
      this.#player = new MusicPlayer(context);
      this.#player.setLoop(this.#snap.loop);
      this.#player.setVolume(this.#volumeDb, this.#muted);
      this.#player.loadBuffers(this.#bufferA, this.#bufferA);
      this.#linear = { a: 1, b: 1 };
      this.#clipped = [0, 0];
      this.#update({
        phase: "ready",
        passage: { start, seconds: passage.frames / passage.sampleRate, clippedSamples: passage.clippedSamples },
        playing: false,
      });
      this.#hooks?.pairChanged();
      this.play();
      this.#startRender();
    } catch (error: unknown) {
      if (!this.#live(token)) return;
      this.#fail(error, { phase: this.#passage ? "ready" : "picking" });
    }
  }

  pickSystem(id: MusicSystemId): void {
    this.#assertNotBlind();
    if (id === this.#snap.systemId && (this.#rendering || this.#active?.entry.systemId === id)) return;
    this.#update({ systemId: id, error: null, offer: null, tooSlow: false });
    if (this.#passage) this.#startRender();
  }

  cancelRender(): void {
    if (!this.#rendering) return;
    this.#cancelRender();
    this.#update({ render: null });
  }

  #cancelRender(): void {
    this.#renderToken += 1;
    if (this.#rendering) {
      // Hard cancel: frees the wasm memory at once; a new worker starts on demand.
      this.#client.terminate();
      this.#rendering = false;
    }
  }

  /** Stop offering side B (A keeps playing alone). */
  #withdrawPair(): void {
    if (!this.#active) return;
    this.#active = null;
    this.#cache.pin(null);
    if (this.#player && this.#bufferA) this.#player.loadBuffers(this.#bufferA, this.#bufferA);
    this.#update({ pair: null });
    this.#hooks?.pairChanged();
  }

  #startRender(): void {
    if (this.#disposed) return;
    const passage = this.#passage;
    if (!passage) return;
    const systemId = this.#snap.systemId;
    const key = renderCacheKey({
      passageSha256: passage.sha256,
      sampleRate: passage.sampleRate,
      channels: passage.channels,
      systemId,
      wasmSha256: HARMONICS_LOCK.sha256,
    });
    if (this.#active?.key === key) return;
    this.#cancelRender();
    this.#withdrawPair();
    const hit = this.#cache.get(key);
    if (hit) {
      this.#activate(key, hit);
      return;
    }
    const token = this.#renderToken;
    this.#rendering = true;
    const total = passage.frames;
    this.#update({ render: { systemId, phase: "loading", done: 0, total, etaSeconds: null, band: null }, offer: null, tooSlow: false, error: null });
    this.#client
      .render(
        { systemId, sampleRate: passage.sampleRate, channels: passage.channels, dry: passage.dry },
        { onProgress: (progress) => token === this.#renderToken && this.#onProgress(progress, systemId) },
      )
      .then((done) => {
        if (token !== this.#renderToken) return;
        this.#rendering = false;
        const entry = this.#entryFrom(done, systemId, passage);
        this.#cache.set(key, entry);
        this.#activate(key, entry);
      })
      .catch((error: unknown) => {
        if (token !== this.#renderToken) return;
        this.#rendering = false;
        if (error instanceof MusicError && error.code === "cancelled") {
          this.#update({ render: null });
          return;
        }
        this.#fail(error, { render: null });
      });
  }

  #onProgress(progress: RenderProgressMessage, systemId: MusicSystemId): void {
    const passage = this.#passage;
    if (!passage) return;
    const speed = progress.speed;
    const remaining = speed && speed.realtimeFactor > 0
      ? Math.max(0, (progress.total - progress.done) / passage.sampleRate / speed.realtimeFactor)
      : null;
    const band = speed?.band ?? null;
    const offer = band === "show-eta" || band === "stop" ? fallbackPassageSeconds(passage.frames / passage.sampleRate) : null;
    if (band === "stop") {
      this.#cancelRender();
      this.#update({
        render: null,
        tooSlow: true,
        offer,
        error: offer
          ? "This device renders too slowly for this system and passage. Try a shorter passage, the other system, or a faster computer."
          : "This device renders too slowly for this system. Try the other system or a faster computer.",
      });
      return;
    }
    this.#update({
      render: { systemId, phase: progress.phase, done: progress.done, total: progress.total, etaSeconds: remaining, band },
      offer: this.#snap.offer ?? offer,
    });
  }

  #entryFrom(done: RenderDoneMessage, systemId: MusicSystemId, passage: MusicPassage): CachedRender {
    const expected = expectedLatencyFrames(systemId, passage.sampleRate);
    if (done.latencyFrames !== expected) {
      throw new MusicError("latency-mismatch", `The renderer reported ${String(done.latencyFrames)} frames of latency; the pin says ${String(expected)}.`);
    }
    if (done.analysis.level === null) {
      throw new MusicError("silent-passage", "This passage is too quiet to match the levels of the two sides. Pick a louder passage.");
    }
    const context = this.#ensureContext();
    const buffer = context.createBuffer(done.wet.length, done.wet[0]!.length, passage.sampleRate);
    for (let c = 0; c < done.wet.length; c += 1) buffer.copyToChannel(done.wet[c]! as Float32Array<ArrayBuffer>, c);
    const wet = Array.from({ length: buffer.numberOfChannels }, (_, c) => buffer.getChannelData(c));
    return {
      systemId,
      buffer,
      wet,
      peaks: done.analysis.peaks,
      level: done.analysis.level,
      polarityInverted: done.analysis.lag.polarityInverted,
      renderSeconds: done.timing.totalSeconds,
      // Whole passage over the whole wall time (construction included), not the 2 s probe.
      realtimeFactor: done.timing.totalSeconds > 0 ? passage.frames / passage.sampleRate / done.timing.totalSeconds : null,
    };
  }

  #activate(key: string, entry: CachedRender): void {
    const bufferA = this.#bufferA;
    if (!bufferA || !this.#player) return;
    this.#active = { key, entry };
    this.#cache.pin(key);
    this.#player.loadBuffers(bufferA, entry.buffer);
    this.#oversKey = "";
    this.#update({
      render: null,
      offer: null,
      tooSlow: false,
      error: null,
      pair: {
        systemId: entry.systemId,
        renderSeconds: entry.renderSeconds,
        realtimeFactor: entry.realtimeFactor,
        polarityInverted: entry.polarityInverted,
        measured: entry.level !== null,
      },
    });
    this.#hooks?.pairChanged();
  }

  play(): void {
    if (this.#disposed) throw new MusicError("cancelled", "The music engine was disposed.");
    const player = this.#player;
    if (!player || !this.#bufferA) return;
    this.audition(false);
    void this.#context?.resume();
    if (!player.playing) player.play();
    this.#setPlaying(true);
  }

  pause(): void {
    this.#player?.pause();
    this.#setPlaying(false);
  }

  #setPlaying(playing: boolean): void {
    if (this.#snap.playing === playing) return;
    this.#update({ playing });
    this.#hooks?.playingChanged();
  }

  seek(seconds: number): void {
    this.#player?.seek(seconds);
  }

  setLoop(loop: boolean): void {
    this.#player?.setLoop(loop);
    this.#update({ loop });
  }

  position(): number {
    const player = this.#player;
    if (!player) return 0;
    // Without loop, playback stops at the end of the passage.
    if (player.playing && !player.loop && player.position() >= player.duration) {
      player.stop();
      this.#setPlaying(false);
    }
    return player.position();
  }

  duration(): number {
    return this.#player?.duration ?? 0;
  }

  expectedB(): Pick<AbConfig, "b" | "label"> | null {
    return this.#active ? musicSideB(this.#active.entry.systemId) : null;
  }

  measurement(): { offset_db: number; seconds: number } | null {
    const level = this.#active?.entry.level;
    return level ? { offset_db: level.offset_db, seconds: this.#passage ? this.#passage.frames / this.#passage.sampleRate : level.seconds } : null;
  }

  rendering(): boolean {
    return this.#rendering;
  }

  busy(): boolean {
    return this.#disposed || this.#snap.phase !== "ready";
  }

  level(ab: AbConfig): MusicLevel {
    const entry = this.#active?.entry;
    if (!entry) return { gain_a_db: 0, gain_b_db: 0, headroom_db: 0, overs: { a: 0, b: 0 } };
    const gains = musicGains(ab, entry.peaks.a, entry.peaks.b);
    const linearA = dbToLinear(gains.gain_a_db - gains.headroom_db);
    const linearB = dbToLinear(gains.gain_b_db - gains.headroom_db);
    const key = `${this.#active!.key}|${String(linearA)}|${String(linearB)}`;
    if (key !== this.#oversKey) {
      this.#oversKey = key;
      this.#overs = { a: oversAt(this.#planarA, linearA), b: oversAt(entry.wet, linearB) };
    }
    return { ...gains, overs: { ...this.#overs } };
  }

  applyLevel(ab: AbConfig | null): void {
    const player = this.#player;
    if (!player) return;
    if (!ab || !this.#active) {
      this.#linear = { a: 1, b: 1 };
      player.setLevel({ gainADb: 0, gainBDb: 0, headroomDb: 0 });
      return;
    }
    const level = this.level(ab);
    this.#linear = { a: dbToLinear(level.gain_a_db - level.headroom_db), b: dbToLinear(level.gain_b_db - level.headroom_db) };
    player.setLevel({ gainADb: level.gain_a_db, gainBDb: level.gain_b_db, headroomDb: level.headroom_db });
  }

  select(side: AbSide, crossfadeMs: number): void {
    const player = this.#player;
    if (!player || !this.#bufferA) return;
    player.select(side, crossfadeMs);
    // A side button is a user gesture: start playback when stopped.
    if (!player.playing) this.play();
  }

  setBlind(blind: boolean): void {
    this.#blind = blind;
    if (blind) this.audition(false);
  }

  setVolume(volumeDb: number, muted: boolean): void {
    this.#volumeDb = volumeDb;
    this.#muted = muted;
    this.#player?.setVolume(volumeDb, muted);
    if (this.#audition) this.#audition.gain.gain.value = muted ? 0 : dbToLinear(Math.min(0, volumeDb));
  }

  meters(blind: boolean): Meters {
    const player = this.#player;
    const rate = this.#passage?.sampleRate ?? 48_000;
    const frame = player ? this.position() * rate : 0;
    const { meters, clipped } = musicMeters({
      a: this.#planarA,
      b: this.#active?.entry.wet ?? null,
      frame,
      window: METER_WINDOW_SECONDS * rate,
      linearA: this.#linear.a,
      linearB: this.#linear.b,
      weightB: player?.currentWeightB() ?? 0,
      volume: this.#muted ? 0 : dbToLinear(Math.min(0, this.#volumeDb)),
      playing: !!player?.playing,
      blind,
    });
    if (!blind) {
      for (let c = 0; c < clipped.length; c += 1) this.#clipped[c] = (this.#clipped[c] ?? 0) + clipped[c]!;
    }
    const counts = this.#clipped.slice(0, meters.peak_db.length);
    return { ...meters, clipped: blind ? 0 : counts.reduce((a, b) => a + b, 0), clipped_ch: blind ? counts.map(() => 0) : counts };
  }

  playing(): boolean {
    return this.#snap.playing;
  }

  sampleRate(): number | null {
    return this.#passage?.sampleRate ?? this.#context?.sampleRate ?? null;
  }

  origin(ab: AbConfig | null): MusicOrigin | null {
    const passage = this.#passage;
    const active = this.#active;
    if (!ab || !passage || !active) return null;
    return musicOrigin({
      ab,
      systemId: active.entry.systemId,
      startSeconds: this.#passageStart,
      seconds: passage.frames / passage.sampleRate,
      sampleRate: passage.sampleRate,
      channels: passage.channels,
      headroomDb: this.level(ab).headroom_db,
    });
  }

  #reset(): void {
    this.#cancelRender();
    this.#cache.clear();
    if (this.#active) {
      this.#active = null;
      this.#hooks?.pairChanged();
    }
    this.#player?.dispose();
    this.#player = null;
    this.#passage = null;
    this.#bufferA = null;
    this.#planarA = [];
    this.#track = null;
    this.#fileBytes = null;
    this.#setPlaying(false);
  }

  dispose(): void {
    if (this.#disposed) return;
    this.#generation += 1;
    this.audition(false);
    this.#reset();
    this.#client.terminate();
    this.#disposed = true;
    this.#listeners.clear();
    this.#hooks = null;
    if (typeof window !== "undefined") window.removeEventListener("pagehide", this.#onPageHide);
    void this.#context?.close().catch(() => undefined);
    this.#context = null;
  }
}
