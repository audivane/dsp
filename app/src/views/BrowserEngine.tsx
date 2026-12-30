// The in-page engine's start gate and failure screens: a click starts the
// AudioContext, a second tab holds the engine lock, and cross-origin
// isolation is required for shared memory.

import { useEffect, useState } from "react";
import { ENGINE_LOCKED_MESSAGE } from "../api/engine/host";
import type { EngineTransport } from "../api/engine/transport";
import { Brand, Close } from "../components/Icons";
import { store, useApp } from "../store/store";

function isolated(): boolean {
  // Contexts without cross-origin isolation (plain http) may not define it.
  return typeof crossOriginIsolated !== "boolean" || crossOriginIsolated;
}

export function BrowserEngineScreen() {
  const st = store();
  const audioHost = st.transport.kind === "engine" ? (st.transport as EngineTransport).audioHost : null;
  const [suspended, setSuspended] = useState(() => audioHost?.suspended ?? false);
  const [dismissed, setDismissed] = useState(false);
  useEffect(() => {
    if (!audioHost) {
      setSuspended(false);
      return;
    }
    const update = (value: boolean) => {
      setSuspended(value);
      if (value) setDismissed(false);
    };
    update(audioHost.suspended);
    audioHost.onSuspendedChange = update;
    return () => {
      if (audioHost.onSuspendedChange === update) audioHost.onSuspendedChange = null;
    };
  }, [audioHost]);
  const start = () => {
    if (st.transport.kind === "engine") {
      // The click is the user gesture that lets the AudioContext resume.
      void (st.transport as EngineTransport).audioHost.unlock().catch(() => undefined);
    }
    st.startBrowserEngine();
  };
  const requested = useApp((s) => s.engineRequested === true);
  const conn = useApp((s) => s.conn);
  const detail = useApp((s) => s.connDetail);
  const starting = useApp((s) => s.starting);
  const startError = useApp((s) => s.startError);
  const hasConfig = useApp((s) => !!s.config);
  const crashLoop = useApp((s) => s.crashLoop);
  const everConnected = useApp((s) => s.everConnected);
  const resumeCue =
    suspended && !dismissed ? (
      <div className="toast" role="status">
        <span>Tap to resume audio</span>
        <button type="button" className="icon-btn" aria-label="Dismiss" onClick={() => setDismissed(true)}>
          <Close />
        </button>
      </div>
    ) : null;
  if (!isolated()) {
    return (
      <>
      <main className="down">
        <div className="down-card">
          <Brand />
          <h1>The in-page engine needs cross-origin isolation</h1>
          <p>
            This page is not isolated, so the engine cannot share memory with its workers. Open it from a server that sends
            <code> Cross-Origin-Opener-Policy: same-origin</code> and <code>Cross-Origin-Embedder-Policy: require-corp</code>, then reload.
          </p>
        </div>
      </main>
      {resumeCue}
      </>
    );
  }
  const locked = detail === ENGINE_LOCKED_MESSAGE || /another tab/i.test(detail ?? "");
  if (locked) {
    return (
      <>
      <main className="down">
        <div className="down-card">
          <Brand />
          <h1>The engine is running in another tab</h1>
          <p>The in-page engine runs once per browser origin. Close the other Audivane tab or window, then try again.</p>
          <button className="btn primary" disabled={starting} onClick={start}>
            {starting ? "Starting…" : "Try again"}
          </button>
        </div>
      </main>
      {resumeCue}
      </>
    );
  }
  if (!requested) {
    return (
      <>
      <main className="down">
        <div className="down-card">
          <Brand />
          <h1>Audivane DSP in this page</h1>
          <p>This version runs the engine and audio output in the browser. Start it to play files from this device. The browser needs one click before audio can play.</p>
          <button className="btn primary" onClick={start}>
            Start engine
          </button>
        </div>
      </main>
      {resumeCue}
      </>
    );
  }
  if (conn === "up" && !hasConfig) {
    return (
      <>
      <main className="down">
        <div className="down-card">
          <Brand />
          <h1>Starting the engine</h1>
          <p role="status">Loading the engine settings…</p>
        </div>
      </main>
      {resumeCue}
      </>
    );
  }
  const message = startError || detail;
  const restart = crashLoop || everConnected;
  return (
    <>
    <main className="down">
      <div className="down-card">
        <Brand />
        {starting || conn === "connecting" ? (
          <>
            <h1>Starting the engine</h1>
            <p role="status">{detail ?? "Loading the engine, its workers and the browser audio output…"}</p>
          </>
        ) : (
          <>
            <h1>{crashLoop ? "The engine keeps crashing" : "The engine stopped"}</h1>
            <p role={crashLoop ? "alert" : undefined}>{message || "The in-page engine is not running."}</p>
            <button className="btn primary" disabled={starting} onClick={start}>
              {starting ? "Restarting…" : restart ? "Restart engine" : "Start engine"}
            </button>
          </>
        )}
      </div>
    </main>
    {resumeCue}
    </>
  );
}
