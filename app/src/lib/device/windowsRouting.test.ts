import { describe, expect, it } from "vitest";
import type { AppRule, RoutingMode, StreamInfo } from "../../api/types";
import {
  appRuleMatches,
  routeOnSink,
  ruleForStream,
  WINDOWS_ROUTING_NOTE,
  windowsRouteName,
  windowsRuleState,
  windowsStreamRoute,
  type StreamRoute,
} from "./windowsRouting";

const stream = (over: Partial<StreamInfo> = {}): StreamInfo => ({
  node: 1,
  app_name: "Firefox",
  binary: "firefox",
  media_name: null,
  rate: 48000,
  channels: 2,
  format: "F32LE",
  sink: null,
  volume: 1,
  muted: false,
  ...over,
});

const apps = (rules: AppRule[]): RoutingMode => ({ mode: "apps", rules });
const system: RoutingMode = { mode: "system" };
const pending = (sink: StreamRoute["sink"]): StreamRoute => ({ sink, pending: true, seq: 1 });
const saved = (sink: StreamRoute["sink"]): StreamRoute => ({ sink, pending: false, seq: 1 });

describe("Windows routing copy", () => {
  it("explains live applying, switching or restarting, and the manual mix", () => {
    expect(WINDOWS_ROUTING_NOTE).toContain("per-app routes apply live when the app follows Windows output switching");
    expect(WINDOWS_ROUTING_NOTE).toContain("needs its output switched in the app or a restart");
    expect(WINDOWS_ROUTING_NOTE).toContain("Windows mix rate stays manual on Device");
    expect(WINDOWS_ROUTING_NOTE).not.toContain("—");
    // The Communications role is left alone: the hint never claims it.
    expect(WINDOWS_ROUTING_NOTE.toLowerCase()).not.toContain("communications");
  });

  it("names each route target for the status copy", () => {
    expect(windowsRouteName("dsp")).toBe("Audivane DSP");
    expect(windowsRouteName("direct")).toBe("Audivane Direct");
    expect(windowsRouteName("default")).toBe("your normal output");
  });
});

describe("Windows app rule matching", () => {
  it("matches the display name or executable, any case, with .exe or a path ignored", () => {
    expect(appRuleMatches("Firefox", stream())).toBe(true);
    expect(appRuleMatches("firefox.exe", stream())).toBe(true);
    expect(appRuleMatches("FIREFOX", stream({ app_name: null, binary: "Firefox" }))).toBe(true);
    expect(appRuleMatches(String.raw`C:\Program Files\Mozilla Firefox\firefox.exe`, stream())).toBe(true);
    expect(appRuleMatches("  Firefox  ", stream())).toBe(true);
    expect(appRuleMatches("Fire", stream())).toBe(false);
    expect(appRuleMatches("", stream())).toBe(false);
    expect(appRuleMatches("Firefox", stream({ app_name: null, binary: null }))).toBe(false);
  });

  it("finds the first matching rule", () => {
    const first: AppRule = { app: "Firefox", sink: "dsp" };
    const second: AppRule = { app: "Firefox.exe", sink: "direct" };
    expect(ruleForStream(stream(), [second])).toBe(second);
    expect(ruleForStream(stream(), [first, second])).toBe(first);
    expect(ruleForStream(stream(), [{ app: "Chrome", sink: "dsp" }])).toBeUndefined();
  });

  it("treats default as any output that is not one of Audivane's", () => {
    expect(routeOnSink("dsp", "dsp")).toBe(true);
    expect(routeOnSink("dsp", "direct")).toBe(false);
    expect(routeOnSink("direct", "direct")).toBe(true);
    expect(routeOnSink("default", null)).toBe(true);
    expect(routeOnSink("default", "default")).toBe(true);
    expect(routeOnSink("default", "dsp")).toBe(false);
    expect(routeOnSink("default", "direct")).toBe(false);
  });
});

