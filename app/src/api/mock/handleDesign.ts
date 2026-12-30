// Design questions: resolve a preset, check a design, convolution and upsampler responses. One slice of the call dispatcher (`handle.ts`): returns
// UNHANDLED for methods it does not own. Methods that throw through
// `bad` carry `this: MockDaemon`: TypeScript drops `never`-call narrowing
// when `this` comes from ThisType.

import { IR_FACTS } from "./fixtures";
import { catalogueDesign } from "./mockCatalogue";
import { checkDesign as mockCheckDesign } from "./mockDesignCheck";
import { convList } from "../../lib/chain";
import { mockConvResponse } from "./mockConvResponse";
import { stageInputRate } from "../../lib/upsampling/tunableCascade";
import { type ConvolutionConfig } from "../types";
import type { MockDaemon } from "./daemon";
import { UNHANDLED, unhandled, type HandleContext } from "./handleContext";

export const designHandleMethods = {
  handleDesign(this: MockDaemon, ctx: HandleContext) {
    const { call, cfg } = ctx;
    switch (call.method) {
      case "resolve_design": {
        const name = call.params?.preset;
        const design = typeof name === "string" ? catalogueDesign(name) : null;
        if (!design) this.bad(`unknown filter preset ${String(name)}`);
        return design;
      }
      case "check_design": {
        const req = call.params;
        if (!req?.design) this.bad("check_design needs a design");
        const a = this.config.chain.upsampler;
        const target = req.target ?? a.target;
        if (target !== "off" && "ratio" in target && !(target.ratio >= 1 && target.ratio <= 64)) {
          return { errors: [{ path: "target", message: `ratio must be between 1 and 64 (got ${target.ratio})` }], plans: [], notes: [] };
        }
        const rates = req.source_rate !== undefined ? [req.source_rate] : this.config.rate.allowed_rates;
        return mockCheckDesign(req.design, this.checkContext({ ...a, target }, rates));
      }
      case "conv_response": {
        const q = call.params ?? {};
        const side = q.side ?? "a";
        const device = q.device && q.device !== cfg.device ? q.device : null;
        if (side === "b" && device) this.bad("A/B side B is the master's; a follower has no side B");
        let conv = convList(cfg.chain);
        if (side === "b") {
          if (!cfg.ab) this.bad("A/B is not configured");
          conv = convList(cfg.ab!.chain_b ?? cfg.chain);
        } else if (device) {
          const f = (cfg.outputs?.followers ?? []).find((x) => x.device === device);
          if (!f) this.bad(`no follower "${device}"`);
          const own = (f!.chain_patch as { convolution?: ConvolutionConfig[] } | undefined)?.convolution;
          conv = own ?? conv.filter((c) => !c.calibration);
        }
        const channels = (path: string) => IR_FACTS[path.split("/").pop() ?? ""]?.channels ?? 2;
        return mockConvResponse(conv, this.graphRate(), side, device, channels);
      }
      case "upsampler_response": {
        const req = call.params;
        const upCfg = req?.config ?? this.chainOn().upsampler;
        const srcRate = req?.source_rate ?? this.graphRate();
        // Like the daemon, a tunable list is checked (and designed) before it is measured.
        if (upCfg.design?.kind === "tunable_cascade") {
          const { errors } = mockCheckDesign(upCfg.design, this.checkContext(upCfg, [srcRate]));
          if (errors.length > 0) this.bad(`upsampler.${errors[0].path}: ${errors[0].message}`);
        }
        // A stage alone: that row as the list designs it, ×2 from its own input rate.
        const stage = req?.stage ?? null;
        let measured = upCfg;
        let measuredRate = srcRate;
        if (stage !== null) {
          const d = upCfg.design;
          if (d?.kind !== "tunable_cascade") this.bad("stage needs a tunable cascade design");
          if (!(Number.isInteger(stage) && stage >= 0 && stage < d.stages.length)) this.bad(`stage must be below ${d.stages.length} (got ${stage})`);
          measured = { ...upCfg, target: { ratio: 2 }, preset: null, design: { kind: "tunable_cascade", stages: [d.stages[stage]] } };
          measuredRate = stageInputRate(srcRate, stage);
        }
        const res = this.buildUpsamplerResponse(measured, measuredRate);
        if (stage !== null) {
          res.design = upCfg.design ?? undefined;
          res.stage = stage;
          delete res.plan;
        }
        const w = req?.window;
        if (w) {
          // Like the daemon: up to the grid's Nyquist (source x up).
          const nyqOut = (res.source_rate * res.rate_ratio.up) / 2;
          if (!Number.isFinite(w.f_lo_hz) || !Number.isFinite(w.f_hi_hz)) this.bad("window frequencies must be finite");
          if (w.f_lo_hz < 0 || w.f_hi_hz > nyqOut) this.bad(`window must lie within 0 .. ${nyqOut} Hz`);
          if (w.f_lo_hz >= w.f_hi_hz) this.bad("window needs f_lo_hz < f_hi_hz");
          const n = Math.max(2, Math.min(4096, Math.round(w.points)));
          const freqs_hz = Array.from({ length: n }, (_, i) => (i === n - 1 ? w.f_hi_hz : w.f_lo_hz + ((w.f_hi_hz - w.f_lo_hz) * i) / (n - 1)));
          const mag = this.mockMagnitude(measured, measuredRate);
          res.window = { f_lo_hz: w.f_lo_hz, f_hi_hz: w.f_hi_hz, freqs_hz, magnitude_db: freqs_hz.map(mag) };
        }
        return res;
      }
      // The browser demo has no uploads folder.
      default:
        return unhandled(call);
    }
    return UNHANDLED;
  },
} satisfies ThisType<MockDaemon>;

export type DesignHandleSlice = typeof designHandleMethods;
