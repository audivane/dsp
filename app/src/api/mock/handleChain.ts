// The chain stage setters: upsampler, crossfeed, varispeed, pitch, stems model, limiter and output. One slice of the call dispatcher (`handle.ts`): returns
// UNHANDLED for methods it does not own. Methods that throw through
// `bad` carry `this: MockDaemon`: TypeScript drops `never`-call narrowing
// when `this` comes from ThisType.

import { clone } from "./fixtures";
import { DaemonError, ErrorCode } from "../transport";
import { mockImportStems, mockRemoveStems, mockSetStems, mockStemsModels } from "./stems";
import { mockDetectTuning } from "./tuning";
import { normalizeAbWithChainA } from "./model";
import type { MockDaemon } from "./daemon";
import { UNHANDLED, unhandled, type HandleContext } from "./handleContext";

export const chainHandleMethods = {
  handleChain(this: MockDaemon, ctx: HandleContext) {
    const { call, cfg, mutate } = ctx;
    switch (call.method) {
      case "set_upsampler":
        return mutate(() => {
          const next = { ...cfg.chain, upsampler: clone(call.params) };
          this.validateChain(next);
          this.admitCpu({ ...cfg, chain: next, ab: cfg.ab ? normalizeAbWithChainA(cfg.ab, next).ab : null });
          cfg.chain = next;
        });
      case "set_codec":
        return mutate(() => {
          const chain = { ...cfg.chain };
          if (call.params === null) delete chain.codec;
          else chain.codec = clone(call.params);
          this.validateChain(chain);
          this.validateLiveStages({ ...cfg, chain });
          cfg.chain = chain;
        });
      case "set_crossfeed":
        return mutate(() => {
          const chain = { ...cfg.chain, crossfeed: call.params === null ? null : this.crossfeedAsStored(clone(call.params)) };
          this.validateChain(chain);
          this.validateLiveStages({ ...cfg, chain });
          cfg.chain = chain;
        });
      case "set_varispeed": {
        const given = call.params ?? {};
        for (const k of ["enabled", "speed", "ramp_ms", "keep_pitch"] as const) {
          if (k in given && given[k] === null) this.bad(`invalid type: null, expected ${k === "enabled" || k === "keep_pitch" ? "a boolean" : "f64"}`);
        }
        const next = { ...cfg.varispeed, ...given };
        this.validateVarispeed(next);
        if (next.enabled && next.keep_pitch) this.checkKeepPitch(this.graphRate());
        this.validateOutputs({ ...cfg, varispeed: next });
        cfg.varispeed = next;
        this.emitConfig();
        return this.currentStatus().varispeed;
      }
      case "set_stems":
        mockSetStems(cfg, call.params ?? {}, (m) => this.bad(m));
        this.emitConfig();
        return this.currentStatus().stems;
      case "list_stems_models":
        return mockStemsModels(this);
      case "import_stems_model":
        return mockImportStems(this, call.params.path, (m) => this.bad(m));
      case "remove_stems_model":
        mockRemoveStems(this, cfg, call.params.id, (m) => this.bad(m));
        return null;
      case "set_pitch":
        return mutate(() => {
          const chain = { ...cfg.chain, pitch: { ...{ enabled: true, cents: 0, quality: "high" as const, preserve_formants: false }, ...clone(call.params) } };
          this.validateChain(chain);
          cfg.chain = chain;
        });
      case "detect_tuning":
        if (this.released) throw new DaemonError(ErrorCode.BAD_STATE, "the analysis thread is not running");
        return mockDetectTuning(this, this.activeSink() === "dsp" && this.feeding().length > 0);
      case "set_limiter":
        return mutate(() => {
          // Shared with chain B (normalizeB), like the upsampler and output.
          const chain = { ...cfg.chain, limiter: clone(call.params) };
          this.validateChain(chain);
          if (chain.limiter?.mode !== cfg.chain.limiter?.mode) this.limHeadroom = 0;
          cfg.chain = chain;
        });
      case "set_output":
        return mutate(() => {
          const chain = { ...cfg.chain, output: clone(call.params) };
          this.validateChain(chain);
          cfg.chain = chain;
        });
      case "set_formats":
        return mutate(() => {
          const formats = clone(call.params);
          if (!Array.isArray(formats) || formats.length === 0) this.bad("formats must not be empty");
          cfg.formats = formats;
        });
      case "set_keep_dac_awake":
        return mutate(() => {
          cfg.outputs.keep_dac_awake = !!call.params.enabled;
        });
      case "set_lead_mode":
        return null;
      default:
        return unhandled(call);
    }
    return UNHANDLED;
  },
} satisfies ThisType<MockDaemon>;

export type ChainHandleSlice = typeof chainHandleMethods;
