// Phone control in the desktop app: the web gateway lets a phone or another
// computer on the network control the engine. The app process
// (src-tauri/src/app/phone.rs) talks to the gateway's local socket for live
// things (status, pairing, devices) and runs the installed
// `avdsp web check | fix <step> | off --json` for everything that changes
// the computer. The browser mock has a fake of it (mock/phone.ts).

import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import type { Pairing, PairingInvite, PairedDevice } from "./pairing";
import { toError } from "./transport";

/** The gateway's `status`. `api` is missing on a gateway older than the app. */
export interface GatewayStatus {
  version: string;
  port: number;
  hostname: string;
  addresses: string[];
  devices: number;
  engine: "up" | "down";
  api?: number;
}

export type PhoneStatus =
  /** The AppImage ships without the gateway; a development build may lack it. */
  | { available: false; why: "appimage" | "missing" }
  /** `gateway` null: not running (off), or not answering (`error`). */
  | { available: true; gateway: GatewayStatus | null; older: boolean; error: string | null };

/** One step of `avdsp web check --json` (and of the `fix` and `off` reports). */
export interface CheckStep {
  id: string;
  state: "ok" | "note" | "skip" | "fail";
  text: string;
  /** Commands or steps that fix it by hand. */
  fix: string[];
  /** `avdsp web fix <id>` does it. */
  can_fix: boolean;
  /** Present when the step needs a look: what to do, in the CLI's words. */
  todo?: string;
  /** "headless": only matters for a computer without a screen. */
  scope?: "needed" | "headless";
}

export interface CheckReport {
  api?: number;
  platform: string;
  ready: boolean;
  port: number;
  gateway: "running" | "stopped" | "missing" | "unknown";
  steps: CheckStep[];
}

/** What the watch on the gateway reports. */
export type PhoneEvent = "up" | "down" | "devices" | "older";

/** A ceiling for Turn on: dB, or "none" to remove one. */
export type CeilingArg = number | "none";

export interface PhoneControl {
  status(): Promise<PhoneStatus>;
  check(): Promise<CheckReport>;
  /** `fix on` is Turn on; `fix restart` restarts an older gateway. */
  fix(step: string, ceiling?: CeilingArg | null): Promise<CheckReport>;
  off(closeFirewall: boolean): Promise<CheckReport>;
  pairing: Pairing;
  /** The watch's events. Returns a stop function. */
  onEvent(fn: (e: PhoneEvent) => void): () => void;
  /** Start the watch for this window (the app stops it when the window closes to the tray). */
  startWatch(): void;
  /** The tray's "Pair a phone…": the event, and the request left for a page made just now. */
  onOpenRequest(fn: () => void): () => void;
  takeOpenRequest(): Promise<boolean>;
}

/** The gateway's `pair` reply. */
export interface GatewayInvite {
  code: string;
  expires_in_s: number;
  urls: string[];
  qr_svgs?: (string | null)[];
}

export function inviteFromGateway(v: GatewayInvite): PairingInvite {
  const urls = v.urls.length ? v.urls : [];
  return {
    code: v.code,
    expires_in_s: v.expires_in_s,
    links: urls.map((url, i) => ({ url, qr_svg: v.qr_svgs?.[i] ?? null })),
  };
}

async function call<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
  try {
    return await invoke<T>(cmd, args);
  } catch (e) {
    throw toError(e);
  }
}

function on<P>(name: string, fn: (p: P) => void): () => void {
  let live = true;
  let off: (() => void) | null = null;
  void listen<P>(name, (e) => {
    if (live) fn(e.payload);
  }).then((u) => (live ? (off = u) : u()));
  return () => {
    live = false;
    off?.();
  };
}

/** The desktop app's phone control (Tauri commands `phone_*`). */
export class TauriPhone implements PhoneControl {
  status(): Promise<PhoneStatus> {
    return call<PhoneStatus>("phone_status");
  }

  check(): Promise<CheckReport> {
    return call<CheckReport>("phone_check");
  }

  fix(step: string, ceiling?: CeilingArg | null): Promise<CheckReport> {
    return call<CheckReport>("phone_fix", { step, ceiling: ceiling ?? null });
  }

  off(closeFirewall: boolean): Promise<CheckReport> {
    return call<CheckReport>("phone_off", { closeFirewall });
  }

  onEvent(fn: (e: PhoneEvent) => void): () => void {
    return on<{ kind: PhoneEvent }>("phone-control", (p) => fn(p.kind));
  }

  startWatch(): void {
    void invoke("phone_watch", { on: true }).catch(() => undefined);
  }

  onOpenRequest(fn: () => void): () => void {
    return on<null>("phone-open", () => fn());
  }

  takeOpenRequest(): Promise<boolean> {
    return invoke<boolean>("phone_take_open").catch(() => false);
  }

  readonly pairing: Pairing = {
    devices: () => call<PairedDevice[]>("phone_devices"),
    rename: async (id, name) => {
      await call("phone_rename", { id, name });
    },
    unpair: async (id) => {
      await call("phone_unpair", { id });
    },
    unpairAll: async () => {
      await call("phone_unpair", { id: "all" });
    },
    invite: async () => inviteFromGateway(await call<GatewayInvite>("phone_pair")),
    cancelInvite: async (code) => {
      await call("phone_pair_cancel", { code });
    },
    onDevicesChanged: (fn) => this.onEvent((e) => (e === "devices" || e === "up") && fn()),
  };
}
