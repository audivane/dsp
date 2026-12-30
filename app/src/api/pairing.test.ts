import { beforeEach, describe, expect, it, vi } from "vitest";

const invoked: { cmd: string; args?: Record<string, unknown> }[] = [];
const replies: Record<string, unknown> = {};
vi.mock("@tauri-apps/api/core", () => ({
  invoke: async (cmd: string, args?: Record<string, unknown>) => {
    invoked.push({ cmd, args });
    const r = replies[cmd];
    if (r instanceof Error) throw { code: -32600, message: r.message };
    return r;
  },
}));
const listeners: Record<string, (e: { payload: unknown }) => void> = {};
vi.mock("@tauri-apps/api/event", () => ({
  listen: async (name: string, fn: (e: { payload: unknown }) => void) => {
    listeners[name] = fn;
    return () => delete listeners[name];
  },
}));

import { webPairing } from "./pairing";
import { inviteFromGateway, TauriPhone } from "./phone";
import type { WebTransport } from "./web";
import { MockPhone } from "./mock/phone";
import { isUnknownMethod } from "./transport";
import { newDevices, pairedNotice, startPhoneNotices } from "../lib/phone/notices";

beforeEach(() => {
  invoked.length = 0;
  for (const k of Object.keys(replies)) delete replies[k];
});

describe("the browser's pairing", () => {
  it("maps onto the gateway's own calls, unchanged", async () => {
    const calls: unknown[][] = [];
    let changed: (() => void) | null = null;
    const t = {
      devicesList: async () => [{ id: "a", name: "Phone", created: 1, last_seen: 2, current: true, online: true }],
      deviceRename: async (...a: unknown[]) => void calls.push(["rename", ...a]),
      deviceRevoke: async (...a: unknown[]) => void calls.push(["revoke", ...a]),
      pairNew: async () => ({ code: "123456", expires_in_s: 600, url: "http://192.168.1.20:7380/p/123456", qr_svg: "<svg/>" }),
      pairCancel: async (...a: unknown[]) => void calls.push(["cancel", ...a]),
      onDevicesChanged: (fn: () => void) => {
        changed = fn;
        return () => (changed = null);
      },
    } as unknown as WebTransport;
    const p = webPairing(t);
    expect(p.unpairAll).toBeUndefined();
    expect((await p.devices())[0].current).toBe(true);
    expect(await p.invite()).toEqual({ code: "123456", expires_in_s: 600, links: [{ url: "http://192.168.1.20:7380/p/123456", qr_svg: "<svg/>" }] });
    await p.rename("a", "Kitchen");
    await p.unpair("a");
    await p.cancelInvite("123456");
    expect(calls).toEqual([["rename", "a", "Kitchen"], ["revoke", "a"], ["cancel", "123456"]]);
    let n = 0;
    const off = p.onDevicesChanged(() => n++);
    changed!();
    off();
    expect(n).toBe(1);
    expect(changed).toBeNull();
  });
});

describe("the desktop app's pairing", () => {
  it("runs the phone commands", async () => {
    const pc = new TauriPhone();
    replies.phone_devices = [{ id: "a", name: "Phone", created: 1, last_seen: 0, online: false }];
    replies.phone_pair = { code: "654321", expires_in_s: 600, urls: ["http://192.168.1.20:7380/p/654321", "http://box.local:7380/p/654321"], qr_text: "", qr_svgs: ["<svg/>", null] };
    expect(await pc.pairing.devices()).toHaveLength(1);
    const inv = await pc.pairing.invite();
    expect(inv.links).toEqual([
      { url: "http://192.168.1.20:7380/p/654321", qr_svg: "<svg/>" },
      { url: "http://box.local:7380/p/654321", qr_svg: null },
    ]);
    await pc.pairing.rename("a", "Kitchen");
    await pc.pairing.unpair("a");
    await pc.pairing.unpairAll!();
    await pc.pairing.cancelInvite("654321");
    await pc.fix("on", -10);
    await pc.fix("restart");
    await pc.off(true);
    expect(invoked).toEqual([
      { cmd: "phone_devices", args: undefined },
      { cmd: "phone_pair", args: undefined },
      { cmd: "phone_rename", args: { id: "a", name: "Kitchen" } },
      { cmd: "phone_unpair", args: { id: "a" } },
      { cmd: "phone_unpair", args: { id: "all" } },
      { cmd: "phone_pair_cancel", args: { code: "654321" } },
      { cmd: "phone_fix", args: { step: "on", ceiling: -10 } },
      { cmd: "phone_fix", args: { step: "restart", ceiling: null } },
      { cmd: "phone_off", args: { closeFirewall: true } },
    ]);
  });

  it("turns an older gateway's error into an unknown method", async () => {
    replies.phone_rename = new Error("unknown method `rename`");
    const e = await new TauriPhone().pairing.rename("a", "b").catch((x) => x);
    expect(isUnknownMethod(e)).toBe(true);
  });

  it("reloads the list on the watch's devices and up events", async () => {
    const pc = new TauriPhone();
    let n = 0;
    const off = pc.pairing.onDevicesChanged(() => n++);
    await Promise.resolve();
    for (const kind of ["devices", "up", "down", "older"]) listeners["phone-control"]({ payload: { kind } });
    expect(n).toBe(2);
    off();
  });

  it("reads a gateway invite with or without QR images", () => {
    expect(inviteFromGateway({ code: "1", expires_in_s: 60, urls: ["u"] }).links).toEqual([{ url: "u", qr_svg: null }]);
  });
});

describe("pairing notices", () => {
  it("announces only devices new since the first list", async () => {
    expect(newDevices(null, [{ id: "a", name: "A", created: 0, last_seen: 0, online: true }])).toEqual([]);
    const pc = new MockPhone("devices", "linux", 0);
    const said: string[] = [];
    const stop = startPhoneNotices(pc, (t) => said.push(t));
    await new Promise((r) => setTimeout(r, 0));
    expect(said).toEqual([]);
    pc.simulatePair("Kitchen laptop 2");
    await new Promise((r) => setTimeout(r, 0));
    expect(said).toEqual([pairedNotice("Kitchen laptop 2")]);
    expect(said[0]).toBe("Kitchen laptop 2 is now paired with Audivane DSP");
    stop();
  });

  it("the mock's fake turns on and off with its reports", async () => {
    const pc = new MockPhone("off", "linux", 0);
    const s0 = await pc.status();
    expect(s0.available && s0.gateway).toBeNull();
    const before = await pc.check();
    expect(before.steps.find((s) => s.id === "firewall")?.state).toBe("fail");
    const r = await pc.fix("on", -10);
    expect(r.steps.map((s) => s.id)).toEqual(["units", "firewall", "gateway", "ceiling"]);
    const s1 = await pc.status();
    expect(s1.available && s1.gateway?.api).toBe(1);
    await pc.off(true);
    expect((await pc.check()).steps.find((s) => s.id === "firewall")?.state).toBe("fail");
  });
});