describe("Windows route state for a stream", () => {
  it("shows nothing when no rule or request applies", () => {
    expect(windowsStreamRoute(stream(), system, {})).toBeNull();
    expect(windowsStreamRoute(stream(), apps([]), {})).toBeNull();
  });

  it("shows a request as pending until it finishes", () => {
    const s = stream({ node: 7 });
    const state = windowsStreamRoute(s, apps([{ app: "Firefox", sink: "dsp" }]), { 7: pending("direct") });
    expect(state).toMatchObject({ kind: "pending", short: "Saving…", text: "Saving route to Audivane Direct…" });
  });

  it("shows applied live when the stream is on the routed output", () => {
    const rule: AppRule = { app: "Firefox", sink: "dsp" };
    expect(windowsStreamRoute(stream({ sink: "dsp" }), apps([rule]), {})).toMatchObject({
      kind: "live",
      short: "Applied live",
      text: "Applied live: Audivane DSP.",
    });
    expect(windowsStreamRoute(stream({ sink: null }), apps([{ app: "Firefox", sink: "default" }]), {})?.text).toBe(
      "Applied live: your normal output.",
    );
  });

  it("shows a saved route waiting for an app that stayed on its old output", () => {
    const rule: AppRule = { app: "Firefox", sink: "direct" };
    const state = windowsStreamRoute(stream({ sink: null }), apps([rule]), {});
    expect(state).toMatchObject({ kind: "waiting", short: "Switch or restart" });
    expect(state?.text).toBe(
      "Route saved for Audivane Direct. If the app stays on its old output, switch it in the app or restart it.",
    );
  });

  it("keeps a request's target after it finishes, including a move to the normal output and system-wide mode", () => {
    const s = stream({ node: 7, sink: "dsp" });
    expect(windowsStreamRoute(s, apps([]), { 7: saved("default") })?.kind).toBe("waiting");
    expect(windowsStreamRoute(stream({ node: 7, sink: null }), apps([]), { 7: saved("default") })?.text).toBe(
      "Applied live: your normal output.",
    );
    expect(windowsStreamRoute(s, system, { 7: saved("direct") })?.kind).toBe("waiting");
    expect(windowsStreamRoute({ ...s, sink: "direct" }, system, { 7: saved("direct") })?.kind).toBe("live");
  });

  it("prefers the remembered rule over an older request in Selected-apps mode", () => {
    const s = stream({ node: 7, sink: "dsp" });
    const state = windowsStreamRoute(s, apps([{ app: "Firefox", sink: "dsp" }]), { 7: saved("direct") });
    expect(state).toMatchObject({ kind: "live", text: "Applied live: Audivane DSP." });
  });
});

describe("Windows route state for a remembered app", () => {
  const rule: AppRule = { app: "Firefox", sink: "direct" };

  it("says the route is used the next time an app that is not playing plays", () => {
    const state = windowsRuleState(rule, [stream({ app_name: "Chrome", binary: "chrome", sink: "dsp" })], {});
    expect(state).toMatchObject({ kind: "idle", short: "Next time it plays" });
    expect(state.text).toBe("Saved for Audivane Direct. It is used the next time this app plays.");
  });

  it("shows saving while one of the app's streams has a request on its way", () => {
    const s = stream({ node: 3, sink: null });
    expect(windowsRuleState(rule, [s], { 3: pending("direct") })).toMatchObject({
      kind: "pending",
      short: "Saving…",
      text: "Saving route to Audivane Direct…",
    });
  });

  it("shows live only when every playing stream of the app reached the route", () => {
    const one = stream({ node: 1, app_name: "Firefox", sink: "direct" });
    const two = stream({ node: 2, app_name: null, binary: "Firefox", sink: "direct" });
    expect(windowsRuleState(rule, [one, two], {})).toMatchObject({ kind: "live", short: "Applied live" });

    const stayed = stream({ node: 3, app_name: "Firefox", sink: "dsp" });
    expect(windowsRuleState(rule, [one, stayed], {})).toMatchObject({ kind: "waiting", short: "Switch or restart" });
  });
});
