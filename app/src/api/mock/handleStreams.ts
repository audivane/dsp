// Per-app streams: listing, their volumes, routing to a sink and now playing. One slice of the call dispatcher (`handle.ts`): returns
// UNHANDLED for methods it does not own. Methods that throw through
// `bad` carry `this: MockDaemon`: TypeScript drops `never`-call narrowing
// when `this` comes from ThisType.

import { clone } from "./fixtures";
import { DaemonError, ErrorCode } from "../transport";
import type { MockDaemon } from "./daemon";
import { UNHANDLED, unhandled, type HandleContext } from "./handleContext";

export const streamsHandleMethods = {
  handleStreams(this: MockDaemon, ctx: HandleContext) {
    const { call, cfg, mutate, method } = ctx;
    switch (call.method) {
      case "list_streams":
        return clone(this.visibleStreams());
      case "set_stream_volume":
        if (this.legacyStreamVolume) throw new DaemonError(ErrorCode.INVALID_REQUEST, `unknown method "${method}"`);
        return this.setStreamVolume(call.params);
      case "route": {
        const { target, sink } = call.params;
        this.streams = this.streams.map((s) => {
          const hit = "node" in target ? s.node === target.node : s.app_name?.toLowerCase() === target.app.toLowerCase();
          return hit ? { ...s, sink: sink === "default" ? (cfg.routing.mode === "system" ? "dsp" : null) : sink } : s;
        });
        this.emit({ event: "streams", data: this.visibleStreams() });
        this.emitStatus();
        return null;
      }
      case "set_routing_mode":
        return mutate(() => {
          this.validateRouting(call.params);
          cfg.routing = clone(call.params);
          this.streams = this.streams.map((s) => {
            if (cfg.routing.mode === "system") return { ...s, sink: s.sink === "direct" ? "direct" : "dsp" };
            const rule = cfg.routing.rules.find((r) => r.app.toLowerCase() === (s.app_name ?? "").toLowerCase());
            return { ...s, sink: rule ? (rule.sink === "default" ? null : rule.sink) : s.sink === "direct" ? "direct" : null };
          });
          this.emit({ event: "streams", data: this.visibleStreams() });
        });
      case "now_playing":
        return clone(this.nowPlaying);
      default:
        return unhandled(call);
    }
    return UNHANDLED;
  },
} satisfies ThisType<MockDaemon>;

export type StreamsHandleSlice = typeof streamsHandleMethods;
