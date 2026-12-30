// Page main-thread client for the engine's local file player. It reuses
// EngineIpc over the second shared-memory ring table published by
// `audivane.player_ready`; commands go in as newline JSON, full/reduced
// state events come out, and embedded cover bytes become object URLs.

import type { EngineConfig } from "../types";
import type { EngineHost } from "./host";
import { EngineIpc } from "./ipc-client";
import type { EnginePlayer, PlayerState, PlayerTrack, RepeatMode, WavExportOptions } from "./player";
import { preparePlayerStems, type PlayerStems, type StemTier } from "./player-stems";
import { PlayerRender } from "./player-render";

export type PlayerClientOptions = Pick<EngineHost, "mountMusic" | "writeHostFile" | "readHostFile" | "removeHostPath">;

interface WireTrack {
  path?: unknown;
  fileName?: unknown;
  title?: unknown;
  artist?: unknown;
  album?: unknown;
  track?: unknown;
  format?: unknown;
  sampleRate?: unknown;
  channels?: unknown;
  bitDepth?: unknown;
  duration?: unknown;
}

interface WireState {
  queue?: unknown;
  index?: unknown;
  playing?: unknown;
  position?: unknown;
  buffering?: unknown;
  bufferingProgress?: unknown;
  repeat?: unknown;
  shuffle?: unknown;
  error?: unknown;
}

interface WireCover {
  mimeType?: unknown;
  data?: unknown;
}

interface PendingAdd {
  paths: string[];
  resolve: (tracks: PlayerTrack[]) => void;
  reject: (error: Error) => void;
  timer: ReturnType<typeof setTimeout>;
}

interface AttachWaiter {
  resolve: () => void;
  reject: (error: Error) => void;
  timer: ReturnType<typeof setTimeout>;
}

function emptyState(): PlayerState {
  return { queue: [], index: -1, playing: false, position: 0, buffering: false, bufferingProgress: null, repeat: "off", shuffle: false, error: null };
}

function cloneState(state: PlayerState): PlayerState {
  return { ...state, queue: state.queue.map((track) => ({ ...track })) };
}

function decodeBase64(data: string): ArrayBuffer {
  const binary = atob(data);
  const buffer = new ArrayBuffer(binary.length);
  const out = new Uint8Array(buffer);
  for (let i = 0; i < binary.length; i++) out[i] = binary.charCodeAt(i);
  return buffer;
}

function createObjectUrl(blob: Blob): string | null {
  try {
    if (typeof URL !== "undefined" && typeof URL.createObjectURL === "function") return URL.createObjectURL(blob);
  } catch {
    /* URL.createObjectURL is unavailable (e.g. a bare test runtime) */
  }
  return null;
}

function revokeObjectUrl(url: string): void {
  try {
    if (typeof URL !== "undefined" && typeof URL.revokeObjectURL === "function") URL.revokeObjectURL(url);
  } catch {
    /* nothing to revoke */
  }
}

function textOrNull(value: unknown): string | null {
  return typeof value === "string" ? value : null;
}

function finiteNumber(value: unknown): number | null {
  return typeof value === "number" && Number.isFinite(value) ? value : null;
}

export class PlayerClient implements EnginePlayer {
  private readonly ipc: EngineIpc;
  private render?: PlayerRender;
  private mix: PlayerStems | null = null;
  private current: PlayerState = emptyState();
  private readonly listeners = new Set<(state: PlayerState) => void>();
  private readonly fileNameByPath = new Map<string, string>();
  private readonly covers = new Map<string, string>();
  private mountedFiles: File[] = [];
  private pendingAdds: PendingAdd[] = [];
  private attachWaiters: AttachWaiter[] = [];
  private pendingCommands: Array<Record<string, unknown>> = [];
  private attached = false;
  private disposed = false;
  private attachToken = 0;

  constructor(private readonly host: PlayerClientOptions) {
    this.ipc = new EngineIpc({
      onEvent: (event) => this.handleEvent(event),
      onClose: (reason) => this.handleClosed(reason),
    });
  }

  /** Attach to the player's ring table in shared memory. */
  async attach(memory: WebAssembly.Memory, tablePtr: number, count: number): Promise<void> {
    if (this.disposed) throw new Error("The player client was disposed.");
    this.render?.disconnect("The player connection was replaced.");
    const token = ++this.attachToken;
    this.attached = false;
    try {
      await this.ipc.attach(memory, tablePtr, count);
    } catch (e) {
      if (token === this.attachToken) this.attached = false;
      throw e;
    }
    if (token !== this.attachToken || this.disposed) {
      this.ipc.detach("The player connection was replaced.");
      return;
    }
    this.attached = true;
    for (const waiter of this.attachWaiters.splice(0)) {
      clearTimeout(waiter.timer);
      waiter.resolve();
    }
    this.ipc.send({ cmd: "state" });
    if (this.mix) this.ipc.send({ cmd: "stems", mix: this.mix });
    for (const msg of this.pendingCommands.splice(0)) this.ipc.send(msg);
  }

