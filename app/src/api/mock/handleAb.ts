// A/B comparison: configure, level-match measurement, blind test and side selection. One slice of the call dispatcher (`handle.ts`): returns
// UNHANDLED for methods it does not own. Methods that throw through
// `bad` carry `this: MockDaemon`: TypeScript drops `never`-call narrowing
// when `this` comes from ThisType.

import { DaemonError, ErrorCode } from "../transport";
import { normalizeAbWithChainA } from "./model";
import type { MockDaemon } from "./daemon";
import { UNHANDLED, unhandled, type HandleContext } from "./handleContext";

export const abHandleMethods = {
  handleAb(this: MockDaemon, ctx: HandleContext) {
    const { call, cfg, music, mutate } = ctx;
    switch (call.method) {
      case "set_ab": {
        if (music) return this.musicSetAb(call.params);
        const notes: string[] = [];
        mutate(() => {
          if (call.params == null) {
            cfg.ab = null;
            this.abSide = "a";
            return;
          }
          const { ab: next, notes: abNotes } = normalizeAbWithChainA(call.params, cfg.chain);
          this.validateAb(next, cfg.chain);
          this.validateLiveStages({ ...cfg, ab: next });
          this.admitCpu({ ...cfg, ab: next });
          this.abOvers = { a: 0, b: 0 };
          this.abBlind = false;
          notes.push(...abNotes);
          cfg.ab = next;
        });
        return { ...(this.status().ab ?? { enabled: false, current: "a", blind: false, offset_db: 0, error: null }), ...(notes.length ? { notes } : {}) };
      }
      case "ab_measure": {
        const p = call.params;
        if (music) return this.musicMeasure(p);
        if (!cfg.ab) throw new DaemonError(ErrorCode.INVALID_PARAMS, "A/B is not configured");
        if (p.cancel && p.accept) throw new DaemonError(ErrorCode.INVALID_PARAMS, "ab_measure: cancel and accept exclude each other");
        if (p.cancel) {
          if (this.abMeasure) this.abMeasureEnd(null);
          this.emitStatus();
          return this.status().ab;
        }
        if (p.accept) {
          const m = this.abMeasure;
          if (!m) throw new DaemonError(ErrorCode.BAD_STATE, "no A/B level measurement is running");
          if (m.offset === null) throw new DaemonError(ErrorCode.BAD_STATE, "nothing measured yet: play some music first");
          this.abMeasureLock(m.offset, m.seconds);
          return this.status().ab;
        }
        if (this.abBlind) throw new DaemonError(ErrorCode.BAD_STATE, "a blind test is running: the level is locked");
        const max = p.max_seconds === undefined ? 60 : Number(p.max_seconds);
        if (!Number.isFinite(max) || max < 10 || max > 300) throw new DaemonError(ErrorCode.INVALID_PARAMS, "ab_measure: max_seconds must be 10 to 300");
        this.abMeasureStart(max);
        this.emitStatus();
        return this.status().ab;
      }
      case "ab_blind": {
        if (music) {
          this.musicBlind(!!call.params.enabled);
          this.emitStatus();
          return this.status().ab ?? { enabled: false, current: "a", blind: false, offset_db: 0, error: null };
        }
        if (call.params.enabled && !cfg.ab) throw new DaemonError(ErrorCode.INVALID_PARAMS, "A/B is not configured");
        if (call.params.enabled && this.abMeasure) this.abMeasureEnd(null);
        this.abBlind = !!call.params.enabled && !!cfg.ab;
        this.emitStatus();
        return this.status().ab ?? { enabled: false, current: "a", blind: false, offset_db: 0, error: null };
      }
      case "ab_select": {
        const { side, crossfade_ms } = call.params;
        if (!(Number.isFinite(crossfade_ms) && crossfade_ms >= 0 && crossfade_ms <= 5000)) this.bad(`crossfade_ms must be between 0 and 5000 ms (got ${crossfade_ms})`);
        if (!cfg.ab) throw new DaemonError(ErrorCode.INVALID_PARAMS, "A/B is not configured");
        this.abSide = side;
        this.abOvers = { a: 0, b: 0 };
        if (music) this.music?.select(side, crossfade_ms);
        this.emitStatus();
        return this.status().ab;
      }
      default:
        return unhandled(call);
    }
    return UNHANDLED;
  },
} satisfies ThisType<MockDaemon>;

export type AbHandleSlice = typeof abHandleMethods;
