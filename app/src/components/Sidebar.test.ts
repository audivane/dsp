import { createElement, isValidElement, type ReactElement, type ReactNode } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { beforeEach, expect, it, vi } from "vitest";
import { MockDaemon } from "../api/mock/mock";
import type { FollowerConfig } from "../api/types";
import type { AppState } from "../store/store";
import { Sidebar } from "./Sidebar";

type Fixture = Pick<AppState, "config" | "status" | "clipNoLimiter" | "irInfo" | "devices" | "caps" | "harmonicsPresets" | "harmonicsCircuitPresets" | "eqTarget" | "view" | "stageCaps">;
const fixture = vi.hoisted(() => ({ state: {} as Fixture, calls: [] as unknown[][] }));
vi.mock("../store/store", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../store/store")>()),
  useApp: (select: (s: Fixture) => unknown) => select(fixture.state),
  store: () => ({
    currentDevice: () => undefined,
    loadHarmonicsPresets: async () => undefined,
    setEqEnabled: (on: boolean) => fixture.calls.push(["setEqEnabled", on]),
    setView: (v: string) => fixture.calls.push(["setView", v]),
  }),
}));

beforeEach(() => {
  const daemon = new MockDaemon();
  fixture.calls = [];
  fixture.state = {
    config: structuredClone(daemon.config),
    status: daemon.status(),
    clipNoLimiter: false,
    irInfo: {},
    devices: [],
    caps: { presets: true } as AppState["caps"],
    harmonicsPresets: null,
    harmonicsCircuitPresets: null,
    eqTarget: null,
    view: "eq",
    stageCaps: { dc_block: true, pitch: true, crossfeed: true, harmonics: true, limiter: true, tilt: true, volumeSettings: true, ditherKinds: true },
  } as Fixture;
});

const addFollower = () => fixture.state.config!.outputs.followers.push({ output_id: "o1", device: "hw:CARD=USB,DEV=0", enabled: true, trim_ms: 0, volume_db: 0, follow_volume: false } as FollowerConfig);

/** The EQ item's power button markup. */
function eqPower(): string {
  const h = renderToStaticMarkup(createElement(Sidebar));
  const item = h.split('class="nav-item stage').find((s) => s.includes(">Parametric EQ"))!;
  return item.split("<button")[1].split(">")[0];
}

const eqItemHtml = () => renderToStaticMarkup(createElement(Sidebar)).split(">Parametric EQ")[1].split("</span>")[0];

it("without other devices the EQ power keeps its plain label", () => {
  expect(eqPower()).toContain('aria-label="Parametric EQ on"');
  expect(eqItemHtml()).not.toContain("nav-scope");
});

it("with a device listed, the EQ power is labelled Main, visibly and for assistive tech", () => {
  addFollower();
  expect(eqPower()).toContain('aria-label="Main EQ on"');
  expect(eqPower()).toContain("main output");
  expect(eqItemHtml()).toContain('class="nav-scope" aria-hidden="true">Main');
});

it("a device target alone also labels it Main", () => {
  fixture.state.eqTarget = "o1";
  expect(eqPower()).toContain('aria-label="Main EQ on"');
});

it("the labelled power still switches the main EQ only", () => {
  addFollower();
  fixture.state.eqTarget = "o1";
  const on = !!fixture.state.config!.chain.eq;
  // Sidebar uses state and an effect: render it once through the server
  // renderer for markup, then walk its element tree for the EQ item's handler.
  let onPower: (() => void) | undefined;
  const walk = (n: ReactNode) => {
    if (Array.isArray(n)) return n.forEach(walk);
    if (!isValidElement(n)) return;
    const el = n as ReactElement<{ id?: string; onPower?: () => void; children?: ReactNode }>;
    if (el.props.id === "eq" && el.props.onPower) onPower = el.props.onPower;
    walk(el.props.children);
  };
  const Probe = () => {
    walk(Sidebar());
    return null;
  };
  renderToStaticMarkup(createElement(Probe));
  onPower!();
  expect(fixture.calls).toEqual([["setEqEnabled", !on]]);
});
