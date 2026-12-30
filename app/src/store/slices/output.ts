// Output, formats, graph rates and the remaining config-wide settings, each through its targeted call.

import type { AppStore } from "../store";
import { isUnknownMethod } from "../../api/transport";
import type { BypassResampler, ConvolutionSafety, DeviceLostAction, EngineConfig, OutputConfig, RateConflict, SampleFormat } from "../../api/types";
import { convSafety } from "../../lib/chain";
import { fmtRate } from "../../lib/format";
import { validQuantum } from "../../lib/device/bufferSize";
import { toggleRate, withDefaultRate } from "../../lib/device/rates";
import { validStageOverlapFrames } from "../../lib/harmonics/stageOverlap";

export const outputMethods = {
  /**
   * An edit of one config field with its targeted setter (`set_output`,
   * `set_formats`, `set_rate`, `set_device`), applied to the field the
   * daemon holds when the job runs. An engine that predates the setter
   * gets the same edit through `set_config`.
   */
  editField<T>(method: string, read: (c: EngineConfig) => T, fn: (cur: T) => T, write: (c: EngineConfig, v: T) => EngineConfig, okText?: string) {
    if (!this.state.config) return Promise.resolve(false);
    return this.mutate(async () => {
      const cur = await this.freshConfig();
      const next = fn(read(cur));
      try {
        await this.call(method, next);
      } catch (e) {
        if (!isUnknownMethod(e)) throw e;
        await this.call("set_config", write(cur, next));
      }
    }, okText);
  },

  setOutput(patch: Partial<OutputConfig>) {
    return this.editField(
      "set_output",
      (c) => c.chain.output,
      (o) => ({ ...o, ...patch }),
      (c, output) => ({ ...c, chain: { ...c.chain, output } }),
    );
  },

  setPreferredFormat(f: SampleFormat) {
    void this.editField(
      "set_formats",
      (c) => c.formats,
      (formats) => [f, ...formats.filter((x) => x !== f)],
      (c, formats) => ({ ...c, formats }),
    );
  },

  setKeepDacAwake(enabled: boolean) {
    if (!this.state.config) return Promise.resolve(false);
    return this.mutate(async () => {
      await this.call("set_keep_dac_awake", { enabled });
    });
  },

  editRate(fn: (r: EngineConfig["rate"]) => EngineConfig["rate"], okText?: string) {
    return this.editField("set_rate", (c) => c.rate, fn, (c, rate) => ({ ...c, rate }), okText);
  },

  /** Allow or block a graph rate; a blocked default moves to the nearest allowed rate. */
  toggleAllowedRate(rate: number) {
    const cur = this.state.config?.rate;
    if (!cur || !toggleRate(cur, rate)) return;
    const on = !cur.allowed_rates.includes(rate);
    void this.editRate((r) => toggleRate(r, rate) ?? r, `${fmtRate(rate)} ${on ? "allowed" : "no longer used"}`);
  },

  /** Make an allowed graph rate the default (idle, and rate following off). */
  setDefaultRate(rate: number) {
    void this.editRate((r) => withDefaultRate(r, rate), `Default rate: ${fmtRate(rate)}`);
  },

  /** What the music does while the output device is unplugged. */
  setDeviceLost(device_lost: DeviceLostAction) {
    if (!this.state.config) return;
    void this.mutate(async () => {
      const cur = await this.freshConfig();
      await this.call("set_config", { ...cur, device_lost });
    });
  },

  /** Apply both edits in one device reopen, preserving untouched fields from the daemon. */
  setProcessingTiming(quantum: number | undefined, periods: number | undefined, onError: (e: unknown) => void) {
    if (!this.state.config || (quantum !== undefined && !validQuantum(quantum)) ||
        (periods !== undefined && periods !== 2 && periods !== 3)) return Promise.resolve(false);
    return this.mutate(
      async () => {
        const cur = await this.freshConfig();
        const next = { ...cur };
        if (quantum !== undefined) next.quantum = quantum;
        if (periods !== undefined && cur.alsa_periods !== undefined) next.alsa_periods = periods;
        if (cur.quantum !== next.quantum || cur.alsa_periods !== next.alsa_periods) await this.call("set_config", next);
      },
      undefined,
      undefined,
      (e) => {
        onError(e);
        return true;
      },
    );
  },

  setCustomCircuitExpert(custom_circuit_expert: boolean) {
    if (!this.state.config) return Promise.resolve(false);
    return this.mutate(async () => {
      const cur = await this.freshConfig();
      await this.call("set_config", { ...cur, custom_circuit_expert });
    });
  },

  setStageOverlapFrames(stage_overlap_frames: number) {
    if (!this.state.config || (stage_overlap_frames !== 0 && !validStageOverlapFrames(stage_overlap_frames))) {
      return Promise.resolve(false);
    }
    return this.mutate(async () => {
      const cur = await this.freshConfig();
      if ((cur.stage_overlap_frames ?? 0) !== stage_overlap_frames) {
        await this.call("set_config", { ...cur, stage_overlap_frames });
      }
    });
  },

  /** The convolution guards (`convolution_safety`): boost cap and subsonic limit. */
  setConvolutionSafety(patch: Partial<ConvolutionSafety>) {
    if (!this.state.config) return Promise.resolve(false);
    return this.mutate(async () => {
      const cur = await this.freshConfig();
      await this.call("set_convolution_safety", { ...convSafety(cur), ...patch });
    });
  },

  setRateConflict(conflict: RateConflict) {
    void this.editRate((r) => ({ ...r, conflict }));
  },

  /** Who converts the rate for Direct and DSP off when the DAC lacks it. */
  setBypassResampler(bypass_resampler: BypassResampler) {
    void this.editRate((r) => ({ ...r, bypass_resampler }));
  }
} satisfies ThisType<AppStore>;

export type OutputSlice = typeof outputMethods;
