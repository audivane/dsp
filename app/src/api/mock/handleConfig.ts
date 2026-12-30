// The core config calls: status, the whole-config write and the targeted chain/config setters. One slice of the call dispatcher (`handle.ts`): returns
// UNHANDLED for methods it does not own. Methods that throw through
// `bad` carry `this: MockDaemon`: TypeScript drops `never`-call narrowing
// when `this` comes from ThisType.

import { clone } from "./fixtures";
import { convList, convSafety, normalizeEq } from "../../lib/chain";
import { DEFAULT_MAX_FOLLOWERS } from "../../lib/device/followers";
import { normalizeRatePolicy } from "../../lib/device/rates";
import { MAX_STAGE_OVERLAP_FRAMES, MIN_STAGE_OVERLAP_FRAMES, validStageOverlapFrames } from "../../lib/harmonics/stageOverlap";
import { DEFAULT_ALSA_PERIODS, MAX_QUANTUM, MIN_QUANTUM, validQuantum } from "../../lib/device/bufferSize";
import { normalizeTilt } from "../../lib/eq/tilt";
import { isDefaultPair } from "../../lib/device/outputChannels";
import { type ConvolutionConfig } from "../types";
import { normalizeAbWithChainA, stripLegacyDcBlock } from "./model";
import type { MockDaemon } from "./daemon";
import { UNHANDLED, unhandled, type HandleContext } from "./handleContext";

