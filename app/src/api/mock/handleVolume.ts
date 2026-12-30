// Level writes (plain and guarded) and the outputs hardware mixers. One slice of the call dispatcher (`handle.ts`): returns
// UNHANDLED for methods it does not own. Methods that throw through
// `bad` carry `this: MockDaemon`: TypeScript drops `never`-call narrowing
// when `this` comes from ThisType.

import { DaemonError, ErrorCode } from "../transport";
import { liveFollowers } from "../../lib/device/followers";
import { type HardwareVolume, BALANCE_MAX_DB, VOLUME_MAX_DB, VOLUME_MIN_DB } from "../types";
import type { MockDaemon } from "./daemon";
import { UNHANDLED, unhandled, type HandleContext } from "./handleContext";

export const volumeHandleMethods = {
  handleVolume(this: MockDaemon, ctx: HandleContext) {
    const { call, cfg, music, method } = ctx;
    switch (call.method) {
      case "set_volume_guarded":
      case "set_volume": {
        const given = call.params;
        // A guarded write changes only the fields it carries.
        const v = {
          volume_db: given.volume_db ?? this.volume.volume_db,
          balance_db: given.balance_db ?? this.volume.balance_db,
          muted: given.muted ?? this.volume.muted,
        };
        if (call.method === "set_volume_guarded") {
          // A daemon that predates guarded writes does not know the method.
          if (this.legacyVolume) throw new DaemonError(ErrorCode.INVALID_REQUEST, `unknown method "${method}"`);
          const g = call.params;
          if (g.if_instance !== this.instance) {
            throw new DaemonError(ErrorCode.STALE_INSTANCE, `this volume change was made for engine instance "${g.if_instance}", which has since restarted`);
          }
          if (g.if_revision !== this.revision) {
            throw new DaemonError(ErrorCode.STALE_REVISION, `the volume changed since revision ${g.if_revision} (now ${this.revision})`);
          }
        }
        if (!(v.volume_db >= VOLUME_MIN_DB && v.volume_db <= VOLUME_MAX_DB)) this.bad(`volume_db must be within ${VOLUME_MIN_DB}..=${VOLUME_MAX_DB} dB`);
        if (!(Math.abs(v.balance_db) <= BALANCE_MAX_DB)) this.bad(`balance_db must be within ±${BALANCE_MAX_DB} dB`);
        this.levelChange(() => {
          this.volume = { ...this.volume, volume_db: Math.max(this.volume.min_db, Math.min(this.volume.max_db, v.volume_db)), balance_db: v.balance_db, muted: v.muted };
        });
        cfg.volume = { ...cfg.volume, volume_db: this.volume.volume_db, balance_db: v.balance_db, muted: v.muted };
        if (music) this.music?.setVolume(this.volume.volume_db, this.volume.muted);
        this.emitConfig();
        return this.volumeStatus();
      }
      case "get_hardware_volume":
      case "set_hardware_volume":
      case "step_hardware_volume": {
        const card = (d: string) => /CARD=([^,]+)/.exec(d)?.[1] ?? d;
        const outputs = [cfg.device, ...liveFollowers(cfg.outputs).map((f) => f.device)];
        const groups: string[][] = [];
        for (const o of outputs) {
          const g = groups.find((x) => card(x[0]) === card(o));
          if (g) {
            if (!g.includes(o)) g.push(o);
          } else groups.push([o]);
        }
        const entry = (g: string[]): HardwareVolume => ({ device: g[0], outputs: g, card_token: card(g[0]), available: true, control: "PCM", level_db: this.hwLevels.get(card(g[0])) ?? -20, min_db: -100, max_db: 0 });
        if (call.method === "get_hardware_volume") return groups.map(entry);
        const { device, card_token } = call.params;
        const g = groups.find((x) => x.includes(device));
        if (!g) this.bad(`${JSON.stringify(device)} is not one of Audivane's outputs.`);
        if (card_token !== card(g[0])) {
          throw new DaemonError(ErrorCode.BAD_STATE, "This output's DAC changed. Read its current mixer level before adjusting it.");
        }
        const level = call.method === "step_hardware_volume"
          ? (entry(g).level_db ?? -20) + (call.params.up ? 0.5 : -0.5)
          : call.params.level_db;
        if (!Number.isFinite(level)) this.bad("level_db must be a number of dB");
        this.hwLevels.set(card(g[0]), Math.floor(Math.max(-100, Math.min(0, level)) * 2) / 2);
        return entry(g);
      }
      default:
        return unhandled(call);
    }
    return UNHANDLED;
  },
} satisfies ThisType<MockDaemon>;

export type VolumeHandleSlice = typeof volumeHandleMethods;
