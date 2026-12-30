// A fake of the desktop app's phone control for the browser mock. Off by
// default: `?phone=<state>` switches it on and picks where it starts.
//
//   off        the gateway is installed but off
//   empty      on, nothing paired (the invite opens by itself)
//   devices    on, two devices paired
//   todo       on, with steps left to do (the firewall, one to copy, one for a computer without a screen)
//   older      a gateway older than the app is running
//   appimage   not available: the AppImage
//   missing    not available: no gateway in this install
//
// `?platform=windows` gives the Windows steps. `window.avdspPhone` pairs a
// device by hand: `avdspPhone.simulatePair("Phone")`.

import type { PairedDevice, Pairing, PairingInvite } from "../pairing";
import type { CeilingArg, CheckReport, CheckStep, GatewayStatus, PhoneControl, PhoneEvent, PhoneStatus } from "../phone";
import { DaemonError, ErrorCode } from "../transport";

export const MOCK_PHONE_STATES = ["off", "empty", "devices", "todo", "older", "appimage", "missing"] as const;
export type MockPhoneState = (typeof MOCK_PHONE_STATES)[number];

const PORT = 7380;
const NOW = () => Math.floor(Date.now() / 1000);

/** A QR-like picture for the mock (not a real code): finder squares and a fixed pattern, with the quiet zone. */
export function fakeQrSvg(seed: string): string {
  const n = 25;
  const dim = n + 8;
  let h = 0;
  for (const c of seed) h = (h * 31 + c.charCodeAt(0)) >>> 0;
  const cells: string[] = [];
  const finder = (x: number, y: number) => {
    const dx = x < 7 ? x : x >= n - 7 ? x - (n - 7) : -1;
    const dy = y < 7 ? y : y >= n - 7 ? y - (n - 7) : -1;
    if (dx < 0 || dy < 0 || (x >= n - 7 && y >= n - 7)) return null;
    const ring = Math.min(dx, dy, 6 - dx, 6 - dy);
    return ring !== 1;
  };
  for (let y = 0; y < n; y++) {
    for (let x = 0; x < n; x++) {
      const f = finder(x, y);
      h = (h * 1103515245 + 12345) >>> 0;
      const on = f ?? (x === 7 || y === 7 || x === n - 8 || y === n - 8 ? false : (h >>> 16) % 2 === 0);
      if (on) cells.push(`M${x + 4} ${y + 4}h1v1h-1z`);
    }
  }
  return `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 ${dim} ${dim}" shape-rendering="crispEdges"><rect width="${dim}" height="${dim}" fill="#fff"/><path d="${cells.join("")}" fill="#000"/></svg>`;
}

export class MockPhone implements PhoneControl {
  private gateway: boolean;
  private older: boolean;
  private available: PhoneStatus | null = null;
  private firewallOpen: boolean;
  private soundOk: boolean;
  private lingerOk: boolean;
  private ceiling: number | null = null;
  private devices: PairedDevice[] = [];
  private codes = new Set<string>();
  private seq = 0;
  private listeners = new Set<(e: PhoneEvent) => void>();
  private openListeners = new Set<() => void>();
  private openRequested = false;
  readonly cancelled: string[] = [];

  constructor(
    state: MockPhoneState = "off",
    private platform: "linux" | "windows" = "linux",
    /** How long `avdsp` takes (ms). */
    private delay = 400,
  ) {
    this.gateway = !["off", "appimage", "missing"].includes(state);
    this.older = state === "older";
    this.firewallOpen = state !== "off" && state !== "todo";
    this.soundOk = state !== "todo";
    this.lingerOk = state !== "todo";
    if (state === "appimage" || state === "missing") this.available = { available: false, why: state };
    if (state === "devices" || state === "older") {
      const t = NOW();
      this.devices = [
        { id: "d1", name: "Phone", created: t - 86400 * 3, last_seen: t, online: true },
        { id: "d2", name: "Kitchen laptop", created: t - 86400 * 9, last_seen: t - 3 * 3600, online: false },
      ];
    }
  }

  private emit(e: PhoneEvent) {
    for (const fn of this.listeners) fn(e);
  }

