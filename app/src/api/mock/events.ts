// Events and lifecycle: subscribe, the status/config/presets echoes, the meters
// tick, and starting or stopping the engine.

import { mockCustomFaults } from "./customCircuit";
import { MOCK_APP_VERSION, clone, newInstance } from "./fixtures";
import { mockTuningChanged } from "./tuning";
import type { DaemonEvent, Topic } from "../types";
import type { Listener, MockDaemon } from "./daemon";

export const eventsMethods = {
  /** An engine error to report, pushed at once like the daemon's (`null` clears it). */
  setEngineError(error: string | null) {
    this.engineError = error;
    this.emitStatus(true);
  },
  /** xruns so far, pushed at once like the daemon's. */
  setXruns(n: number) {
    this.xruns = Math.max(0, Math.round(n));
    this.emitStatus(true);
  },
  subscribe(fn: Listener): () => void {
    this.listeners.add(fn);
    this.ensureMeters();
    return () => {
      this.listeners.delete(fn);
    };
  },
  setSpectrumEnabled(enabled: boolean) {
    this.spectrumEnabled = enabled;
  },
  onConnection(fn: (up: boolean) => void): () => void {
    this.connListeners.add(fn);
    return () => this.connListeners.delete(fn);
  },
  emit(e: DaemonEvent) {
    for (const l of this.listeners) l(clone(e));
  },
  emitStatus(force = false) {
    const st = this.status();
    const json = JSON.stringify(st);
    if (!force && json === this.lastStatusJson) return;
    this.lastStatusJson = json;
    this.emit({ event: "status", data: st });
  },
  emitConfig() {
    this.configRev += 1;
    this.emit({ event: "config", data: this.config });
    this.emitStatus();
  },
  emitPresets() {
    this.emit({ event: "presets", data: this.listPresets() });
    this.emitStatus();
  },
  snapshot(topics: Topic[]) {
    if (topics.includes("status")) this.emit({ event: "status", data: this.status() });
    if (topics.includes("streams")) this.emit({ event: "streams", data: this.visibleStreams() });
    if (topics.includes("now_playing")) this.emit({ event: "now_playing", data: this.nowPlaying });
    if (topics.includes("config")) this.emit({ event: "config", data: this.config });
    if (topics.includes("presets")) this.emit({ event: "presets", data: this.listPresets() });
    if (topics.includes("devices")) this.emit({ event: "devices", data: this.listDevices() });
  },
  startEngine() {
    this.running = true;
    for (const l of this.connListeners) l(true);
  },
  /** Like a service restart after an upgrade: down, then up on the app's version. */
  restartEngine() {
    // Calls on the old connection fail while it is down, as with a real
    // daemon whose socket went away.
    this.running = false;
    for (const l of this.connListeners) l(false);
    this.engineVersion = MOCK_APP_VERSION;
    setTimeout(() => {
      this.instance = newInstance();
      this.revision = 1;
      this.running = true;
      for (const l of this.connListeners) l(true);
    }, 300);
  },
  ensureMeters() {
    if (this.meterTimer) return;
    this.meterTimer = setInterval(() => {
      if (!this.running || this.listeners.size === 0) return;
      this.tickCount++;
      this.emit({ event: "meters", data: this.meters() });
      // Followers lock and tuning scans progress over a few seconds: push
      // their status as it moves.
      if (this.tickCount % 15 === 0 && (mockTuningChanged(this) || this.followerSince.size || mockCustomFaults.active(this.config.chain.harmonics))) this.emitStatus();
      if (this.spectrumEnabled && this.tickCount % 2 === 0 && this.feeding().length > 0 && !this.released && !this.volume.muted) {
        this.emit({ event: "spectrum", data: this.spectrum() });
      }
    }, 33);
  },
  stop() {
    if (this.meterTimer) clearInterval(this.meterTimer);
    this.meterTimer = null;
    if (this.abMeasure) clearInterval(this.abMeasure.timer);
  },
} satisfies ThisType<MockDaemon>;

export type EventsSlice = typeof eventsMethods;
