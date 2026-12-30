// Windows per-app routing: what the routing UI says about a route saved for
// an app. Windows persists the output per executable and moves a playing app
// live only when the app follows output switching; other apps keep playing
// where they were until their output is switched in the app or they restart.
// The Windows mix rate is chosen by hand on the Device page.

import type { AppRule, RoutingMode, SinkChoice, StreamInfo } from "../../api/types";

/** A route edit requested in this window for one stream. */
export interface StreamRoute {
  /** The output asked for. */
  sink: SinkChoice;
  /** The request is still being sent. */
  pending: boolean;
  /** Per-stream request number, so an old reply cannot clear a newer edit. */
  seq: number;
}

export type WindowsRouteKind = "pending" | "live" | "waiting" | "idle";

export interface WindowsRouteState {
  kind: WindowsRouteKind;
  /** The short state shown in a Remembered-apps chip. */
  short: string;
  /** The full sentence shown beside a playing stream or in a tooltip. */
  text: string;
}

/** The Windows routing explanation: live applying, app action, manual mix. */
export const WINDOWS_ROUTING_NOTE =
  "On Windows, per-app routes apply live when the app follows Windows output switching. An app that keeps its old output needs its output switched in the app or a restart. The Windows mix rate stays manual on Device.";

const ROUTE_NAME: Record<SinkChoice, string> = {
  dsp: "Audivane DSP",
  direct: "Audivane Direct",
  default: "your normal output",
};

/** A route target as the state copy names it ("your normal output" for default). */
export function windowsRouteName(sink: SinkChoice): string {
  return ROUTE_NAME[sink];
}

/** The executable-without-`.exe` needle the daemon's `rule_matches` compares against. */
function ruleNeedle(rule: string): string | null {
  const trimmed = rule.trim();
  if (!trimmed) return null;
  const file = trimmed.split(/[\\/]/).pop() ?? "";
  const stem = file.toLowerCase().endsWith(".exe") ? file.slice(0, -4) : file;
  return stem ? stem.toLowerCase() : null;
}

/**
 * Whether an app rule names this stream's app: its display name or binary
 * (without `.exe`), case-insensitively, with `.exe` or a path ignored in the
 * rule. Mirrors the daemon's Windows rule matching.
 */
export function appRuleMatches(rule: string, stream: Pick<StreamInfo, "app_name" | "binary">): boolean {
  const want = ruleNeedle(rule);
  if (!want) return false;
  return [stream.app_name, stream.binary].some((name) => !!name && name.toLowerCase() === want);
}

/** The first rule that matches a stream's app, as the daemon chooses it. */
export function ruleForStream(stream: StreamInfo, rules: readonly AppRule[]): AppRule | undefined {
  return rules.find((rule) => appRuleMatches(rule.app, stream));
}

/** Whether a stream is playing on the output a route names (`default` means anywhere outside Audivane). */
export function routeOnSink(sink: SinkChoice, streamSink: StreamInfo["sink"]): boolean {
  if (sink === "default") return streamSink !== "dsp" && streamSink !== "direct";
  return streamSink === sink;
}

function pendingState(sink: SinkChoice): WindowsRouteState {
  return { kind: "pending", short: "Saving…", text: `Saving route to ${windowsRouteName(sink)}…` };
}

function liveState(sink: SinkChoice): WindowsRouteState {
  return { kind: "live", short: "Applied live", text: `Applied live: ${windowsRouteName(sink)}.` };
}

function waitingState(sink: SinkChoice): WindowsRouteState {
  return {
    kind: "waiting",
    short: "Switch or restart",
    text: `Route saved for ${windowsRouteName(sink)}. If the app stays on its old output, switch it in the app or restart it.`,
  };
}

/**
 * What the routing UI shows for one playing stream on Windows, or null when
 * no route or request applies to it. In Selected-apps mode the remembered
 * rule is the route; a route asked for in this window (also in system-wide
 * mode, and for "Not through Audivane") keeps its state until the app's
 * stream is gone.
 */
export function windowsStreamRoute(
  stream: StreamInfo,
  routing: RoutingMode,
  routes: Readonly<Record<number, StreamRoute>>,
): WindowsRouteState | null {
  const edit = routes[stream.node];
  if (edit?.pending) return pendingState(edit.sink);
  const rule = routing.mode === "apps" ? ruleForStream(stream, routing.rules) : undefined;
  const target = rule?.sink ?? edit?.sink;
  if (target === undefined) return null;
  return routeOnSink(target, stream.sink) ? liveState(target) : waitingState(target);
}

/**
 * The state of one remembered app route: saving (a request for one of its
 * streams is on its way), idle (the app is not playing), live (every playing
 * stream of the app is on the routed output), or waiting for the app to
 * switch or restart.
 */
export function windowsRuleState(
  rule: AppRule,
  streams: readonly StreamInfo[],
  routes: Readonly<Record<number, StreamRoute>>,
): WindowsRouteState {
  const playing = streams.filter((stream) => appRuleMatches(rule.app, stream));
  const pending = playing.map((stream) => routes[stream.node]).find((route) => route?.pending);
  if (pending) return pendingState(pending.sink);
  if (playing.length === 0) {
    return {
      kind: "idle",
      short: "Next time it plays",
      text: `Saved for ${windowsRouteName(rule.sink)}. It is used the next time this app plays.`,
    };
  }
  if (playing.every((stream) => routeOnSink(rule.sink, stream.sink))) return liveState(rule.sink);
  return waitingState(rule.sink);
}