  /** Forget the connection (engine stopped/restarted) and reset to an empty queue. */
  detach(reason = "The engine stopped."): void {
    this.attachToken++;
    this.attached = false;
    this.ipc.detach("The player channel disconnected.");
    this.resetState(reason);
  }

  prepareStems(tier: StemTier, signal: AbortSignal): Promise<void> {
    return preparePlayerStems(this.host, tier, signal);
  }

  setStems(mix: PlayerStems | null): void {
    this.mix = mix;
    if (this.attached && this.ipc.isActive) this.ipc.send({ cmd: "stems", mix });
  }

  async exportWav(path: string, cfg: EngineConfig, options: WavExportOptions, signal: AbortSignal): Promise<Blob> {
    signal.throwIfAborted();
    if (!this.attached || !this.ipc.isActive) throw new Error("The player is not connected.");
    if (this.render) throw new Error("A WAV export is already running.");
    if (!/^\/music\/\d+$/.test(path) || !this.current.queue.some((track) => track.path === path)) {
      throw new Error("Choose a track in the player queue.");
    }
    this.render = new PlayerRender(this.host, this.ipc, signal);
    try {
      return await this.render.run(path, cfg, options);
    } finally {
      this.render = undefined;
      if (!this.current.queue.length && !this.pendingAdds.length) this.mountedFiles = [];
    }
  }

  add(files: File[]): Promise<PlayerTrack[]> {
    if (files.length === 0) return Promise.resolve([]);
    // Mount the cumulative list so earlier queue paths (`/music/<n>`) stay
    // valid when more files are appended later.
    const allFiles = [...this.mountedFiles, ...files];
    const offset = this.mountedFiles.length;
    return (async () => {
      const paths = await this.host.mountMusic(allFiles);
      if (paths.length !== allFiles.length) {
        throw new Error("The picked files could not all be mounted.");
      }
      for (let i = 0; i < paths.length; i++) {
        const path = paths[i];
        const file = allFiles[i];
        if (path && file) this.fileNameByPath.set(path, file.name);
      }
      this.mountedFiles = allFiles;
      await this.waitAttached();
      const added = paths.slice(offset);
      return new Promise<PlayerTrack[]>((resolve, reject) => {
        const waiter: PendingAdd = {
          paths: added,
          resolve,
          reject,
          timer: setTimeout(() => {
            const index = this.pendingAdds.indexOf(waiter);
            if (index >= 0) this.pendingAdds.splice(index, 1);
            reject(new Error("The player did not add the tracks in time."));
          }, 15000),
        };
        this.pendingAdds.push(waiter);
        const entries = added.map((path) => {
          const name = this.fileNameByPath.get(path);
          return name ? { path, name } : { path };
        });
        this.send({ cmd: "add", paths: entries });
      });
    })();
  }

  remove(index?: number): void {
    this.send(index === undefined ? { cmd: "remove" } : { cmd: "remove", index });
  }

  move(from: number, to: number): void {
    this.send({ cmd: "move", from, to });
  }

  playIndex(index: number, position?: number): void {
    const msg: Record<string, unknown> = { cmd: "play_index", index };
    if (position !== undefined) msg.position = position;
    this.send(msg);
  }

  play(): void {
    this.send({ cmd: "play" });
  }

  pause(): void {
    this.send({ cmd: "pause" });
  }

  seek(position: number): void {
    this.send({ cmd: "seek", position });
  }

  next(): void {
    this.send({ cmd: "next" });
  }

  previous(): void {
    this.send({ cmd: "previous" });
  }

  setRepeat(mode: RepeatMode): void {
    this.send({ cmd: "repeat", mode });
  }

  setShuffle(on: boolean): void {
    this.send({ cmd: "shuffle", on });
  }

  state(): PlayerState {
    return cloneState(this.current);
  }

  subscribe(listener: (state: PlayerState) => void): () => void {
    this.listeners.add(listener);
    try {
      listener(cloneState(this.current));
    } catch {
      /* listener failure */
    }
    return () => {
      this.listeners.delete(listener);
    };
  }

  private send(msg: Record<string, unknown>): void {
    if (this.attached && this.ipc.isActive) {
      this.ipc.send(msg);
      return;
    }
    if (!this.disposed && this.pendingCommands.length < 64) this.pendingCommands.push(msg);
  }

  private waitAttached(): Promise<void> {
    if (this.attached && this.ipc.isActive) return Promise.resolve();
    if (this.disposed) return Promise.reject(new Error("The player client was disposed."));
    return new Promise<void>((resolve, reject) => {
      const waiter: AttachWaiter = {
        resolve,
        reject,
        timer: setTimeout(() => {
          const index = this.attachWaiters.indexOf(waiter);
          if (index >= 0) this.attachWaiters.splice(index, 1);
          reject(new Error("The player is not connected."));
        }, 15000),
      };
      this.attachWaiters.push(waiter);
    });
  }

