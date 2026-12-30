// "Your music" pieces shown outside its own page: the entry in the demo bar,
// the fixed line saying what is heard, and the status bar. Nothing here may
// differ between the sides during a blind run.

import { useEffect, useState } from "react";
import { createPortal } from "react-dom";
import { store, useApp } from "../../store/store";
import { Meters } from "../../components/Meters";
import { fmtRateShort } from "../../lib/format";

/** m:ss */
export function fmtClock(seconds: number): string {
  const s = Math.max(0, Math.floor(seconds));
  return `${Math.floor(s / 60)}:${String(s % 60).padStart(2, "0")}`;
}

/** The play position, read from the engine a few times a second. */
export function useMusicPosition(): { position: number; duration: number } {
  const [pos, setPos] = useState({ position: 0, duration: 0 });
  useEffect(() => {
    const tick = () => {
      const engine = store().musicEngine;
      if (!engine) return;
      const next = { position: engine.position(), duration: engine.duration() };
      setPos((p) => (Math.floor(p.position * 4) === Math.floor(next.position * 4) && p.duration === next.duration ? p : next));
    };
    tick();
    const t = setInterval(tick, 250);
    return () => clearInterval(t);
  }, []);
  return pos;
}

/**
 * "Try your music" in the website's demo bar (`#dsp-demo-bar`), or in a
 * slim bar of the app's own when the page has none (the plain Vite build).
 * In the mode it becomes "Back to the simulated demo".
 */
export function MusicEntry() {
  const on = useApp((s) => !!s.music);
  const refused = useApp((s) => !!s.music?.refused);
  const [host, setHost] = useState<Element | null>(null);
  useEffect(() => {
    setHost(document.querySelector("#dsp-demo-bar .dsp-demo-links") ?? document.getElementById("dsp-demo-bar"));
  }, []);
  useEffect(() => {
    document.documentElement.dataset.dspDemoMode = on ? "music" : "simulated";
  }, [on]);
  const button = (
    <button
      type="button"
      className={"btn small music-entry" + (on ? "" : " primary")}
      title={on ? "Stop your music and go back to the simulated demo as you left it" : "Play your own track through Circuit Lab, rendered in this browser. Nothing is uploaded."}
      onClick={() => void (on ? store().musicLeave() : store().musicEnter())}
    >
      {on ? "Back to the simulated demo" : "Try your music"}
    </button>
  );
  if (host) return createPortal(button, host);
  return (
    <div className="music-demo-bar" role="region" aria-label="About this demo">
      <span className="text">
        {on && refused ? (
          <>
            <b>Your music</b> is not available on this device.
          </>
        ) : on ? (
          <>
            <b>Your music.</b> Circuit Lab is real and rendered in this browser. Your file stays on this device.
          </>
        ) : (
          <>
            <b>Browser demo.</b> The engine, playback and devices are simulated.
          </>
        )}
      </span>
      {button}
    </div>
  );
}

/** One fixed line on every page in the mode: what is being heard, and the transport. */
export function HeardLine() {
  const music = useApp((s) => s.music);
  const snap = music?.snap ?? null;
  const systems = music?.systems ?? [];
  const blindRunning = useApp((s) => s.blindRun?.phase === "running");
  const { position, duration } = useMusicPosition();
  if (!music || music.refused) return null;
  const pair = snap?.pair ?? null;
  const name = systems.find((s) => s.id === pair?.systemId)?.name ?? null;
  const text = !snap?.passage
    ? "Nothing plays yet: choose a file and a passage in Your music. Nothing else in the app is active."
    : pair && name
      ? `Heard here: your passage (A, Original) and Circuit Lab, ${name}, stock drive (B), rendered on this device. Nothing else in the app is active.`
      : "Heard here: your passage only (A, Original). Side B is not ready yet. Nothing else in the app is active.";
  const playing = !!snap?.playing;
  return (
    <div className="music-heard" role="note" aria-label="What is heard">
      <span className="text">{text}</span>
      {snap?.passage && (
        <span className="music-transport">
          <button type="button" className="btn small" aria-pressed={playing} onClick={() => void store().musicPlay(!playing)}>
            {playing ? "Pause" : "Play"}
          </button>
          <span className="mono music-clock" data-music-clock>
            {fmtClock(position)} / {fmtClock(duration)}
          </span>
          <label className="music-loop" title={blindRunning ? "Fixed during a blind test" : "Play the passage again from the start when it ends"}>
            <input type="checkbox" checked={snap.loop} disabled={blindRunning} onChange={(e) => void store().musicSetLoop(e.target.checked)} /> Loop
          </label>
        </span>
      )}
    </div>
  );
}

/** The status bar in the mode: no simulated load, rates or devices. */
export function MusicStatusBar({ row }: { row?: boolean }) {
  const snap = useApp((s) => s.music?.snap ?? null);
  const refused = useApp((s) => !!s.music?.refused);
  const blind = useApp((s) => !!s.status?.ab?.blind);
  const rate = useApp((s) => s.status?.graph_rate ?? 0);
  const pair = snap?.pair ?? null;
  const playing = !!snap?.playing;
  const rendered = pair
    ? `Rendered offline in ${pair.renderSeconds.toFixed(1)} s${pair.realtimeFactor ? ` (${pair.realtimeFactor.toFixed(1)}x real time)` : ""}`
    : snap?.render
      ? "Rendering offline"
      : "Rendered offline";
  if (refused) {
    return (
      <footer className={"status music-status" + (row ? " status-row" : "")} aria-label="Playback status">
        <span className="state">
          <span className="led idle" />
          <span>Your music is not available here</span>
        </span>
      </footer>
    );
  }
  return (
    <footer className={"status music-status" + (row ? " status-row" : "")} aria-label="Playback status">
      <span className="state">
        <span className={"led " + (playing ? "" : "ready")} />
        <span>{snap?.passage ? (playing ? "Playing" : "Paused") : "No passage"}</span>
      </span>
      {snap?.passage && (
        <span className="path">
          <span className="pill">
            Your passage / {fmtRateShort(rate)} / {snap.file?.channels === 1 ? "mono" : "stereo"}
          </span>
        </span>
      )}
      <span className="stats">
        <span className="stat-rendered" title="Both sides are prepared before playback: nothing is processed live, so there is no DSP load to show.">
          {rendered}
        </span>
      </span>
      {blind ? (
        <span className="stats meters-hidden" title="Different settings show different peaks, so the level meters are hidden while a blind test runs.">
          Meters hidden: blind test
        </span>
      ) : (
        <Meters />
      )}
    </footer>
  );
}