  private wait() {
    return new Promise((r) => setTimeout(r, this.delay));
  }

  private statusNow(): GatewayStatus {
    const s: GatewayStatus = { version: "0.14.0", port: PORT, hostname: "audivane", addresses: ["192.168.1.20", "audivane.local"], devices: this.devices.length, engine: "up" };
    if (!this.older) s.api = 1;
    return s;
  }

  async status(): Promise<PhoneStatus> {
    if (this.available) return this.available;
    return { available: true, gateway: this.gateway ? this.statusNow() : null, older: this.gateway && this.older, error: null };
  }

  private steps(): CheckStep[] {
    const win = this.platform === "windows";
    const s: CheckStep[] = [];
    const step = (id: string, ok: boolean, text: string, extra: Partial<CheckStep> = {}): CheckStep => ({ id, state: ok ? "ok" : "fail", text, fix: [], can_fix: false, scope: "needed", ...extra });
    s.push(win ? step("autostart", this.gateway, this.gateway ? "The gateway starts when you sign in." : "The gateway does not start when you sign in.") : step("units", this.gateway, this.gateway ? "The gateway's user service is installed and enabled." : "The gateway's user service is not enabled."));
    if (!this.soundOk && !win)
      s.push(
        step("sound", false, "Your account cannot use the sound card directly.", {
          todo: "Add your account to the audio group, then log out and back in",
          fix: ["sudo usermod -aG audio $USER"],
        }),
      );
    s.push(
      this.firewallOpen
        ? step("firewall", true, `Port ${PORT} is open in the firewall.`)
        : step("firewall", false, `Port ${PORT} is closed in the firewall, so phones cannot reach this computer.`, {
            todo: `Open port ${PORT} in the firewall`,
            fix: win ? [`netsh advfirewall firewall add rule name="Audivane DSP web gateway" dir=in action=allow protocol=TCP localport=${PORT}`] : [`sudo firewall-cmd --permanent --add-port=${PORT}/tcp`, "sudo firewall-cmd --reload"],
            can_fix: true,
          }),
    );
    const headless = win ? "signin" : "linger";
    s.push(
      this.lingerOk
        ? step(headless, true, win ? "Automatic sign-in is not needed on this computer." : "Lingering is not needed on this computer.", { state: "skip", scope: "headless" })
        : {
            id: headless,
            state: "note",
            text: win ? "Windows signs nobody in after a restart, so the gateway waits for a sign-in." : "Nobody is logged in after a restart, so the gateway waits for a login.",
            todo: win ? "Sign in automatically after a restart, for a computer without a screen" : "Let the gateway run without a login, for a computer without a screen",
            fix: win ? ["netplwiz"] : ["loginctl enable-linger $USER"],
            can_fix: !win,
            scope: "headless",
          },
    );
    s.push(step("gateway", this.gateway, this.gateway ? `The web gateway answers on port ${PORT}.` : "The web gateway is not running."));
    s.push(step("ceiling", true, this.ceiling === null ? "Volume ceiling: none." : `Volume ceiling: ${this.ceiling} dB.`, { state: this.ceiling === null ? "note" : "ok" }));
    return s;
  }

  private report(steps = this.steps()): CheckReport {
    return { api: 1, platform: this.platform, ready: !steps.some((s) => s.state === "fail"), port: PORT, gateway: this.gateway ? "running" : "stopped", steps };
  }

  async check(): Promise<CheckReport> {
    if (this.available) throw new DaemonError(2, "Phone control is not available here.");
    await this.wait();
    return this.report();
  }

