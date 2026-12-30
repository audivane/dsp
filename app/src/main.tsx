import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import { App } from "./App";
import { createTransport } from "./api";
import type { Transport } from "./api/transport";
import { isWebGateway } from "./api/web";
import { pageBuild } from "./api/webHttp";
import { setPlatformOverride } from "./lib/platform";
import type { AppStore } from "./store/store";
import { forgetPairingPath, GatewayUnreachable, webGate } from "./views/web/boot";
import { PairPage } from "./views/web/PairPage";
import { WebOverlays } from "./views/web/WebOverlays";
import { initShell } from "./store/shell";
import { currentMainView } from "./store/mainView";
import { initStore } from "./store/store";
import { initTheme } from "./theme";
import { startPhoneNotices } from "./lib/phone/notices";
import { requestPhoneSection } from "./lib/phone/openRequest";
import { TrayPopup } from "./views/TrayPopup";
import { Osd } from "./views/Osd";
import "./styles/fonts.css";
import "./styles/tokens.css";
import "./styles/base.css";
import "./styles/topbar.css";
import "./styles/sidebar.css";
import "./styles/eq.css";
import "./styles/device-rates.css";
import "./styles/upsampling-preview.css";
import "./styles/view-panels.css";
import "./styles/ab.css";
import "./styles/upsampling-response.css";
import "./styles/statusbar.css";
import "./styles/upsampling.css";
import "./styles/stages.css";
import "./styles/stems.css";
import "./styles/popup.css";
import "./styles/routing.css";
import "./styles/device-followers.css";
import "./styles/harmonics-analysis.css";
import "./styles/harmonics-signal-path.css";
import "./styles/device.css";
import "./styles/surfaces.css";
import "./styles/music.css";
import "./styles/player.css";
import { installSelectMenus } from "./lib/selectMenu/index.js";
import "./lib/selectMenu/menu.css";

/**
 * Browser mock runs expose the store, the shell and the mock daemon on
 * `window` for the scripted captures and poking around. Not in the demo build: the store
 * holds a blind run's secret and the daemon its hidden side, so a run's
 * commitment would mean nothing. `VITE_DSP_TEST_HOOKS=1` (never set for the
 * website) or the dev server bring them back.
 */
const exposeHooks = import.meta.env.VITE_DSP_DEMO_MUSIC !== "1" || import.meta.env.DEV || import.meta.env.VITE_DSP_TEST_HOOKS === "1";

initTheme();
installSelectMenus();
const root = createRoot(document.getElementById("root")!);

if (isWebGateway()) void startWeb();
else startApp(createTransport());

/** Served by the web gateway: pair first if needed, then the app over its socket. */
async function startWeb() {
  const gate = await webGate(location.pathname);
  // Paired: back to the start page, so a reload does not try the code again.
  const paired = () => location.replace("/");
  if (gate.kind === "unreachable") {
    root.render(<GatewayUnreachable />);
    return;
  }
  if (gate.kind === "pair") {
    root.render(<PairPage linkCode={gate.linkCode} onPaired={paired} />);
    return;
  }
  forgetPairingPath();
  if (gate.session.platform === "linux" || gate.session.platform === "windows") setPlatformOverride(gate.session.platform);
  let app: AppStore | null = null;
  const transport = createTransport({
    // The page's own build, not the session's: the gateway may have changed since this page was served.
    build: pageBuild(),
    onUnpaired: () => root.render(<PairPage reason="This device is no longer paired with the box." onPaired={paired} />),
    onNotice: (text, tone) => app?.toast(text, tone),
  });
  app = startApp(transport);
}

function startApp(transport: Transport): AppStore | null {
  // One frontend, three windows (see src-tauri/src/app.rs): the app, the
  // tray's volume popup and the on-screen display. The web has the first only.
  const label = transport.windowLabel();
  document.documentElement.dataset.window = label;

  if (label === "osd") {
    if (transport.kind === "mock" && exposeHooks) {
      (window as unknown as { avdspShell: unknown }).avdspShell = transport;
    }
    root.render(
      <StrictMode>
        <Osd transport={transport} />
      </StrictMode>,
    );
    return null;
  }
  if (label === "popup") {
    const store = initStore(transport, { secondary: true });
    if (store.getState().transport === "mock" && exposeHooks) {
      const w = window as unknown as { avdsp: unknown; avdspShell: unknown };
      w.avdsp = store;
      w.avdspShell = transport;
    }
    store.connect();
    root.render(
      <StrictMode>
        <TrayPopup transport={transport} />
      </StrictMode>,
    );
    return store;
  }
  const store = initStore(transport);
  initShell(transport);
  // Browser/mock runs expose the store (and the shell) for the scripted captures and poking around.
  if ((store.getState().transport === "mock" || store.getState().transport === "engine") && exposeHooks) {
    const w = window as unknown as { avdsp: unknown; avdspShell: unknown };
    w.avdsp = store;
    w.avdspShell = transport;
  }
  // Closing to the tray destroys this page: hand over where it is first
  // (the debounced scroll save may not have gone out yet).
  transport.onShell((e) => {
    if (e.kind === "main-closing") transport.mainCloseReady(currentMainView());
    if (e.kind === "update-pending") store.markUpdatePending(e.state);
  });
  // Phone control (the desktop app): the watch on the gateway, the notice
  // when a device pairs, and the tray's "Pair a phone…".
  const phone = transport.phoneControl;
  if (phone) {
    startPhoneNotices(phone, (text) => store.toast(text));
    const open = () => {
      store.setView("device");
      requestPhoneSection();
    };
    const take = () => void phone.takeOpenRequest().then((asked) => asked && open());
    phone.onOpenRequest(take);
    take();
  }
  // Volume keys and the tray wheel: in the app, the app process is their
  // one writer (src-tauri/src/volume_step.rs) and this window only shows
  // the result. The browser mock has no app process, so there the store
  // stands in for it with the same rules (`volumeKey`). A web page gets no
  // volume keys.
  if (transport.kind === "mock") {
    transport.onShell((e) => {
      if (e.kind !== "volume-key") return;
      const shown = store.volumeKey(e.action, e.step_db);
      if (shown) transport.osdShow(shown, e.source);
    });
  }
  root.render(
    <StrictMode>
      <App />
      {transport.kind === "web" && <WebOverlays />}
    </StrictMode>,
  );
  return store;
}
