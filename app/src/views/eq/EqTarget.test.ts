import { createElement, isValidElement, type ReactElement, type ReactNode } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { beforeEach, expect, it, vi } from "vitest";
import type { FollowerConfig, FollowerState, OutputEqEntry, OutputEqMode } from "../../api/types";
import { outputEqLockedReason } from "../../store/slices/outputEq";
import type { AppState } from "../../store/store";
import { EqTargetBar } from "./EqTarget";

type Fixture = Pick<AppState, "eqTarget" | "outputEqCap" | "outputEq" | "devices" | "outputEqErrors"> & {
  config: { outputs: { followers: FollowerConfig[]; max_followers?: number } } | null;
  status: { outputs: { followers: { device: string; state: FollowerState; error: string | null }[] } } | null;
};
const fixture = vi.hoisted(() => ({
  state: {} as Fixture,
  calls: [] as unknown[][],
}));
vi.mock("../../store/store", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../store/store")>()),
  useApp: (select: (s: Fixture) => unknown) => select(fixture.state),
  store: () => ({
    eqLockedReason(of: string | null) {
      const s = fixture.state;
      return of === null ? null : outputEqLockedReason(s.outputEq?.followers.find((e) => e.output_id === of), s.outputEqCap);
    },
    setEqTarget: (t: string | null) => fixture.calls.push(["setEqTarget", t]),
    setView: (v: string) => fixture.calls.push(["setView", v]),
    setOutputEqMode: (id: string, m: OutputEqMode) => fixture.calls.push(["setOutputEqMode", id, m]),
    setOutputEqError() {},
  }),
}));

const follower = (n: number, device = `hw:CARD=USB${n},DEV=0`): FollowerConfig => ({ output_id: `o${n}`, device, enabled: true, trim_ms: 0, volume_db: 0, follow_volume: false });
const entry = (f: FollowerConfig, mode: OutputEqMode = "inherit"): OutputEqEntry => ({ output_id: f.output_id!, device: f.device, mode, profile: null });

function setup(followers: FollowerConfig[], target: string | null, modes: Record<string, OutputEqMode> = {}) {
  fixture.state = {
    eqTarget: target,
    outputEqCap: true,
    outputEq: { revision: "r1", followers: followers.map((f) => entry(f, modes[f.output_id!])) },
    devices: [],
    outputEqErrors: {},
    config: { outputs: { followers, max_followers: 3 } },
    status: { outputs: { followers: followers.map((f) => ({ device: f.device, state: "locked", error: null })) } },
  };
}

const html = () => renderToStaticMarkup(createElement(EqTargetBar));

/** Every button in the strip by its text, with its click handler. */
function buttons(): Map<string, () => void> {
  const found = new Map<string, () => void>();
  const walk = (n: ReactNode) => {
    if (Array.isArray(n)) return n.forEach(walk);
    if (!isValidElement(n)) return;
    const el = n as ReactElement<{ children?: ReactNode; onClick?: () => void }>;
    if (el.type === "button" && typeof el.props.children === "string" && el.props.onClick) found.set(el.props.children, el.props.onClick);
    walk(el.props.children);
  };
  walk(EqTargetBar());
  return found;
}

beforeEach(() => {
  fixture.calls = [];
});

it("stays hidden on the main output with no other device", () => {
  setup([], null);
  expect(html()).toBe("");
});

it("on the main output, names it Main and lists every device, parked ones marked, with no way-back buttons", () => {
  const list = [1, 2, 3, 4, 5].map((n) => follower(n));
  setup(list, null);
  const h = html();
  expect(h).toContain('aria-label="EQ target: Main output"');
  expect(h).toContain(">Main</span>");
  for (const f of list) expect(h).toContain(f.device);
  expect(h).toContain("hw:CARD=USB4,DEV=0 (parked)");
  expect(h).toContain("hw:CARD=USB5,DEV=0 (parked)");
  expect(h).not.toContain("hw:CARD=USB3,DEV=0 (parked)");
  expect([...buttons().keys()]).toEqual([]);
});

it("on a device, names it and offers one-action paths to Edit Main and Device", () => {
  const f = follower(1);
  setup([f], "o1", { o1: "own" });
  const h = html();
  expect(h).toContain(`aria-label="EQ target: ${f.device}"`);
  expect(h).toContain(">Also play on</span>");
  const b = buttons();
  b.get("Edit Main")!();
  b.get("Device")!();
  expect(fixture.calls).toEqual([
    ["setEqTarget", null],
    ["setView", "device"],
  ]);
});

it("names following Main and editing Main differently, and says which one replaces Own", () => {
  const f = follower(1);
  setup([f], "o1", { o1: "own" });
  const h = html();
  expect(h).not.toContain(">Main EQ<");
  expect(h).toMatch(/title="Play the main output&#x27;s EQ and follow every change to it\. Replaces this device&#x27;s own EQ\."[^>]*>Follow Main</);
  expect(h).toMatch(/title="Plays no EQ\. Replaces this device&#x27;s own EQ\."[^>]*>Off</);
  expect(h).toMatch(/title="Open the main output&#x27;s EQ here\. This device&#x27;s EQ is not changed\."[^>]*>Edit Main</);
  setup([f], "o1", { o1: "inherit" });
  expect(html()).not.toContain("Replaces this device");
});

it("keeps Follow and Off locked, says so, and leaves the main power to the sidebar", () => {
  const f = follower(1);
  setup([f], "o1", { o1: "inherit" });
  const h = html();
  expect(h).toContain("This device plays the main EQ.");
  expect(h).toContain("Presets, Compare and the EQ power switch control Main.");
  expect(h).not.toContain("Parametric EQ on");
});

it("marks a lost device in the strip and in the picker", () => {
  const f = follower(1);
  setup([f], "o1", { o1: "own" });
  fixture.state.status!.outputs.followers[0].state = "lost";
  const h = html();
  expect(h).toContain("hw:CARD=USB1,DEV=0 (lost)");
  expect(h).toMatch(/eq-target-state bad[^>]*>Lost</);
});

it("marks a parked target", () => {
  const list = [1, 2, 3, 4].map((n) => follower(n));
  setup(list, "o4", { o4: "own" });
  expect(html()).toMatch(/eq-target-state idle[^>]*>Parked</);
});

it("a removed target stays named, locked and reachable from Edit Main and Device", () => {
  const f = follower(1);
  setup([f], "o9");
  const h = html();
  expect(h).toContain('aria-label="EQ target: Removed device"');
  expect(h).toContain("no longer in the list. Its edits are off.");
  expect(h).toMatch(/<option value="o9" disabled=""[^>]*>Removed device<\/option>/);
  expect(h).toContain("Use Edit Main to go on.");
  expect([...buttons().keys()]).toEqual(["Edit Main", "Device"]);
});

it("after a rename the engine's last name is kept until the list catches up", () => {
  const f = follower(1);
  setup([], "o1");
  fixture.state.outputEq = { revision: "r2", followers: [entry(f, "own")] };
  expect(html()).toContain(`aria-label="EQ target: ${f.device}"`);
});

it("an older engine keeps a device target locked with the update note", () => {
  const f = follower(1);
  setup([f], "o1", { o1: "own" });
  fixture.state.outputEqCap = false;
  expect(html()).toContain("Update the engine to use it.");
});

it("a long name stays whole in the picker's title", () => {
  const long = "hw:CARD=" + "VeryLongUsbDacName".repeat(8) + ",DEV=0";
  const f = follower(1, long);
  setup([f], "o1", { o1: "own" });
  expect(html()).toContain(`title="${long}"`);
});
