import { useState } from "react";
import { store, useApp } from "../store/store";
import { Brand } from "../components/Icons";

export function EngineDown() {
  const st = store();
  const starting = useApp((s) => s.starting);
  const installing = useApp((s) => s.installing);
  const appImage = useApp((s) => s.appImage);
  const err = useApp((s) => s.startError);
  const detail = useApp((s) => s.connDetail);
  const [atLogin, setAtLogin] = useState(true);
  // Served by the web gateway: this page controls the engine on the box, not one on this computer.
  const web = useApp((s) => s.transport) === "web";
  // From the AppImage with nothing installed yet: no engine service exists,
  // so the page offers the per-user setup instead of "Start engine".
  const offerSetup = appImage !== null && !appImage.systemPackage && appImage.installed === null;
  return (
    <main className="down">
      <div className="down-card">
        <Brand />
        {offerSetup ? (
          <>
            <h1>Set up Audivane DSP</h1>
            <p>
              Setup installs the app and its background audio engine for your account and adds Audivane DSP to the applications menu.
              You don’t need administrator access.
            </p>
            <label className="ups-check" title="Enables the engine's user service, so it starts every time you log in.">
              <input type="checkbox" checked={atLogin} onChange={(e) => setAtLogin(e.target.checked)} />
              <span>Start the engine when I log in</span>
            </label>
            <button className="btn primary" disabled={installing} onClick={() => void st.installAppImage(atLogin)}>
              {installing ? "Setting up…" : "Set up and start"}
            </button>
          </>
        ) : (
          <>
            <h1>Audivane engine is not running</h1>
            <p>
              {web
                ? "This page controls the Audivane DSP engine on the box, which runs there in the background as a user service."
                : "The app controls the Audivane DSP engine, which runs in the background as a user service."}
              {detail ? ` ${detail}` : ""}
            </p>
            {appImage?.systemPackage && <p>A system package of Audivane DSP is installed: this AppImage uses its engine.</p>}
            <label className="ups-check" title={web ? "Enables the engine's user service on the box, so it starts automatically." : "Enables the engine's user service, so it starts every time you log in."}>
              <input type="checkbox" checked={atLogin} onChange={(e) => setAtLogin(e.target.checked)} />
              <span>{web ? "Also start it automatically on the box" : "Also start it when I log in"}</span>
            </label>
            <button className="btn primary" disabled={starting} onClick={() => void st.startEngine(atLogin)}>
              {starting ? "Starting…" : "Start engine"}
            </button>
          </>
        )}
        {err && (
          <p className="err" role="alert">
            {err}
          </p>
        )}
      </div>
    </main>
  );
}
