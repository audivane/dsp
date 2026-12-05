// Streams: the list as an older daemon reports it, and `set_stream_volume` (it
// carries `this: MockDaemon`: TypeScript drops `never`-call narrowing under ThisType).

import { type SetStreamVolumeParams, type StreamInfo, type StreamVolume, VOLUME_MAX_DB, VOLUME_MIN_DB } from "../types";
import type { MockDaemon } from "./daemon";

export const streamsMethods = {
  /** Streams as the engine reports them (an older one has no `volume_db`). */
  visibleStreams(): StreamInfo[] {
    if (!this.legacyStreamVolume) return this.streams;
    return this.streams.map(({ volume_db: _, ...s }) => s);
  },
  /** `set_stream_volume`, as the daemon does it for streams whose app
   *  volume is 100 % (the mock's): capped by the stream maximum. */
  setStreamVolume(this: MockDaemon, p: SetStreamVolumeParams): StreamVolume {
    const node = Number(p?.node);
    const db = p?.volume_db;
    if (db !== undefined && db !== null && !(typeof db === "number" && Number.isFinite(db) && db >= VOLUME_MIN_DB && db <= VOLUME_MAX_DB)) {
      this.bad(`volume_db must be between ${VOLUME_MIN_DB} and ${VOLUME_MAX_DB} dB (got ${db})`);
    }
    const s = this.streams.find((x) => x.node === node);
    if (!s) this.bad(`no stream with node id ${node} (see \`avdsp ctl streams\`)`);
    if (s.sink === null) {
      this.conflict(
        `stream ${node} (${s.app_name ?? s.binary ?? "unknown app"}) is not playing on an Audivane sink; only streams on Audivane DSP or Audivane Direct can be set here (move it with \`avdsp ctl route\`)`,
      );
    }
    const cap = Math.min(this.config.volume.guard?.stream_max_db ?? 0, 0);
    let volume_db = s.volume_db ?? 0;
    let limited: StreamVolume["limited_by"];
    if (typeof db === "number") {
      volume_db = Math.round(Math.max(VOLUME_MIN_DB, Math.min(db, cap)) * 100) / 100;
      if (db > cap + 0.002) {
        limited = "stream_max";
        this.volume = {
          ...this.volume,
          blocked: this.volume.blocked + 1,
          last_blocked: { source: { kind: "stream", node, app: s.app_name ?? null }, requested_db: db, applied_db: volume_db, reason: "capped", at_ms: Date.now() },
        };
      }
    }
    const muted = typeof p.muted === "boolean" ? p.muted : s.muted;
    const next = { ...s, volume_db, volume: Math.round(10 ** (volume_db / 20) * 1e6) / 1e6, muted };
    if (typeof db === "number" || typeof p.muted === "boolean") {
      this.streams = this.streams.map((x) => (x.node === node ? next : x));
      this.emit({ event: "streams", data: this.visibleStreams() });
      this.emitStatus();
    }
    return { node, volume_db, muted, max_db: cap, ...(limited ? { limited_by: limited } : {}) };
  },
} satisfies ThisType<MockDaemon>;

export type StreamsSlice = typeof streamsMethods;
