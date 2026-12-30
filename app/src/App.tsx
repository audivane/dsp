import { lazy, Suspense, useEffect, useRef, useState } from "react";
import { StatusBar, StatusRow, StatusSheet } from "./components/StatusBar";
import { Sidebar } from "./components/Sidebar";
import { MediumTopBar, TopBar } from "./components/TopBar";
import { Brand, Close } from "./components/Icons";
import { desktopFiles, offersStems, useMainViewMemory, viewForLayout } from "./store/mainView";
import { store, useApp } from "./store/store";
import { AbView } from "./views/ab/AbView";
import { DesktopFileSession } from "./views/files/FileSession";
import { SpeakerLab } from "./views/effects/SpeakerLab";
import { canEditSpeaker } from "./lib/speaker";
import { ConvolutionView } from "./views/effects/ConvolutionView";
import { DeviceView } from "./views/device/DeviceView";
import { EngineDown } from "./views/EngineDown";
import { EqView } from "./views/eq/EqView";
import { Visualizer } from "./views/visualizer/Visualizer";
import { OutputView } from "./views/device/OutputView";
import { RoutingView } from "./views/device/RoutingView";
import { UpsamplingView } from "./views/upsampling/UpsamplingView";
import { CrossfeedView } from "./views/effects/CrossfeedView";
import { LiveCodecView } from "./views/effects/LiveCodecView";
import { HarmonicsView } from "./views/harmonics/HarmonicsView";
import { LimiterView } from "./views/effects/LimiterView";
import { PitchView } from "./views/effects/PitchView";
import { StemsView } from "./views/effects/StemsView";
import { STEMS_ENABLED } from "./lib/features";
import { versionSkew } from "./lib/versions";
import { assignments, deviceLabel, heldOutputName, heldWas, initialPicks } from "./lib/device/devices";
import type { ChainConfig, UnresolvedDevice } from "./api/types";
import { useAppZoom } from "./store/appZoom";
import { useLayoutClass } from "./lib/layoutClass";
import { CompactTopBar, Remote } from "./views/Remote";
import { HeardLine, MusicEntry, MusicStatusBar } from "./views/music/MusicParts";
import { MusicView } from "./views/music/MusicView";
import { BrowserEngineScreen } from "./views/BrowserEngine";
import { BrowserStemsProvider, BrowserStemsView } from "./views/player/BrowserStems";
import { BrowserSpeakerProvider, BrowserSpeakerView } from "./views/player/BrowserSpeaker";
import { RenderProvider } from "./views/player/Preprocess";
import { PlayerView } from "./views/player/PlayerView";
import { engineSupports, isEngineUi } from "./lib/engineUi";
import { MUSIC_VIEWS } from "./store/slices/music";
import "./styles/narrow.css";

const FileDeck = lazy(() => import("./views/files/FileDeck"));

function Toast() {
  const t = useApp((s) => s.toast);
  if (!t) return null;
  return (
    <div className={"toast " + t.tone} role={t.tone === "error" ? "alert" : "status"}>
      <span>{t.text}</span>
      <button className="icon-btn" aria-label="Dismiss" onClick={() => store().dismissToast()}>
        <Close />
      </button>
    </div>
  );
}

/** After a package upgrade: the app or the engine still runs the old code. */
function UpdateBanner() {
  const app = useApp((s) => s.appVersion);
  const engine = useApp((s) => s.status?.version);
  const dismissed = useApp((s) => s.updateDismissed);
  const restarting = useApp((s) => s.restarting);
  const pending = useApp((s) => s.updatePending);
  const browser = isEngineUi(useApp((s) => s.transport));
  // A page from the web gateway has no app to restart: it reloads.
  const web = useApp((s) => s.transport) === "web";
  // The in-page engine has no app updater or engine service to restart.
  if (browser) return null;
  const finish = web ? "Reload this page to finish." : "Restart the app to finish.";
  const skew = versionSkew(app, engine);
  // The app relaunches itself after an upgrade, once the user leaves this
  // window ("ready"); it asks for a restart only when that failed, or
  // while the versions differ.
  const ready = pending === "ready";
  const key = ready ? "ready" : skew ? skew.engine : pending ? "pending" : null;
  if (!key || dismissed === key) return null;
  const outdatedApp = ready || !skew || skew.kind === "app-outdated";
  return (
    <div className="update-banner" role="status">
      <span className="text">
        {ready
          ? "Audivane DSP was updated. It restarts when you leave this window."
          : !skew
            ? `Audivane DSP was updated. ${finish}`
            : outdatedApp
              ? `Audivane DSP was updated to ${skew.engine}. ${finish}`
              : `The engine is still running ${skew.engine}; this ${web ? "page" : "app"} is ${skew.app}. Restart the engine to finish the update.`}
      </span>
      <button
        className="btn small primary"
        disabled={restarting}
        onClick={() => void (outdatedApp ? store().restartApp() : store().restartEngine())}
      >
        {restarting ? "Restarting…" : ready ? "Restart now" : outdatedApp ? (web ? "Reload" : "Restart") : "Restart engine"}
      </button>
      <button className="icon-btn" aria-label="Dismiss" title="Not now" onClick={() => store().dismissUpdate(key)}>
        <Close />
      </button>
    </div>
  );
}

