// The call dispatcher: the running and music guards, then each domain
// slice in turn (`handle*` beside this file) until one owns the method.
// A method no slice owns is unknown, like the daemon's.

import { DaemonError, ErrorCode } from "../transport";
import type { MockDaemon } from "./daemon";
import { UNHANDLED, type AssertNever, type HandleContext, type UnhandledMethods } from "./handleContext";
import type { Call } from "../generated/Call";

/**
 * Exhaustiveness across the slices, tied to their actual `case`s: each
 * slice's `default` records the `Call` union its switch did not take
 * (see `unhandled` in `handleContext.ts`), so the intersection of all
 * remainders (over their method names, which is the same set without
 * exploding the object unions) is the calls no slice owns. That must
 * be `never`: adding a `Call` method (or dropping a `case`) without
 * owning it somewhere, including the deliberately unserved
 * `bundle_ab`/`measure_*` cases in `handleBundle.ts`, fails typecheck
 * here instead of degrading to the runtime unknown-method reply.
 */
type UnhandledAcrossSlices =
  UnhandledMethods<ReturnType<MockDaemon["handleConfig"]>> &
  UnhandledMethods<ReturnType<MockDaemon["handleBundle"]>> &
  UnhandledMethods<ReturnType<MockDaemon["handleChain"]>> &
  UnhandledMethods<ReturnType<MockDaemon["handleHarmonics"]>> &
  UnhandledMethods<ReturnType<MockDaemon["handleDevices"]>> &
  UnhandledMethods<ReturnType<MockDaemon["handleAb"]>> &
  UnhandledMethods<ReturnType<MockDaemon["handleStreams"]>> &
  UnhandledMethods<ReturnType<MockDaemon["handleVolume"]>> &
  UnhandledMethods<ReturnType<MockDaemon["handlePresets"]>> &
  UnhandledMethods<ReturnType<MockDaemon["handleDesign"]>> &
  UnhandledMethods<ReturnType<MockDaemon["handleMisc"]>>;

export type AllCallsHandled = AssertNever<UnhandledAcrossSlices>;

export const handleMethods = {
  handle(this: MockDaemon, call: Call): unknown {
    if (!this.running) throw new DaemonError(ErrorCode.DISCONNECTED, "the engine is not running");
    const { method } = call;
    // "Your music": hidden features are refused; the engine's calls take its branches below.
    const music = this.musicGuard(call);
    const cfg = this.config;
    const mutate = (fn: () => void) => {
      fn();
      this.normalizeB();
      // A measurement is of one pair: a change to either side ends it (a level or label change does not).
      if (this.abMeasure && this.abMeasure.pair !== this.abPair()) this.abMeasureEnd("cancelled: the compared chains changed");
      this.emitConfig();
      return null;
    };
    const ctx: HandleContext = { call, method, cfg, music, mutate };
    let result: unknown = this.handleConfig(ctx);
    if (result !== UNHANDLED) return result;
    result = this.handleBundle(ctx);
    if (result !== UNHANDLED) return result;
    result = this.handleChain(ctx);
    if (result !== UNHANDLED) return result;
    result = this.handleHarmonics(ctx);
    if (result !== UNHANDLED) return result;
    result = this.handleDevices(ctx);
    if (result !== UNHANDLED) return result;
    result = this.handleAb(ctx);
    if (result !== UNHANDLED) return result;
    result = this.handleStreams(ctx);
    if (result !== UNHANDLED) return result;
    result = this.handleVolume(ctx);
    if (result !== UNHANDLED) return result;
    result = this.handlePresets(ctx);
    if (result !== UNHANDLED) return result;
    result = this.handleDesign(ctx);
    if (result !== UNHANDLED) return result;
    result = this.handleMisc(ctx);
    if (result !== UNHANDLED) return result;
    throw new DaemonError(ErrorCode.INVALID_REQUEST, `unknown method "${method}"`);
  },
} satisfies ThisType<MockDaemon>;

export type HandleSlice = typeof handleMethods;
