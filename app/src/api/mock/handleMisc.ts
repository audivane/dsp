// The remaining calls: meters, self test, device release, subscription, shutdown and uploads. One slice of the call dispatcher (`handle.ts`): returns
// UNHANDLED for methods it does not own. Methods that throw through
// `bad` carry `this: MockDaemon`: TypeScript drops `never`-call narrowing
// when `this` comes from ThisType.

import { DaemonError, ErrorCode } from "../transport";
import { type SelfTestResult } from "../types";
import type { MockDaemon } from "./daemon";
import { UNHANDLED, unhandled, type HandleContext } from "./handleContext";

export const miscHandleMethods = {
  handleMisc(this: MockDaemon, ctx: HandleContext) {
    const { call, cfg } = ctx;
    switch (call.method) {
      case "meters":
        return this.meters();
      case "self_test": {
        if (this.released) throw new DaemonError(ErrorCode.BAD_STATE, "the device is released");
        const r: SelfTestResult = {
          passed: true,
          frames: 96000,
          rate: 44100,
          format: cfg.formats[0] ?? "s32",
          expected_hash: "9f2c41ad07e3b5d1",
          actual_hash: "9f2c41ad07e3b5d1",
          detail: "96000 frames matched",
        };
        return new Promise((res) => setTimeout(() => res(r), 1200));
      }
      case "release_device":
        this.released = true;
        this.emitStatus();
        return null;
      case "acquire_device":
        this.released = false;
        // The followers reopen and lock again.
        for (const d of this.followerSince.keys()) this.followerSince.set(d, this.followerClock());
        this.emitStatus();
        return null;
      case "play_windows_input":
        return null;
      case "subscribe":
        return null;
      case "shutdown":
        this.running = false;
        for (const l of this.connListeners) l(false);
        return null;
      case "uploads_list":
        return { folder: "", entries: [] };
      case "uploads_remove":
        return null;
      // Room calibration on side B and measurement require the real daemon.
      // Keep the browser's unknown-method reply for these calls.
      default:
        return unhandled(call);
    }
    return UNHANDLED;
  },
} satisfies ThisType<MockDaemon>;

export type MiscHandleSlice = typeof miscHandleMethods;