/**
 * The engine runs but cannot play, e.g. its DAC is unplugged or the card
 * was renumbered after a reboot. Takes the banner slot before the update
 * banner: nothing plays until it is fixed.
 */
function EngineErrorBanner() {
  const state = useApp((s) => s.status?.state);
  const error = useApp((s) => s.status?.error);
  const view = useApp((s) => s.view);
  const held = useApp((s) => s.status?.unresolved_devices);
  const browser = isEngineUi(useApp((s) => s.transport));
  if (held?.length && !browser) return <HeldDevicesBanner held={held} />;
  if (state !== "error" || !error) return <UpdateBanner />;
  return (
    <div className="update-banner bad" role="alert">
      <span className="text">{error}</span>
      {view !== "device" && (
        <button className="btn small primary" onClick={() => store().setView("device")}>
          Choose output
        </button>
      )}
    </div>
  );
}

/**
 * Identical DACs without serial numbers both moved USB ports: the engine
 * cannot tell which is which, so it plays nothing on them until the user
 * says (one pick per held output, sent together so two can swap).
 */
function HeldDevicesBanner({ held }: { held: UnresolvedDevice[] }) {
  const devices = useApp((s) => s.devices);
  const key = held.map((u) => `${u.output}=${u.candidates.join("+")}`).join(";");
  const [picked, setPicked] = useState<{ key: string; picks: string[] }>({ key: "", picks: [] });
  const picks = picked.key === key ? picked.picks : initialPicks(held);
  const request = assignments(held, picks);
  return (
    <div className="update-banner bad held-devices" role="alert">
      <span className="text">
        Two identical DACs changed USB ports: pick which is which. Nothing plays on them until then.
        {held.map((u, i) => (
          <span key={u.output} className="held-row">
            <span>
              {heldOutputName(u, devices)} (was on {heldWas(u)}) is
            </span>
            <select
              aria-label={`Device for ${heldOutputName(u, devices)}`}
              value={picks[i]}
              onChange={(e) => setPicked({ key, picks: picks.map((p, j) => (j === i ? e.target.value : p)) })}
            >
              {u.candidates.map((c) => (
                <option key={c} value={c}>
                  {devices.some((d) => d.id === c) ? deviceLabel(devices.find((d) => d.id === c)!, devices) : c}
                </option>
              ))}
            </select>
          </span>
        ))}
      </span>
      <button
        className="btn small primary"
        disabled={typeof request === "string"}
        title={typeof request === "string" ? request : "Play each output on the DAC picked for it"}
        onClick={() => typeof request !== "string" && void store().assignDevices(request)}
      >
        Confirm
      </button>
    </div>
  );
}

function isTyping(el: EventTarget | null) {
  const t = el as HTMLElement | null;
  if (!t) return false;
  const tag = t.tagName?.toLowerCase();
  // The fine sliders are divs with role="slider": while one has focus, arrows
  // and typing are its own, not the app's A/B and Delete shortcuts.
  return tag === "input" || tag === "select" || tag === "textarea" || t.isContentEditable || t.getAttribute("role") === "slider";
}