  private handleClosed(reason: string): void {
    this.attached = false;
    this.resetState(reason);
  }

  private resetState(reason = "The player stopped."): void {
    this.render?.disconnect(reason);
    for (const url of this.covers.values()) revokeObjectUrl(url);
    this.covers.clear();
    this.mountedFiles = [];
    this.pendingCommands = [];
    const error = new Error(reason);
    for (const waiter of this.attachWaiters.splice(0)) {
      clearTimeout(waiter.timer);
      waiter.reject(error);
    }
    for (const waiter of this.pendingAdds.splice(0)) {
      clearTimeout(waiter.timer);
      waiter.reject(error);
    }
    this.current = emptyState();
    this.notify();
  }

  private notify(): void {
    for (const listener of [...this.listeners]) {
      try {
        listener(cloneState(this.current));
      } catch {
        /* listener failure */
      }
    }
  }

  private resolveAdds(): void {
    for (const waiter of [...this.pendingAdds]) {
      if (!waiter.paths.every((path) => this.current.queue.some((track) => track.path === path))) continue;
      const index = this.pendingAdds.indexOf(waiter);
      if (index >= 0) this.pendingAdds.splice(index, 1);
      clearTimeout(waiter.timer);
      const tracks = waiter.paths.map((path) => this.current.queue.find((track) => track.path === path)!);
      waiter.resolve(tracks);
    }
  }

  private handleEvent(event: unknown): void {
    if (!event || typeof event !== "object") return;
    const obj = event as Record<string, unknown>;
    if (obj.event === "render") {
      this.render?.handleEvent(obj);
      return;
    }
    if (obj.event !== "state") return;
    const full = obj.full === true;
    if (full && obj.covers && typeof obj.covers === "object") {
      for (const [path, raw] of Object.entries(obj.covers as Record<string, unknown>)) {
        if (!raw || typeof raw !== "object") continue;
        const cover = raw as WireCover;
        if (typeof cover.data !== "string" || cover.data.length === 0) continue;
        const mime = typeof cover.mimeType === "string" && cover.mimeType.length > 0 ? cover.mimeType : "application/octet-stream";
        let url: string | null = null;
        try {
          url = createObjectUrl(new Blob([decodeBase64(cover.data)], { type: mime }));
        } catch {
          url = null;
        }
        if (!url) continue;
        const old = this.covers.get(path);
        if (old) revokeObjectUrl(old);
        this.covers.set(path, url);
      }
    }
    const rawState = obj.state as WireState | undefined;
    if (!rawState || typeof rawState !== "object") return;
    const rawQueue = Array.isArray(rawState.queue) ? (rawState.queue as WireTrack[]) : [];
    const tracks: PlayerTrack[] = rawQueue.map((raw) => {
      const path = typeof raw.path === "string" ? raw.path : "";
      const band = finiteNumber(raw.bitDepth);
      const duration = finiteNumber(raw.duration);
      return {
        path,
        fileName: this.fileNameByPath.get(path) ?? (typeof raw.fileName === "string" ? raw.fileName : path),
        title: textOrNull(raw.title),
        artist: textOrNull(raw.artist),
        album: textOrNull(raw.album),
        track: textOrNull(raw.track),
        format: typeof raw.format === "string" ? raw.format : "",
        sampleRate: finiteNumber(raw.sampleRate) ?? 0,
        channels: finiteNumber(raw.channels) ?? 0,
        bitDepth: band === null ? null : Math.trunc(band),
        duration,
        coverUrl: this.covers.get(path) ?? null,
      };
    });
    const present = new Set(tracks.map((track) => track.path));
    for (const path of [...this.covers.keys()]) {
      if (present.has(path)) continue;
      const url = this.covers.get(path);
      if (url) revokeObjectUrl(url);
      this.covers.delete(path);
    }
    // A picked file must keep its /music/<n> slot while the renderer opens
    // it, even if the queue is cleared and another file is added immediately.
    if (tracks.length === 0 && !this.render) this.mountedFiles = [];
    const repeat: RepeatMode = rawState.repeat === "all" || rawState.repeat === "one" ? rawState.repeat : "off";
    const indexValue = finiteNumber(rawState.index);
    const position = finiteNumber(rawState.position) ?? 0;
    this.current = {
      queue: tracks,
      index: indexValue === null ? -1 : Math.trunc(indexValue),
      playing: rawState.playing === true,
      position,
      buffering: rawState.buffering === true,
      bufferingProgress: (() => {
        const p = finiteNumber(rawState.bufferingProgress);
        return p === null ? null : Math.max(0, Math.min(1, p));
      })(),
      repeat,
      shuffle: rawState.shuffle === true,
      error: typeof rawState.error === "string" ? rawState.error : null,
    };
    this.resolveAdds();
    this.notify();
  }
}