export const configHandleMethods = {
  handleConfig(this: MockDaemon, ctx: HandleContext) {
    const { call, cfg, mutate } = ctx;
    switch (call.method) {
      case "status":
        return this.status();
      case "get_config":
        return clone(cfg);
      case "set_config":
        return mutate(() => {
          const next = clone(call.params);
          if (next.custom_circuit_expert) this.bad("Expert circuits require the native engine.");
          if (!validQuantum(next.quantum)) this.bad(`quantum must be a power of two between ${MIN_QUANTUM} and ${MAX_QUANTUM} (got ${next.quantum})`);
          next.alsa_periods ??= DEFAULT_ALSA_PERIODS;
          if (next.alsa_periods !== 2 && next.alsa_periods !== 3) this.bad("alsa_periods must be 2 or 3");
          const overlap = next.stage_overlap_frames ?? 0;
          if (overlap === 0) delete next.stage_overlap_frames;
          else if (!validStageOverlapFrames(overlap)) {
            this.bad(`stage_overlap_frames must be 0 or between ${MIN_STAGE_OVERLAP_FRAMES} and ${MAX_STAGE_OVERLAP_FRAMES} (got ${overlap})`);
          }
          if (next.formats.length === 0) this.bad("formats must not be empty");
          if (next.output_channels) this.validateOutputChannels(next.output_channels, "output_channels");
          if (isDefaultPair(next.output_channels)) delete next.output_channels;
          if (next.convolution_safety) this.validateConvolutionSafety(next.convolution_safety);
          if (next.active_preset != null) this.presetName(next.active_preset);
          for (const name of Object.values(next.active_part_presets ?? {})) this.presetName(name);
          this.validateRouting(next.routing);
          this.validateVarispeed(next.varispeed);
          if (next.chain.crossfeed) next.chain.crossfeed = this.crossfeedAsStored(next.chain.crossfeed);
          stripLegacyDcBlock(next.chain);
          if (next.chain.eq) next.chain.eq = normalizeEq(next.chain.eq);
          if (next.chain.eq?.tilt) next.chain.eq.tilt = normalizeTilt(next.chain.eq.tilt);
          if (next.chain.eq?.tilt_high) next.chain.eq.tilt_high = normalizeTilt(next.chain.eq.tilt_high);
          if (next.ab) {
            next.ab = normalizeAbWithChainA(next.ab, next.chain).ab;
          }
          // Like the daemon's `normalize_rates` + `validate`.
          this.validateRate(next.rate);
          next.rate = normalizeRatePolicy(next.rate);
          this.validateChain(next.chain, next.rate.allowed_rates);
          if (next.ab) this.validateAb(next.ab, next.chain, next.rate.allowed_rates);
          next.outputs = { ...next.outputs, followers: next.outputs?.followers ?? [], keep_dac_awake: next.outputs?.keep_dac_awake ?? false };
          if (this.legacyFollowers) Reflect.deleteProperty(next.outputs, "max_followers");
          else if (next.outputs.max_followers === undefined) next.outputs.max_followers = DEFAULT_MAX_FOLLOWERS;
          for (const follower of next.outputs.followers) {
            if (!follower.chain_patch) continue;
            stripLegacyDcBlock(follower.chain_patch);
            if (!Object.keys(follower.chain_patch).length) delete follower.chain_patch;
          }
          this.validateOutputs(next);
          this.admitCpu(next);
          this.assignOutputIds(next.outputs.followers);
          // A full write can carry stale enable flags, including for devices returning now.
          const parked = new Set(cfg.outputs.followers.slice(cfg.outputs.max_followers ?? DEFAULT_MAX_FOLLOWERS).map((f) => f.output_id));
          next.outputs.followers.forEach((f, i) => {
            if (i >= next.outputs.max_followers || (f.output_id && parked.has(f.output_id))) f.enabled = false;
          });
          // Like the daemon: the level belongs to `set_volume`, so the
          // incoming volume, balance and mute are ignored.
          if (next.volume) {
            next.volume = { ...next.volume, volume_db: this.volume.volume_db, balance_db: this.volume.balance_db, muted: this.volume.muted };
            this.validateVolume(next.volume);
          }
          this.config = next;
          this.syncFollowers();
          if (next.volume) this.applyVolumeSettings(next.volume);
        });
      case "set_eq":
        return mutate(() => {
          const rawEq = clone(call.params);
          const eq = rawEq ? normalizeEq(rawEq) : null;
          if (eq?.tilt) eq.tilt = normalizeTilt(eq.tilt);
          if (eq?.tilt_high) eq.tilt_high = normalizeTilt(eq.tilt_high);
          const chain = { ...cfg.chain, eq };
          this.validateChain(chain);
          cfg.chain = chain;
        });
      case "set_speaker":
        return mutate(() => {
          const s = call.params;
          if (s === null) {
            delete cfg.chain.speaker;
            return;
          }
          if (!s.path?.trim() || !/\.json$/i.test(s.path)) this.bad("Select a Speaker Lab JSON file.");
          if (!(s.drive_db >= -36 && s.drive_db <= 0)) this.bad("Speaker drive must be between -36 and 0 dB.");
          if (!(s.trim_db >= -60 && s.trim_db <= 0)) this.bad("Speaker trim must be between -60 and 0 dB.");
          const compensated = s.path === "/examples/speaker/neutral.json";
          const chain = { ...cfg.chain, speaker: { ...s, compensated } };
          this.validateLiveStages({ ...cfg, chain });
          cfg.chain = chain;
        });
      case "set_convolution":
        return mutate(() => {
          // Legacy callers can still send a single item or null.
          const v: ConvolutionConfig[] | ConvolutionConfig | null = clone(call.params);
          const list = (v === null ? [] : Array.isArray(v) ? v : [v]).filter((c) => !c.calibration);
          // As the daemon: the room calibration's item stays in place.
          const kept = convList(cfg.chain).filter((c) => c.calibration);
          const convolution = [...list, ...(cfg.calibration ? kept : [])];
          this.validateConvolution(convolution);
          cfg.chain.convolution = convolution;
        });
      case "set_convolution_safety":
        return mutate(() => {
          const safety = { ...convSafety(null), ...call.params };
          this.validateConvolutionSafety(safety);
          cfg.convolution_safety = safety;
        });
      case "set_rate":
        return mutate(() => {
          const rate = clone(call.params);
          this.validateRate(rate);
          // Like serde: a missing field is the default, an unknown one an error.
          rate.bypass_resampler ??= "engine";
          if (rate.bypass_resampler !== "engine" && rate.bypass_resampler !== "pipewire") {
            this.bad(`unknown variant \`${String(rate.bypass_resampler)}\`, expected \`engine\` or \`pipewire\``);
          }
          const next = normalizeRatePolicy(rate);
          // Like the daemon's `edit`: the whole config is validated, and the
          // upsampler's fractional limits depend on the allowed rates.
          this.validateChain(cfg.chain, next.allowed_rates);
          if (cfg.ab) this.validateAb(cfg.ab, cfg.chain, next.allowed_rates);
          this.validateLiveStages({ ...cfg, rate: next });
          cfg.rate = next;
        });
      case "set_dsp_enabled":
        return mutate(() => {
          cfg.dsp_enabled = !!call.params.enabled;
        });
      default:
        return unhandled(call);
    }
    return UNHANDLED;
  },
} satisfies ThisType<MockDaemon>;

export type ConfigHandleSlice = typeof configHandleMethods;