function useShortcuts() {
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      const st = store();
      if (st.getState().conn !== "up" || isTyping(e.target) || document.querySelector("[data-file-active]")) return;
      const k = e.key.toLowerCase();
      // Your music has no undoable edits (every editor is hidden).
      if (st.getState().music && (e.ctrlKey || e.metaKey) && (k === "z" || k === "y")) return;
      if ((e.ctrlKey || e.metaKey) && k === "z") {
        e.preventDefault();
        if (e.shiftKey) st.redo();
        else st.undo();
        return;
      }
      if ((e.ctrlKey || e.metaKey) && k === "y") {
        e.preventDefault();
        st.redo();
        return;
      }
      if (e.ctrlKey || e.metaKey || e.altKey) return;
      const run = st.getState().blindRun;
      if (run?.phase === "running") {
        // A blind run owns the keys: play A, B, X (or 1, 2), answer with F and J.
        const abx = run.plan.mode === "abx";
        if (abx ? k === "a" || k === "b" || k === "x" : k === "1" || k === "2") {
          e.preventDefault();
          void st.blindPlay(k as "a" | "b" | "x" | "1" | "2");
        } else if (k === "f" || k === "j") {
          e.preventDefault();
          st.blindAnswer(abx ? (k === "f" ? "A" : "B") : k === "f" ? "1" : "2");
        }
        return;
      }
      if (k === "a" || k === "b") {
        if (st.getState().config?.ab) void st.abSelect(k);
      } else if (e.key === "`") {
        if (st.getState().config?.ab) {
          e.preventDefault();
          void st.abFlip();
        }
      } else if ((k === "delete" || k === "backspace") && st.getState().view === "eq") {
        const i = st.getState().selectedBand;
        if (st.eqEditable() && st.editedSet().bands[i]) {
          e.preventDefault();
          st.deleteBand(i);
        }
      }
    };
    document.addEventListener("keydown", onKey);
    return () => document.removeEventListener("keydown", onKey);
  }, []);
}

/** A DAC plugged in or out while the window was in the background: read the device list again when it comes back. */
function useDevicesOnFocus() {
  useEffect(() => {
    const onFocus = () => {
      const st = store();
      const s = st.getState();
      if (s.conn === "up" && s.caps.devices) void st.refreshDevices();
    };
    window.addEventListener("focus", onFocus);
    return () => window.removeEventListener("focus", onFocus);
  }, []);
}

function MainView() {
  const view = useApp((s) => s.view);
  const music = useApp((s) => s.music);
  const transport = useApp((s) => s.transport);
  const browser = isEngineUi(transport);
  // Your music hides every other page: only its own and A/B compare show.
  if (music && (view === "music" || music.refused || !MUSIC_VIEWS.includes(view))) return <MusicView />;
  switch (view) {
    case "speaker":
      if (transport === "engine") return <BrowserSpeakerView />;
      return canEditSpeaker(transport) ? <SpeakerLab /> : <EqView />;
    case "conv":
      return <ConvolutionView />;
    case "ups":
      return <UpsamplingView />;
    case "out":
      return <OutputView />;
    case "visualizer":
      return <Visualizer />;
    case "routing":
      return engineSupports(transport, "route") ? <RoutingView /> : <EqView />;
    case "ab":
      return <AbView />;
    case "device":
      return <DeviceView />;
    case "opus":
      return <LiveCodecView />;
    case "pitch":
      return <PitchView />;
    case "stems":
      if (transport === "engine") return <BrowserStemsView />;
      return STEMS_ENABLED ? <StemsView /> : <EqView />;
    case "crossfeed":
      return <CrossfeedView />;
    case "harmonics":
      return <HarmonicsView />;
    case "limiter":
      return <LimiterView />;
    case "remote":
      return <Remote />;
    case "player":
      return browser ? <PlayerView /> : <EqView />;
    default:
      return <EqView />;
  }
}

