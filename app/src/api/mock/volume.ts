// Volume: the digital volume, level changes and the guarded/legacy writes.

import { clone } from "./fixtures";
import { mockAmpClipDb } from "../mockHarmonics";
import type { EngineConfig, VolumeStatus } from "../types";
import type { MockDaemon } from "./daemon";

export const volumeMethods = {
  /** The volume status as reported: with this instance and revision. */
  volumeStatus(): VolumeStatus {
    if (this.legacyVolume) {
      const { instance: _i, revision: _r, ...legacy } = clone(this.volume);
      return legacy as VolumeStatus;
    }
    // The clip marker: the amp's clip, moved up by the learned DAC headroom where the knob cannot give it back.
    const clip = this.config.chain.harmonics ? mockAmpClipDb(this.config.chain.harmonics) : undefined;
    const held = this.config.chain.limiter?.mode === "auto_headroom" ? this.limHeld : 0;
    const marker = clip === undefined ? undefined : clip <= -held ? clip : clip + held;
    return { ...clone(this.volume), instance: this.instance, revision: this.revision, ...(marker !== undefined && marker < this.volume.max_db ? { amp_clip_db: marker } : {}) };
  },
  /** Run `change`, then work out what is applied; bump the revision when
   *  the level state moved. */
  levelChange(change: () => void) {
    const key = () => JSON.stringify([this.volume.volume_db, this.volume.balance_db, this.volume.muted, this.volume.software_db]);
    const before = key();
    change();
    this.applyGain();
    if (key() !== before) this.revision++;
  },
  /** What the engine applies: the volume, digitally (the mixer is never written). */
  applyGain() {
    this.volume = { ...this.volume, software_db: this.volume.volume_db };
  },
  /** Replace the config as another client or an older engine would (tests). */
  snapshotConfig(config: EngineConfig) {
    this.config = clone(config);
    this.emitConfig();
  },
  /** A level change from outside the app (the CLI, the desktop). */
  setLevel(patch: Partial<Pick<VolumeStatus, "volume_db" | "balance_db" | "muted">>) {
    this.levelChange(() => {
      this.volume = { ...this.volume, ...patch };
      if (this.config.volume) this.config.volume = { ...this.config.volume, ...patch };
    });
    this.emitConfig();
  },
  /** What the engine reports after a settings change: the ceiling. */
  applyVolumeSettings(v: EngineConfig["volume"]) {
    this.levelChange(() => {
      const ceiling = v.max_volume_db;
      const level = ceiling !== null ? Math.min(this.volume.volume_db, ceiling) : this.volume.volume_db;
      this.volume = {
        ...this.volume,
        max_db: ceiling ?? 0,
        ceiling_db: ceiling,
        sink_volume: v.sink_volume,
        guard: v.guard.mode,
        volume_db: level,
      };
    });
    this.config.volume = { ...this.config.volume, volume_db: this.volume.volume_db };
  },
} satisfies ThisType<MockDaemon>;

export type VolumeSlice = typeof volumeMethods;
