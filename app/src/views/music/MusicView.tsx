// "Your music": a file, a passage, a Harmonics system, then A/B compare on
// real audio. Side A is the passage as decoded (Original), side B the
// passage rendered through the stock system in this browser.

import { useRef } from "react";
import { store, useApp } from "../../store/store";
import type { MusicSnapshot, MusicSystemInfo } from "../../api/musicMode";
import { fmtClock } from "./MusicParts";

const PHASE_TEXT = {
  loading: "Loading the Circuit Lab renderer",
  constructing: "Building the circuit",
  rendering: "Rendering",
  analysing: "Measuring the level and checking alignment",
} as const;

export function MusicView() {
  const music = useApp((s) => s.music);
  if (!music) return null;
  if (music.refused) {
    return (
      <section className="view music-page" aria-labelledby="music-title">
        <div className="view-head">
          <h1 id="music-title">Your music</h1>
        </div>
        <div className="notice warn music-refusal" role="alert">
          {music.refused}
        </div>
        <p className="lede">Nothing was read from this device. The simulated demo still works here.</p>
        <div>
          <button type="button" className="btn primary" onClick={() => void store().musicLeave()}>
            Back to the simulated demo
          </button>
        </div>
      </section>
    );
  }
  return (
    <section className="view music-page" aria-labelledby="music-title">
      <div className="view-head">
        <h1 id="music-title">Your music</h1>
        <span className="tag on">Real audio</span>
      </div>
      <p className="lede">
        Pick a track and a passage. Circuit Lab renders it here, then A/B compare and the blind tests play the Original and the Circuit Lab side, level matched. Your file stays on this device; nothing is uploaded.
      </p>
      {music.loading && <p className="stage-note" role="status">Loading…</p>}
      {music.error && (
        <span className="inline-err" role="alert">
          <span>{music.error}</span>
        </span>
      )}
      {music.snap && <MusicPanels snap={music.snap} systems={music.systems} />}
    </section>
  );
}

function MusicPanels({ snap, systems }: { snap: MusicSnapshot; systems: MusicSystemInfo[] }) {
  const locked = useApp((s) => s.blindRun?.phase === "running");
  return (
    <div className="music-layout">
      <div className="music-col">
        <FilePanel snap={snap} locked={locked} />
        {snap.file && snap.phase !== "file" && <PassagePanel snap={snap} locked={locked} />}
      </div>
      <div className="music-col">
        <SystemPanel snap={snap} systems={systems} locked={locked} />
        <RenderPanel snap={snap} systems={systems} />
      </div>
    </div>
  );
}

function FilePanel({ snap, locked }: { snap: MusicSnapshot; locked: boolean }) {
  const input = useRef<HTMLInputElement>(null);
  const busy = snap.phase === "decoding" || snap.phase === "preparing";
  return (
    <div className="panel music-file">
      <h2>Track</h2>
      <div className="row">
        <input
          ref={input}
          type="file"
          accept="audio/*,.wav,.flac,.mp3,.m4a,.aac,.ogg,.opus"
          className="sr-only"
          aria-label="Choose an audio file"
          disabled={locked || busy}
          onChange={(e) => {
            const file = e.target.files?.[0];
            e.target.value = "";
            if (file) void store().musicPickFile(file);
          }}
        />
        <button type="button" className={"btn" + (snap.file ? "" : " primary")} disabled={locked || busy} onClick={() => input.current?.click()}>
          {snap.file ? "Choose another file" : "Choose a file"}
        </button>
        {snap.file && snap.phase !== "decoding" && (
          <span className="music-file-name" title={snap.file.name}>
            {snap.file.name} / {fmtClock(snap.file.seconds)} / {snap.file.channels === 1 ? "mono" : "stereo"}
          </span>
        )}
        {snap.phase === "decoding" && <span className="hint" role="status">Decoding…</span>}
      </div>
      <p className="hint">WAV, FLAC, MP3 or AAC, up to 12 minutes and 200 MB. Your browser decodes it; the file never leaves this device.</p>
    </div>
  );
}

function Overview({ snap, onPick, disabled }: { snap: MusicSnapshot; onPick: (start: number) => void; disabled: boolean }) {
  const overview = snap.overview ?? [];
  const total = snap.file?.seconds ?? 0;
  if (!overview.length || total <= 0) return null;
  const n = overview.length;
  const path = overview.map((v, i) => `M${i + 0.5} ${(1 - v) * 50}V${50 + v * 50}`).join("");
  const draft = snap.phase === "ready" && snap.passage ? snap.passage : snap.draft;
  const x0 = (draft.start / total) * n;
  const w = (draft.seconds / total) * n;
  return (
    <svg
      className={"music-overview" + (disabled ? " disabled" : "")}
      viewBox={`0 0 ${n} 100`}
      preserveAspectRatio="none"
      role="img"
      aria-label={`Level overview of the track; the passage runs from ${fmtClock(draft.start)} to ${fmtClock(draft.start + draft.seconds)}`}
      onClick={(e) => {
        if (disabled) return;
        const r = e.currentTarget.getBoundingClientRect();
        const at = ((e.clientX - r.left) / r.width) * total;
        onPick(at - draft.seconds / 2);
      }}
    >
      <rect className="music-overview-sel" x={x0} y={0} width={w} height={100} />
      <path className="music-overview-wave" d={path} vectorEffect="non-scaling-stroke" />
    </svg>
  );
}