/** The view area; its scroll position survives the window being closed to the tray. */
function MainArea({ narrow, inert }: { narrow: boolean; inert: boolean }) {
  const view = useApp((s) => s.view);
  const ref = useRef<HTMLElement>(null);
  const music = useApp((s) => !!s.music);
  useMainViewMemory(ref, view);
  const transport = useApp(s => s.transport);
  const liveBlind = useApp(s => s.blindRun?.phase === "running");
  const desktop = desktopFiles(transport) && !music;
  const fileView = desktop && !liveBlind && (view === "files" || view === "codec") ? view : null;
  // Keep one native owner, stream and job across both pages and other editor visits.
  const [opened, setOpened] = useState(false);
  useEffect(() => { if (fileView) setOpened(true); }, [fileView]);
  const content = (
    <main className="main" id="main" ref={ref} tabIndex={narrow ? -1 : undefined} inert={inert || undefined}>
      {music && <HeardLine />}
      {desktop && (fileView || opened) && (
        <Suspense fallback={fileView && <p>Opening files…</p>}>
          <FileDeck view={fileView} />
        </Suspense>
      )}
      {!fileView && <MainView />}
    </main>
  );
  if (isEngineUi(transport)) return <RenderProvider>{content}</RenderProvider>;
  return desktop ? <DesktopFileSession>{content}</DesktopFileSession> : content;
}

/**
 * Three width classes (lib/layoutClass.ts). Wide is the desktop layout:
 * top bar, sidebar, status bar. Below 901 px (medium and compact) the
 * sidebar is a drawer from the menu button, the top bar and the status are
 * one row each, and a tap on the status row opens the full status as a
 * sheet. Compact keeps only the level and mute on the top bar; Remote is a
 * page there and at medium (store/mainView.ts decides when it is home).
 * One tree for every width, so turning a phone keeps the page open.
 */
function ConnectedApp() {
  useShortcuts();
  useDevicesOnFocus();
  const layout = useLayoutClass();
  const narrow = layout !== "wide";
  const [drawer, setDrawer] = useState(false);
  const [sheet, setSheet] = useState(false);
  const drawerNow = useRef(drawer);
  drawerNow.current = drawer;
  const menu = useRef<HTMLButtonElement>(null);
  const statusBtn = useRef<HTMLButtonElement>(null);
  // Where the focus goes once the drawer or the sheet has closed (the page
  // is inert until then).
  const focusNext = useRef<"menu" | "main" | "status" | null>(null);
  useEffect(() => {
    const next = focusNext.current;
    if (drawer || sheet || !next) return;
    focusNext.current = null;
    if (next === "menu") menu.current?.focus();
    else if (next === "status") statusBtn.current?.focus();
    else document.getElementById("main")?.focus({ preventScroll: true });
  }, [drawer, sheet]);
  // Wide has no drawer, no sheet and no Remote: Remote gives way to the
  // remembered editor. Other width changes keep the page and the drawer.
  useEffect(() => {
    if (narrow) return;
    focusNext.current = null;
    setDrawer(false);
    setSheet(false);
    const st = store();
    const s = st.getState();
    const next = viewForLayout(s.view, layout, s.editorView, offersStems(s.transport));
    if (next !== s.view) st.setView(next);
  }, [narrow, layout]);
  // A width change can remove or hide what has the focus in the drawer's
  // head or the status sheet: the focus then goes to the menu button, or
  // to the page in the wide layout, never to the page body.
  const focusInShell = useRef(false);
  useEffect(() => {
    const on = (e: FocusEvent) => {
      focusInShell.current = e.target instanceof Element && !!e.target.closest(".drawer-head, .drawer-quick, .status-sheet");
    };
    document.addEventListener("focusin", on);
    return () => document.removeEventListener("focusin", on);
  }, []);
  useEffect(() => {
    if (!focusInShell.current) return;
    const a = document.activeElement;
    if (a && a !== document.body && a.isConnected && a.getClientRects().length > 0) return;
    focusInShell.current = false;
    if (narrow && menu.current) {
      menu.current.focus();
      return;
    }
    const main = document.getElementById("main");
    if (!main) return;
    if (!main.hasAttribute("tabindex")) {
      // Wide: the page takes the focus this once.
      main.setAttribute("tabindex", "-1");
      main.addEventListener("blur", () => !main.matches(".app:is(.compact, .medium) .main") && main.removeAttribute("tabindex"), { once: true });
    }
    main.focus({ preventScroll: true });
  }, [layout, narrow]);
  // A page shown from anywhere (the drawer, a banner, a link in a page)
  // closes the drawer over it.
  const view = useApp((s) => s.view);
  const seen = useRef(view);
  useEffect(() => {
    if (seen.current === view) return;
    seen.current = view;
    if (!drawerNow.current) return;
    focusNext.current = "main";
    setDrawer(false);
  }, [view]);
  const closeDrawer = (focus: "menu" | "main") => {
    focusNext.current = focus;
    setDrawer(false);
  };
  // The menu button stays reachable by keyboard while the sheet is open:
  // the drawer never opens underneath it.
  const onMenu = () => {
    setSheet(false);
    if (drawer) closeDrawer("menu");
    else setDrawer(true);
  };
  const bar = { drawerOpen: drawer, menuRef: menu, onMenu };
  const musicOffered = store().musicAvailable();
  const music = useApp((s) => !!s.music);
  useEffect(() => {
    store().musicAutoEnter();
  }, []);
  return (
    <div className={"app" + (narrow ? " " + layout : "")}>
      {layout === "compact" ? <CompactTopBar {...bar} /> : layout === "medium" ? <MediumTopBar {...bar} /> : <TopBar />}
      {musicOffered ? (
        <div className="banner-stack">
          <MusicEntry />
          <EngineErrorBanner />
        </div>
      ) : (
        <EngineErrorBanner />
      )}
      <Sidebar
        drawer={
          narrow
            ? {
                open: drawer,
                layout,
                onClose: () => closeDrawer("menu"),
                onNavigate: () => closeDrawer("main"),
              }
            : undefined
        }
      />
      <MainArea narrow={narrow} inert={narrow && (drawer || sheet)} />
      {music ? (
        <MusicStatusBar row={narrow} />
      ) : narrow ? (
        <StatusRow
          open={sheet}
          buttonRef={statusBtn}
          onOpen={() => {
            setDrawer(false);
            setSheet(true);
          }}
        />
      ) : (
        <StatusBar />
      )}
      {narrow && sheet && !music && (
        <StatusSheet
          onClose={() => {
            focusNext.current = "status";
            setSheet(false);
          }}
        />
      )}
      <Toast />
    </div>
  );
}

