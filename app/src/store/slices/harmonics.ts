// Harmonics: built-in presets and systems, readout, live frames and spectrum queues.

import type { CircuitSolverRate, CustomCircuitDraft, HarmonicsFitStatus, LoadRef } from "../../api/generated";
import type { AppStore } from "../store";
import { isUnknownMethod } from "../../api/transport";
import type { CircuitPreset, HarmonicsConfig, HarmonicsLive, HarmonicsPreset, HarmonicsReadout, HarmonicsSpectrum, HarmonicsSpectrumBins, HarmonicsSpectrumTrace, HarmonicsSystem } from "../../api/types";

export const harmonicsMethods = {
  /** The built-in harmonics presets (`harmonics_presets`), fetched once; [] from an engine without them. */
  async loadHarmonicsPresets(): Promise<HarmonicsPreset[]> {
    if (this.state.harmonicsPresets) return this.state.harmonicsPresets;
    try {
      const list = await this.call<HarmonicsPreset[]>("harmonics_presets");
      this.set({ harmonicsPresets: list });
      return list;
    } catch (e) {
      if (isUnknownMethod(e)) {
        this.set({ harmonicsPresets: [] });
        return [];
      }
      throw e;
    }
  },

  /** The built-in runtime circuit presets (`harmonics_circuit_presets`), fetched once; [] from an engine without them. */
  async loadHarmonicsCircuitPresets(): Promise<CircuitPreset[]> {
    if (this.state.harmonicsCircuitPresets) return this.state.harmonicsCircuitPresets;
    try {
      const list = await this.call<CircuitPreset[]>("harmonics_circuit_presets");
      this.set({ harmonicsCircuitPresets: list });
      return list;
    } catch (e) {
      if (isUnknownMethod(e)) {
        this.set({ harmonicsCircuitPresets: [] });
        return [];
      }
      throw e;
    }
  },

  /** The built-in harmonics system presets (`harmonics_systems`), fetched once; [] from an engine without them. */
  async loadHarmonicsSystems(): Promise<HarmonicsSystem[]> {
    if (this.state.harmonicsSystems) return this.state.harmonicsSystems;
    try {
      const list = await this.call<HarmonicsSystem[]>("harmonics_systems");
      this.set({ harmonicsSystems: list });
      return list;
    } catch (e) {
      if (isUnknownMethod(e)) {
        this.set({ harmonicsSystems: [] });
        return [];
      }
      throw e;
    }
  },

  harmonicsFitSources(config: HarmonicsConfig): Promise<Record<string, string>> {
    return this.call("harmonics_fit_sources", { config });
  },

  /**
   * `harmonics_custom_import`: deck text to a daemon-checked draft (slow; a
   * newer import answers an older one `SUPERSEDED`). Nothing in the config
   * changes.
   */
  harmonicsCustomImport(params: { text: string; expert?: "full" | "bounded"; quick_fit?: boolean; solver_rate?: CircuitSolverRate; output_rate?: number; load?: LoadRef }): Promise<CustomCircuitDraft> {
    return this.call<CustomCircuitDraft>("harmonics_custom_import", params);
  },

  /** `harmonics_custom_reset`: clears every custom circuit's latched mute; the number of devices that were latched. */
  harmonicsCustomReset(): Promise<number> {
    return this.call<number>("harmonics_custom_reset");
  },

  harmonicsFitStart(config: HarmonicsConfig, device_id: string): Promise<string> {
    return this.call("harmonics_fit_start", { config, device_id });
  },

  harmonicsFitPoll(job: string): Promise<HarmonicsFitStatus> {
    return this.call("harmonics_fit_poll", { job });
  },

  harmonicsFitCancel(job: string): Promise<void> {
    return this.call("harmonics_fit_cancel", { job });
  },

  async harmonicsFitApply(job: string, current: () => boolean): Promise<void> {
    this.flushStage("harmonics");
    await this.queue.run(async () => {
      if (!current()) return;
      await this.call("harmonics_fit_apply", { job });
      await this.refreshConfig();
    });
  },

  /**
   * `harmonics_readout` of `config` with the sweeps (the level sweep at
   * `sweepFreq` Hz, the sweep against frequency at `sweepLevel` dBFS; each
   * omitted: the engine's fixed tones): computed by the engine, nothing changes.
   */
  harmonicsReadout(config: HarmonicsConfig, sweepFreq?: number, sweepLevel?: number): Promise<HarmonicsReadout> {
    return this.call<HarmonicsReadout>("harmonics_readout", { config, sweep: true, sweep_freq_hz: sweepFreq, sweep_level_dbfs: sweepLevel });
  },

  /**
   * `harmonics_live`: the latest frame of what chain A's harmonics stage
   * does to the music playing (cheap; each call keeps the engine's
   * analysis on for a few seconds).
   */
  harmonicsLive(): Promise<HarmonicsLive> {
    return this.call<HarmonicsLive>("harmonics_live");
  },

  /**
   * `harmonics_spectrum` of `config` for one sine, one line per trace. Calls
   * run one at a time (the engine answers a call that waits behind another
   * `SUPERSEDED`); a queued call whose `current()` has turned false is
   * dropped unsent and rejects with `"stale"`.
   */
  harmonicsSpectrum(config: HarmonicsConfig, freqHz: number, levelDbfs: number, traces: HarmonicsSpectrumTrace[], current: () => boolean = () => true): Promise<HarmonicsSpectrum> {
    const run = () => (current() ? this.call<HarmonicsSpectrum>("harmonics_spectrum", { config, freq_hz: freqHz, level_dbfs: levelDbfs, traces }) : Promise.reject(new Error("stale")));
    const p = this.spectrumQueue.then(run, run);
    this.spectrumQueue = p.catch(() => undefined);
    return p;
  },

  /**
   * As `harmonicsSpectrum` with `range_hz`: each line's bins over `rangeHz`
   * from the engine's cache (a line it no longer holds comes back `null`).
   * In the same queue, so it never supersedes a full call.
   */
  harmonicsSpectrumBins(config: HarmonicsConfig, freqHz: number, levelDbfs: number, traces: HarmonicsSpectrumTrace[], rangeHz: [number, number], current: () => boolean = () => true): Promise<HarmonicsSpectrumBins> {
    const run = () => (current() ? this.call<HarmonicsSpectrumBins>("harmonics_spectrum", { config, freq_hz: freqHz, level_dbfs: levelDbfs, traces, range_hz: rangeHz }) : Promise.reject(new Error("stale")));
    const p = this.spectrumQueue.then(run, run);
    this.spectrumQueue = p.catch(() => undefined);
    return p;
  },
} satisfies ThisType<AppStore>;

export type HarmonicsSlice = typeof harmonicsMethods;
