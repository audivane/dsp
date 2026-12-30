// In-memory EnginePlayer for the dev preview (`?player=fake`):
// it reads names only, advances a clock while playing and never touches
// audio files. The real player lives on the engine side.

import type { EnginePlayer, PlayerState, PlayerTrack, RepeatMode } from "../../api/engine/player";

const FORMATS: Record<string, string> = {
  flac: "FLAC",
  wav: "WAV",
  mp3: "MP3",
  m4a: "AAC",
  aac: "AAC",
  ogg: "Vorbis",
  oga: "Ogg",
  webm: "WebM",
  mka: "Matroska",
  opus: "Opus",
  aiff: "AIFF",
  aif: "AIFF",
  alac: "ALAC",
};

const LOSSLESS = new Set(["flac", "wav", "aiff", "aif", "alac"]);
const RATES = [44100, 48000, 96000, 192000];
const COVER_COLORS = [
  ["#1d4fd8", "#f2efe8", "#d9622b"],
  ["#17915a", "#101011", "#f2efe8"],
  ["#b7791f", "#1b1b1f", "#5698ff"],
  ["#d13438", "#f3f5f8", "#141417"],
];

function hash(text: string): number {
  let h = 2166136261;
  for (let i = 0; i < text.length; i++) {
    h ^= text.charCodeAt(i);
    h = Math.imul(h, 16777619);
  }
  return h >>> 0;
}

function coverFor(seed: string, n: number): string {
  const [a, b, c] = COVER_COLORS[n % COVER_COLORS.length];
  const h = hash(seed);
  const r = 48 + (h % 52);
  const x = 60 + ((h >>> 8) % 200);
  const y = 60 + ((h >>> 16) % 200);
  const svg =
    `<svg xmlns="http://www.w3.org/2000/svg" width="240" height="240" viewBox="0 0 240 240">` +
    `<rect width="240" height="240" fill="${a}"/>` +
    `<circle cx="${x}" cy="${y}" r="${r}" fill="${b}" opacity="0.9"/>` +
    `<circle cx="${240 - x}" cy="${240 - y}" r="${Math.round(r * 0.55)}" fill="${c}" opacity="0.85"/>` +
    `<rect x="0" y="188" width="240" height="52" fill="${b}" opacity="0.2"/>` +
    `</svg>`;
  return `data:image/svg+xml;charset=utf-8,${encodeURIComponent(svg)}`;
}

function parseName(fileName: string): { title: string; artist: string | null; track: string | null } {
  const base = fileName.replace(/\.[^.]+$/, "");
  const numbered = /^(\d+)\s*[-._]\s*(.+)$/.exec(base);
  const track = numbered ? numbered[1] : null;
  const rest = numbered ? numbered[2] : base;
  const split = rest.split(/\s+[-–]\s+/);
  if (split.length >= 2) {
    return { title: split.slice(1).join(" - ").trim(), artist: split[0].trim() || null, track };
  }
  return { title: rest.trim() || fileName, artist: null, track };
}

function makeTrack(fileName: string, path: string, seq: number): PlayerTrack {
  const ext = (/\.([^.]+)$/.exec(fileName)?.[1] ?? "").toLowerCase();
  const format = FORMATS[ext] ?? (ext ? ext.toUpperCase() : "Audio");
  const h = hash(fileName + path);
  const { title, artist, track } = parseName(fileName);
  const lossless = LOSSLESS.has(ext);
  const duration = ext === "aiff" || ext === "aif" ? null : 150 + (h % 260);
  const album = lossless ? "Local files" : null;
  return {
    path,
    fileName,
    title,
    artist,
    album,
    track,
    format,
    sampleRate: RATES[h % RATES.length],
    channels: 2,
    bitDepth: lossless ? (h % 3 === 0 ? 16 : 24) : null,
    duration,
    coverUrl: coverFor(fileName, seq),
  };
}

export function createFakePlayer(initial: PlayerTrack[] = []): EnginePlayer {
  return new FakePlayer(initial);
}

class FakePlayer implements EnginePlayer {
  private tracks: PlayerTrack[];
  private index: number;
  private playing = false;
  private position = 0;
  private buffering = false;
  private repeat: RepeatMode = "off";
  private shuffle = false;
  private error: string | null = null;
  private nextPath = 0;
  private readonly listeners = new Set<(state: PlayerState) => void>();
  private timer: ReturnType<typeof setInterval> | null = null;
  private snap: PlayerState;

  constructor(initial: PlayerTrack[]) {
    this.tracks = [...initial];
    this.index = initial.length > 0 ? 0 : -1;
    this.nextPath = initial.length;
    this.snap = this.build();
  }

  private build(): PlayerState {
    return {
      queue: [...this.tracks],
      index: this.index,
      playing: this.playing,
      position: this.position,
      buffering: this.buffering,
      bufferingProgress: null,
      repeat: this.repeat,
      shuffle: this.shuffle,
      error: this.tracks[this.index] ? this.error : null,
    };
  }