function needsHarmonicsUpgrade(chain: ChainConfig | undefined) {
  const harmonics = chain?.harmonics;
  return harmonics != null && (!Array.isArray(harmonics.devices) || !Array.isArray(harmonics.edges));
}

function EngineUpgradeRequired() {
  const usesSystemPackage = useApp((s) => s.appImage?.systemPackage);
  const restarting = useApp((s) => s.restarting);
  return (
    <main className="down">
      <div className="down-card">
        <Brand />
        <h1>Update the Audivane DSP engine</h1>
        <p>The running engine uses an older Circuit Lab format.</p>
        {usesSystemPackage ? (
          <p>Update Audivane DSP in your system’s software manager, then restart the engine.</p>
        ) : (
          <p>Install the engine version that comes with this app. Restart the engine if you already updated it.</p>
        )}
        <button className="btn primary" disabled={restarting} onClick={() => void store().restartEngine()}>
          {restarting ? "Restarting…" : "Restart engine"}
        </button>
      </div>
    </main>
  );
}

export function App() {
  const conn = useApp((s) => s.conn);
  const hasConfig = useApp((s) => !!s.config);
  const needsUpgrade = useApp((s) =>
    needsHarmonicsUpgrade(s.config?.chain) || needsHarmonicsUpgrade(s.config?.ab?.chain_b),
  );
  const [grace, setGrace] = useState(true);
  const transport = useApp((s) => s.transport);
  const web = transport === "web";
  const engine = transport === "engine";
  // On every screen, the engine-down one too.
  useAppZoom();
  useEffect(() => {
    // The in-page engine waits for the start button: audio needs a click.
    if (engine) return;
    store().connect();
    const t = setTimeout(() => setGrace(false), 1200);
    return () => clearTimeout(t);
  }, []);

  if (conn !== "up" || !hasConfig) {
    if (engine) return (<><BrowserEngineScreen /><Toast /></>);
    // Avoid flashing the "not running" screen during a quick (re)connect.
    if (conn === "down" && !grace) return (<><EngineDown /><Toast /></>);
    return <div className="connecting" role="status">{web ? "Connecting to the box…" : "Connecting to the engine…"}</div>;
  }
  if (needsUpgrade) return <><EngineUpgradeRequired /><Toast /></>;
  return engine ? (
    <BrowserSpeakerProvider>
      <BrowserStemsProvider><ConnectedApp /></BrowserStemsProvider>
    </BrowserSpeakerProvider>
  ) : <ConnectedApp />;
}