  async fix(step: string, ceiling?: CeilingArg | null): Promise<CheckReport> {
    await this.wait();
    const done: CheckStep[] = [];
    const ok = (id: string, text: string): CheckStep => ({ id, state: "ok", text, fix: [], can_fix: false, scope: "needed" });
    if (step === "on") {
      if (!this.gateway) {
        this.gateway = true;
        done.push(ok(this.platform === "windows" ? "autostart" : "units", "Turned on the web gateway and set it to start at login."));
      }
      if (!this.firewallOpen) {
        this.firewallOpen = true;
        done.push(ok("firewall", `Opened port ${PORT} in the firewall.`));
      }
      done.push(ok("gateway", `The web gateway answers on port ${PORT}.`));
    } else if (step === "restart") {
      this.older = false;
      done.push(ok("restart", "Restarted the web gateway."));
    } else if (step === "firewall") {
      this.firewallOpen = true;
      done.push(ok("firewall", `Opened port ${PORT} in the firewall.`));
    } else if (step === "linger") {
      this.lingerOk = true;
      done.push(ok("linger", "The gateway now runs without a login."));
    } else {
      return this.report([{ id: step, state: "fail", text: `The app cannot run the ${step} step.`, fix: [], can_fix: false }]);
    }
    if (typeof ceiling === "number") {
      this.ceiling = ceiling;
      done.push(ok("ceiling", `Volume ceiling set to ${ceiling} dB.`));
    } else if (ceiling === "none") {
      this.ceiling = null;
      done.push(ok("ceiling", "Removed the volume ceiling."));
    }
    this.emit("up");
    return this.report(done);
  }

  async off(closeFirewall: boolean): Promise<CheckReport> {
    await this.wait();
    this.gateway = false;
    const done: CheckStep[] = [{ id: "gateway", state: "ok", text: "The web gateway is stopped and no longer starts at login. Paired devices are kept.", fix: [], can_fix: false }];
    if (closeFirewall && this.firewallOpen) {
      this.firewallOpen = false;
      done.push({ id: "firewall", state: "ok", text: `Closed port ${PORT} in the firewall.`, fix: [], can_fix: false });
    }
    this.emit("down");
    return this.report(done);
  }

  private live() {
    if (!this.gateway) throw new DaemonError(ErrorCode.DISCONNECTED, "Phone control is off (the web gateway is not running).");
  }

  readonly pairing: Pairing = {
    devices: async () => {
      this.live();
      return this.devices.map((d) => ({ ...d }));
    },
    rename: async (id, name) => {
      this.live();
      if (this.older) throw new DaemonError(ErrorCode.INVALID_REQUEST, "unknown method `rename`");
      const d = this.devices.find((x) => x.id === id);
      if (!d) throw new DaemonError(ErrorCode.INVALID_PARAMS, "That device is not paired.");
      d.name = name;
      this.emit("devices");
    },
    unpair: async (id) => {
      this.live();
      this.devices = this.devices.filter((d) => d.id !== id);
      this.emit("devices");
    },
    unpairAll: async () => {
      this.live();
      this.devices = [];
      this.emit("devices");
    },
    invite: async (): Promise<PairingInvite> => {
      this.live();
      const code = String(482913 + this.seq++ * 7919).slice(-6);
      this.codes.add(code);
      const urls = [`http://192.168.1.20:${PORT}/p/${code}`, `http://audivane.local:${PORT}/p/${code}`];
      return { code, expires_in_s: 600, links: urls.map((url) => ({ url, qr_svg: fakeQrSvg(url) })) };
    },
    cancelInvite: async (code) => {
      this.codes.delete(code);
      this.cancelled.push(code);
    },
    onDevicesChanged: (fn) => this.onEvent((e) => (e === "devices" || e === "up") && fn()),
  };

  /** Pair a device as if a phone had used a code. */
  simulatePair(name = "Phone"): void {
    const t = NOW();
    this.devices.push({ id: `d${100 + this.seq++}`, name, created: t, last_seen: t, online: true });
    this.emit("devices");
  }

  onEvent(fn: (e: PhoneEvent) => void): () => void {
    this.listeners.add(fn);
    return () => this.listeners.delete(fn);
  }

  startWatch(): void {}

  onOpenRequest(fn: () => void): () => void {
    this.openListeners.add(fn);
    return () => this.openListeners.delete(fn);
  }

  /** The tray's "Pair a phone…", for the mock. */
  requestOpen(): void {
    this.openRequested = true;
    for (const fn of this.openListeners) fn();
  }

  async takeOpenRequest(): Promise<boolean> {
    const r = this.openRequested;
    this.openRequested = false;
    return r;
  }
}
