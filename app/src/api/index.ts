import { MockDaemon, MockTransport } from "./mock/mock";
import { MOCK_PHONE_STATES, MockPhone, type MockPhoneState } from "./mock/phone";
import { STEMS_ENABLED } from "../lib/features";
import { platform } from "../lib/platform";
import { isTauri, TauriTransport } from "./tauri";
import type { Transport } from "./transport";
import { EngineTransport } from "./engine/transport";
import { isWebGateway, WebTransport, type WebOptions } from "./web";

/** Real daemon inside Tauri; the web gateway in a page it served (`web`
 *  carries what the gateway's page needs); the in-page wasm engine when
 *  asked for (`?engine` / `?engine=1` / `?engine=real` or
 *  VITE_DSP_ENGINE=1); otherwise the in-memory mock, as in the plain Vite
 *  build and the public demo. */
export function createTransport(web?: WebOptions): Transport {
  if (isTauri()) return new TauriTransport();
  if (web && isWebGateway()) return new WebTransport(web);
  const q = new URLSearchParams(typeof location !== "undefined" ? location.search : "");
  const engineFlag = import.meta.env.VITE_DSP_ENGINE === "1";
  const engineParam = q.has("engine") && q.get("engine") !== "down";
  if (!web && (engineFlag || engineParam)) return new EngineTransport();
  // `?slow_build=<s>`: each set_upsampler designs for that long;
  // `&build_timeout=<s>`: the app stops waiting for it after that long.
  const seconds = (k: string) => (q.has(k) ? Math.max(0, Number(q.get(k)) || 0) * 1000 : undefined);
  const mock = new MockTransport(
    new MockDaemon({
      running: q.get("engine") !== "down",
      apps: q.has("apps"),
      split: q.has("split"),
      overlays: q.get("overlays") === "none" ? "none" : q.get("overlays") === "demo",
      device: q.get("device") ?? undefined,
      engineVersion: q.get("engine_version") ?? undefined,
      playRate: q.has("playing") ? Number(q.get("playing")) || undefined : undefined,
      legacyStreamVolume: q.has("legacy_streams"),
      followers: q.get("followers")?.split(",").filter(Boolean),
      legacyFollowers: q.has("legacy_followers"),
      // The demo opens with stems on and a mix (hidden builds open without);
      // `?stems=off` opens without.
      stemsDemo: STEMS_ENABLED && q.get("stems") !== "off",
    }),
    { build: seconds("slow_build"), buildTimeout: seconds("build_timeout") },
  );
  // `?phone=<state>`: the fake phone control (mock/phone.ts). Off by default.
  if (q.has("phone")) {
    const s = q.get("phone") as MockPhoneState;
    const phone = new MockPhone(MOCK_PHONE_STATES.includes(s) ? s : "off", platform() === "windows" ? "windows" : "linux");
    mock.phoneControl = phone;
    const exposeHooks = import.meta.env.VITE_DSP_DEMO_MUSIC !== "1" || import.meta.env.DEV || import.meta.env.VITE_DSP_TEST_HOOKS === "1";
    if (typeof window !== "undefined" && exposeHooks) (window as unknown as { avdspPhone: MockPhone }).avdspPhone = phone;
  }
  return mock;
}