function PassagePanel({ snap, locked }: { snap: MusicSnapshot; locked: boolean }) {
  const total = snap.file?.seconds ?? 0;
  const picking = snap.phase === "picking";
  const draft = snap.draft;
  const latest = Math.max(0, Math.floor(total - draft.seconds));
  return (
    <div className="panel music-passage">
      <div className="panel-title">
        <h2>Passage</h2>
        <span className="hint">{Math.round(draft.seconds)} s, on a 1 s grid</span>
      </div>
      <Overview snap={snap} disabled={!picking || locked} onPick={(start) => void store().musicSetDraft(start)} />
      {picking ? (
        <>
          <div className="row">
            <label className="music-start">
              <span className="k">Start</span>
              <input
                type="range"
                min={0}
                max={latest}
                step={1}
                value={Math.min(latest, Math.round(draft.start))}
                disabled={latest === 0 || locked}
                aria-valuetext={`${fmtClock(draft.start)} to ${fmtClock(draft.start + draft.seconds)}`}
                onChange={(e) => void store().musicSetDraft(Number(e.target.value))}
              />
            </label>
            <span className="mono">
              {fmtClock(draft.start)} to {fmtClock(draft.start + draft.seconds)}
            </span>
          </div>
          <div className="row">
            <button type="button" className="btn" aria-pressed={snap.auditioning} disabled={locked} onClick={() => void store().musicAudition(!snap.auditioning)}>
              {snap.auditioning ? "Stop listening" : "Listen"}
            </button>
            <button type="button" className="btn primary" disabled={locked} onClick={() => void store().musicUsePassage()}>
              Use this passage
            </button>
          </div>
        </>
      ) : snap.phase === "preparing" ? (
        <p className="hint" role="status">Preparing the passage…</p>
      ) : snap.passage ? (
        <div className="row">
          <span className="mono">
            {fmtClock(snap.passage.start)} to {fmtClock(snap.passage.start + snap.passage.seconds)}
          </span>
          <button type="button" className="btn small" disabled={locked} title={locked ? "Fixed during a blind test" : undefined} onClick={() => void store().musicChangePassage()}>
            Change passage
          </button>
          {snap.passage.clippedSamples > 0 && (
            <span className="hint">
              {snap.passage.clippedSamples} decoded samples were over full scale and are clipped on both sides, like a DAC would.
            </span>
          )}
        </div>
      ) : null}
    </div>
  );
}

function SystemPanel({ snap, systems, locked }: { snap: MusicSnapshot; systems: MusicSystemInfo[]; locked: boolean }) {
  return (
    <div className="panel music-system">
      <h2>Circuit Lab system</h2>
      <div className="music-systems" role="radiogroup" aria-label="Circuit Lab system">
        {systems.map((s) => {
          const on = snap.systemId === s.id;
          return (
            <button
              key={s.id}
              type="button"
              role="radio"
              aria-checked={on}
              className={"music-system-card" + (on ? " on" : "")}
              disabled={locked}
              title={locked ? "Fixed during a blind test" : undefined}
              onClick={() => void store().musicPickSystem(s.id)}
            >
              <span className="harm-system-name">{s.name}</span>
              <span className="music-system-text">{s.gear}</span>
              <span className="music-system-text">{s.sound}</span>
            </button>
          );
        })}
      </div>
      <p className="hint music-drive">Drive: stock, which is the main volume at 0 dB on the amp's input (full drive). The volume here only sets how loud you listen.</p>
    </div>
  );
}

function RenderPanel({ snap, systems }: { snap: MusicSnapshot; systems: MusicSystemInfo[] }) {
  const render = snap.render;
  const pair = snap.pair;
  const name = (id: string | undefined) => systems.find((s) => s.id === id)?.name ?? "";
  return (
    <div className="panel music-render">
      <h2>Side B</h2>
      {!snap.passage && !render && <p className="hint">Side B renders once a passage is chosen.</p>}
      {render && (
        <div className="music-progress">
          <span
            className="ab-match-bar"
            role="progressbar"
            aria-label="Render progress"
            aria-valuemin={0}
            aria-valuemax={render.total}
            aria-valuenow={render.done}
          >
            <span style={{ width: `${render.total > 0 ? Math.round((render.done / render.total) * 100) : 0}%` }} />
          </span>
          <div className="row">
            <span role="status">
              {PHASE_TEXT[render.phase]} {name(render.systemId)}
              {render.phase === "rendering" && render.total > 0 ? `: ${Math.round((render.done / render.total) * 100)} %` : "…"}
              {render.etaSeconds !== null && render.phase === "rendering" ? `, about ${Math.max(1, Math.round(render.etaSeconds))} s left` : ""}
            </span>
            <button type="button" className="btn small" onClick={() => void store().musicCancelRender()}>
              Cancel
            </button>
          </div>
          <span className="hint">Side A keeps playing while side B renders. Side B is offered only when the whole passage is rendered and level matched.</span>
        </div>
      )}
      {snap.offer && (
        <div className={"notice" + (snap.tooSlow ? " warn" : "")} role="status">
          {snap.tooSlow ? "" : "This device renders slowly. "}A shorter passage renders faster.{" "}
          <button type="button" className="btn small" onClick={() => void store().musicShorten(snap.offer!)}>
            Use a {snap.offer} s passage
          </button>
        </div>
      )}
      {snap.error && (
        <span className="inline-err" role="alert">
          <span>{snap.error}</span>
        </span>
      )}
      {pair && !render && (
        <>
          <div className="result" role="status">
            Ready: {name(pair.systemId)}, rendered in {pair.renderSeconds.toFixed(1)} s
            {pair.realtimeFactor ? ` (${pair.realtimeFactor.toFixed(1)}x real time)` : ""}. Level matched on the whole passage.
            {pair.polarityInverted ? " This system inverts polarity; it is kept as the engine produces it." : ""}
          </div>
          <div className="row">
            <button type="button" className="btn primary" onClick={() => store().setView("ab")}>
              Compare in A/B
            </button>
          </div>
        </>
      )}
    </div>
  );
}