  private commit(): void {
    this.snap = this.build();
    for (const listener of this.listeners) listener(this.snap);
  }

  private syncTimer(): void {
    if (this.playing && this.tracks.length > 0 && this.index >= 0) {
      if (!this.timer) this.timer = setInterval(() => this.tick(), 250);
    } else if (this.timer) {
      clearInterval(this.timer);
      this.timer = null;
    }
  }

  private tick(): void {
    const track = this.tracks[this.index];
    if (!track || !this.playing) return;
    this.position += 0.25;
    if (track.duration !== null && this.position >= track.duration) {
      this.position = 0;
      if (this.repeat === "one") {
        this.commit();
        return;
      }
      if (this.shuffle && this.tracks.length > 1) {
        this.index = this.randomOther();
      } else if (this.index + 1 < this.tracks.length) {
        this.index += 1;
      } else if (this.repeat === "all") {
        this.index = 0;
      } else {
        this.index = this.tracks.length - 1;
        this.playing = false;
        this.syncTimer();
      }
      this.error = null;
    }
    this.commit();
  }

  private randomOther(): number {
    if (this.tracks.length < 2) return this.index;
    let next = this.index;
    while (next === this.index) next = Math.floor(Math.random() * this.tracks.length);
    return next;
  }

  add(files: File[]): Promise<PlayerTrack[]> {
    const added = files.map((file) => {
      const path = `/music/${this.nextPath++}`;
      return makeTrack(file.name, path, this.nextPath);
    });
    if (added.length > 0) {
      this.tracks = [...this.tracks, ...added];
      if (this.index < 0) this.index = 0;
      this.commit();
    }
    return Promise.resolve(added);
  }

  remove(index?: number): void {
    if (index === undefined) {
      this.tracks = [];
      this.index = -1;
      this.playing = false;
      this.position = 0;
      this.error = null;
      this.syncTimer();
      this.commit();
      return;
    }
    if (index < 0 || index >= this.tracks.length) return;
    this.tracks = this.tracks.filter((_, i) => i !== index);
    if (index < this.index) this.index -= 1;
    else if (index === this.index) {
      this.position = 0;
      this.error = null;
      if (this.tracks.length === 0) {
        this.index = -1;
        this.playing = false;
      } else if (this.index >= this.tracks.length) {
        this.index = this.tracks.length - 1;
      }
    }
    if (this.index < 0) this.playing = false;
    this.syncTimer();
    this.commit();
  }

  move(from: number, to: number): void {
    if (from < 0 || from >= this.tracks.length || to < 0 || to >= this.tracks.length || from === to) return;
    const [item] = this.tracks.splice(from, 1);
    this.tracks.splice(to, 0, item);
    if (this.index === from) this.index = to;
    else if (from < this.index && to >= this.index) this.index -= 1;
    else if (from > this.index && to <= this.index) this.index += 1;
    this.commit();
  }

  playIndex(index: number, position = 0): void {
    if (index < 0 || index >= this.tracks.length) return;
    const track = this.tracks[index];
    this.index = index;
    this.position = track.duration !== null ? Math.max(0, Math.min(track.duration, position)) : Math.max(0, position);
    this.error = null;
    this.playing = true;
    this.buffering = false;
    this.syncTimer();
    this.commit();
  }

  play(): void {
    if (this.index < 0) {
      if (this.tracks.length > 0) this.playIndex(0);
      return;
    }
    this.playing = true;
    this.syncTimer();
    this.commit();
  }

  pause(): void {
    this.playing = false;
    this.syncTimer();
    this.commit();
  }

  seek(position: number): void {
    const track = this.tracks[this.index];
    if (!track) return;
    this.position = Math.max(0, track.duration !== null ? Math.min(track.duration, position) : position);
    this.commit();
  }

  next(): void {
    if (this.tracks.length === 0) return;
    this.error = null;
    this.position = 0;
    if (this.shuffle && this.tracks.length > 1) {
      this.index = this.randomOther();
    } else if (this.index + 1 < this.tracks.length) {
      this.index += 1;
    } else if (this.repeat === "all") {
      this.index = 0;
    } else {
      this.playing = false;
      this.syncTimer();
      this.commit();
      return;
    }
    if (this.index < 0) this.index = 0;
    this.syncTimer();
    this.commit();
  }

  previous(): void {
    if (this.tracks.length === 0) return;
    this.error = null;
    if (this.position > 3) {
      this.position = 0;
      this.commit();
      return;
    }
    this.position = 0;
    if (this.index > 0) this.index -= 1;
    else if (this.repeat === "all") this.index = this.tracks.length - 1;
    this.commit();
  }

  setRepeat(mode: RepeatMode): void {
    this.repeat = mode;
    this.commit();
  }

  setShuffle(on: boolean): void {
    this.shuffle = on;
    this.commit();
  }

  state(): PlayerState {
    return this.snap;
  }

  subscribe(listener: (state: PlayerState) => void): () => void {
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
    };
  }
}
