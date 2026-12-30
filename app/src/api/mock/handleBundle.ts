// Room-calibration bundle calls, and the measurement/bundle-on-B calls the browser mock does not serve. One slice of the call dispatcher (`handle.ts`): returns
// UNHANDLED for methods it does not own. Methods that throw through
// `bad` carry `this: MockDaemon`: TypeScript drops `never`-call narrowing
// when `this` comes from ThisType.

import { IR_DIR } from "./fixtures";
import { convList } from "../../lib/chain";
import { calibrationShortfall, DEFAULT_MAX_FOLLOWERS } from "../../lib/device/followers";
import type { MockDaemon } from "./daemon";
import { UNHANDLED, unhandled, type HandleContext } from "./handleContext";

export const bundleHandleMethods = {
  handleBundle(this: MockDaemon, ctx: HandleContext) {
    const { call, cfg, mutate } = ctx;
    const corrected = [cfg.chain.speaker, cfg.ab?.chain_b?.speaker].some((s) => s?.enabled && s.compensated);
    if (corrected && (call.method === "bundle_load" || (call.method === "bundle_enable" && call.params.on))) {
      this.bad("Turn off Speaker Lab. This export already includes neutral Roomcal.");
    }
    switch (call.method) {
      case "bundle_load":
        return mutate(() => {
          const path = call.params?.path ?? "";
          if (!path.endsWith(".json")) this.bad(`bundle_load: ${path}: not a bundle manifest`);
          const item = {
            name: "Room calibration: desk",
            enabled: true,
            ir_path: "",
            gain_db: 0,
            calibration: true,
            matrix: [
              { in: 0, out: 0, ir_path: IR_DIR + "mains_LL.wav", gain_db: 0 },
              { in: 1, out: 1, ir_path: IR_DIR + "mains_RR.wav", gain_db: 0 },
            ],
          };
          cfg.chain.convolution = [...convList(cfg.chain).filter((c) => !c.calibration), item];
          cfg.calibration = { path, label: "desk", design_rate_hz: 48000, master: item, followers: [] };
        });
      case "bundle_unload":
        return mutate(() => {
          if (!cfg.calibration) this.bad("no room calibration is loaded");
          cfg.chain.convolution = convList(cfg.chain).filter((c) => !c.calibration);
          delete cfg.calibration;
        });
      case "bundle_gain":
        mutate(() => {
          const p = call.params ?? { device: null, gain_db: null };
          const c = cfg.calibration;
          if (!c) this.conflict("no room calibration is loaded");
          const g = p.gain_db ?? null;
          if (g !== null && !(g >= -60 && g <= 24)) this.bad(`bundle_gain: gain_db must be between -60 and 24 dB (got ${g})`);
          const main = !p.device || p.device === "master" || p.device === cfg.device;
          const f = main ? null : c.followers.find((x) => x.device === p.device);
          if (!main && !f) this.bad(`bundle_gain: ${p.device} is not a part of the loaded calibration`);
          const item = main ? c.master : f!.item;
          if (!item) this.bad("bundle_gain: the loaded calibration has no master part");
          const base = (main ? c.master_manifest_gain_db : f!.manifest_gain_db) ?? item.gain_db;
          item.gain_db = g ?? base;
          const keep = item.gain_db !== base ? base : undefined;
          if (main) {
            if (keep === undefined) delete c.master_manifest_gain_db;
            else c.master_manifest_gain_db = keep;
            cfg.chain.convolution = convList(cfg.chain).map((x) => (x.calibration ? { ...x, gain_db: item.gain_db } : x));
          } else if (keep === undefined) delete f!.manifest_gain_db;
          else f!.manifest_gain_db = keep;
        });
        return this.calibrationStatus();
      case "bundle_enable":
        mutate(() => {
          const c = cfg.calibration;
          if (!c) this.bad("bundle_enable: nothing changed: no room calibration is loaded");
          const on = Boolean(call.params?.on);
          const limit = cfg.outputs.max_followers ?? DEFAULT_MAX_FOLLOWERS;
          const short = on ? calibrationShortfall(cfg, limit) : null;
          if (short) {
            this.bad(`bundle_enable: Raise Maximum extra outputs to at least ${short.needed} (currently ${limit}) before turning on room calibration “${short.label}”. It plays on ${short.device}, which is parked.`);
          }
          // As the daemon: each follower keeps its own enabled flag. Off,
          // its calibrated followers are muted at runtime instead (status).
          c.enabled = on;
          // As the daemon: off, the placed copies are disabled; on, they play.
          cfg.chain.convolution = convList(cfg.chain).map((x) => (x.calibration ? { ...x, enabled: on } : x));
        });
        return this.calibrationStatus();
      case "bundle_show":
        return this.calibrationStatus();
      case "bundle_ab":
      case "measure_play":
      case "measure_stop":
      case "measure_status":
      case "measure_run":
        break;
      default:
        return unhandled(call);
    }
    return UNHANDLED;
  },
} satisfies ThisType<MockDaemon>;

export type BundleHandleSlice = typeof bundleHandleMethods;
