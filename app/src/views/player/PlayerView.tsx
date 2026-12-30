import { Preprocess } from "./Preprocess";
// The player view of the in-page engine: local files in a queue, played
// through the engine's EnginePlayer (src/api/engine/player.ts). Shown only
// for the engine transport.

import { useEffect, useRef, useState } from "react";
import type { EnginePlayer, PlayerState, PlayerTrack } from "../../api/engine/player";
import { fmtRate } from "../../lib/format";
import { fmtClock } from "../music/MusicParts";
import { Trash } from "../../components/Icons";
import { store } from "../../store/store";
import { playerFromTransport } from "./enginePlayer";
import { installMediaSession, syncMediaSession } from "./mediaSession";
import { AUDIO_ACCEPT, hasDirectoryPicker, pickFolderAudio } from "./playerFiles";

function PlayIcon() {
  return (
    <svg className="i" viewBox="0 0 24 24" aria-hidden="true">
      <path d="M8 5v14l11-7z" fill="currentColor" stroke="none" />
    </svg>
  );
}

function PauseIcon() {
  return (
    <svg className="i" viewBox="0 0 24 24" aria-hidden="true">
      <path d="M7 5h3v14H7zM14 5h3v14h-3z" fill="currentColor" stroke="none" />
    </svg>
  );
}

function PrevIcon() {
  return (
    <svg className="i" viewBox="0 0 24 24" aria-hidden="true">
      <path d="M7 5v14M19 6l-9 6 9 6z" fill="none" />
    </svg>
  );
}

function NextIcon() {
  return (
    <svg className="i" viewBox="0 0 24 24" aria-hidden="true">
      <path d="M17 5v14M5 6l9 6-9 6z" fill="none" />
    </svg>
  );
}

function ShuffleIcon() {
  return (
    <svg className="i" viewBox="0 0 24 24" aria-hidden="true">
      <path d="M4 7h3c4 0 6 10 10 10h3M17 14l3 3-3 3M4 17h3c1 0 2-1 3-2.5M14 8.5C15 7.5 16 7 17 7h3M17 4l3 3-3 3" />
    </svg>
  );
}

function RepeatIcon({ one }: { one?: boolean }) {
  return (
    <svg className="i" viewBox="0 0 24 24" aria-hidden="true">
      <path d="M17 3l3 3-3 3M4 11V9a3 3 0 0 1 3-3h13M7 21l-3-3 3-3M20 13v2a3 3 0 0 1-3 3H4" />
      {one && <path d="M12 10v5M12 10h-1.5" />}
    </svg>
  );
}

function trackTitle(track: PlayerTrack): string {
  return track.title || track.fileName;
}

function formatLine(track: PlayerTrack): string {
  const parts = [track.format, fmtRate(track.sampleRate), track.bitDepth !== null ? `${track.bitDepth}-bit` : "Lossy"];
  if (track.channels > 0) parts.push(track.channels === 1 ? "mono" : track.channels === 2 ? "stereo" : `${track.channels} ch`);
  return parts.join(" / ");
}

function trackDuration(track: PlayerTrack): string {
  return track.duration !== null ? fmtClock(track.duration) : "";
}

function formatTrackTime(position: number, duration: number | null): string {
  return duration !== null ? `${fmtClock(position)} / ${fmtClock(duration)}` : fmtClock(position);
}

function isInteractiveTarget(target: EventTarget | null): boolean {
  const el = target as HTMLElement | null;
  if (!el) return false;
  const tag = el.tagName?.toLowerCase();
  return (
    tag === "input" ||
    tag === "select" ||
    tag === "textarea" ||
    tag === "button" ||
    tag === "a" ||
    el.isContentEditable ||
    el.getAttribute("role") === "slider"
  );
}

/** The player view. */
export function PlayerView() {
  const player = playerFromTransport(store().transport);
  if (!player) {
    return (
      <section className="view player-page" aria-labelledby="player-title">
        <div className="view-head">
          <h1 id="player-title">Player</h1>
        </div>
        <p className="lede">The player is not ready yet.</p>
      </section>
    );
  }
  return <PlayerScreen player={player} />;
}

function PlayerScreen({ player }: { player: EnginePlayer }) {
  const [state, setState] = useState<PlayerState>(() => player.state());
  const [dragging, setDragging] = useState(false);
  const [dragIndex, setDragIndex] = useState<number | null>(null);
  const [addError, setAddError] = useState<string | null>(null);
  const [seeking, setSeeking] = useState<number | null>(null);
  const fileInput = useRef<HTMLInputElement>(null);
  const folderInput = useRef<HTMLInputElement>(null);
  const stateRef = useRef(state);
  stateRef.current = state;

  useEffect(() => {
    setState(player.state());
    return player.subscribe((next) => {
      setState(next);
      if (next.error) setSeeking(null);
    });
  }, [player]);

  useEffect(() => installMediaSession(player), [player]);

  useEffect(() => {
    syncMediaSession(state);
  }, [state]);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.ctrlKey || e.metaKey || e.altKey || e.defaultPrevented) return;
      if (isInteractiveTarget(e.target)) return;
      const s = stateRef.current;
      if (e.code === "Space" || e.key === " ") {
        e.preventDefault();
        if (s.playing) player.pause();
        else player.play();
      } else if (e.key === "ArrowRight") {
        e.preventDefault();
        player.seek(s.position + 5);
      } else if (e.key === "ArrowLeft") {
        e.preventDefault();
        player.seek(Math.max(0, s.position - 5));
      }
    };
    document.addEventListener("keydown", onKey);
    return () => document.removeEventListener("keydown", onKey);
  }, [player]);

  const track = state.queue[state.index] ?? null;
  const shownTrack = track ?? state.queue[0];
  const duration = track?.duration ?? null;
  const position = duration !== null ? Math.max(0, Math.min(duration, state.position)) : Math.max(0, state.position);
  const shownPosition = seeking ?? position;

  const addFiles = (files: File[]) => {
    if (files.length === 0) return;
    setAddError(null);
    void player
      .add(files)
      .then(() => setAddError(null))
      .catch((e: unknown) => setAddError(e instanceof Error ? e.message : String(e)));
  };

  const onAddFolder = () => {
    if (hasDirectoryPicker()) {
      void pickFolderAudio()
        .then((files) => {
          if (files && files.length > 0) addFiles(files);
        })
        .catch((e: unknown) => setAddError(e instanceof Error ? e.message : String(e)));
    } else {
      folderInput.current?.click();
    }
  };

  const cycleRepeat = () => {
    const next = state.repeat === "off" ? "all" : state.repeat === "all" ? "one" : "off";
    player.setRepeat(next);
  };
  const repeatLabel = state.repeat === "off" ? "Repeat: off" : state.repeat === "all" ? "Repeat: all" : "Repeat: one";

  const onDrop = (e: React.DragEvent<HTMLElement>) => {
    if (dragIndex !== null) return;
    e.preventDefault();
    setDragging(false);
    addFiles(Array.from(e.dataTransfer.files ?? []));
  };

  return (
    <section
      className={"view player-page" + (dragging ? " dragging" : "")}
      aria-labelledby="player-title"
      onDragOver={(e) => {
        if (dragIndex !== null) return;
        e.preventDefault();
        if (e.dataTransfer) e.dataTransfer.dropEffect = "copy";
        if (!dragging) setDragging(true);
      }}
      onDragLeave={(e) => {
        if (e.currentTarget.contains(e.relatedTarget as Node | null)) return;
        setDragging(false);
      }}
      onDrop={onDrop}
    >
      <div className="view-head">
        <h1 id="player-title">Player</h1>
        <div className="spacer" />
        <input
          ref={fileInput}
          type="file"
          multiple
          accept={AUDIO_ACCEPT}
          className="sr-only"
          aria-label="Choose audio files"
          onChange={(e) => {
            const files = Array.from(e.target.files ?? []);
            e.target.value = "";
            addFiles(files);
          }}
        />
        <input
          ref={(el) => {
            folderInput.current = el;
            if (el) {
              el.setAttribute("webkitdirectory", "");
              el.setAttribute("directory", "");
            }
          }}
          type="file"
          multiple
          className="sr-only"
          aria-label="Choose an audio folder"
          onChange={(e) => {
            const files = Array.from(e.target.files ?? []);
            e.target.value = "";
            addFiles(files);
          }}
        />
        <button type="button" className="btn" onClick={() => fileInput.current?.click()}>
          Add files
        </button>
        <button type="button" className="btn" onClick={onAddFolder}>
          Add folder
        </button>
      </div>
      <p className="lede">Stream through DSP or preprocess a track on this device.</p>
      {dragging && (
        <div className="player-drop" role="status">
          Drop audio files to add them
        </div>
      )}
      {addError && (
        <div className="inline-err" role="alert">
          <span>{addError}</span>
        </div>
      )}
      <div className="player-layout">
        <div className="player-col">
          <div className="panel player-now" aria-live="off">
            <div className="player-art">
              {shownTrack?.coverUrl ? (
                <img className="player-cover" src={shownTrack.coverUrl} alt="" />
              ) : (
                <div className="player-cover player-cover-empty" aria-hidden="true">
                  <svg className="i" viewBox="0 0 24 24">
                    <path d="M9 18V6l10-2v12M9 18a2.5 2.5 0 1 1-5 0 2.5 2.5 0 0 1 5 0zM19 16a2.5 2.5 0 1 1-5 0 2.5 2.5 0 0 1 5 0z" />
                  </svg>
                </div>
              )}
            </div>
            <div className="player-info">
              <div className="k">{state.playing ? "Now playing" : shownTrack ? "Ready" : "Player"}</div>
              <div className="player-name" title={shownTrack ? trackTitle(shownTrack) : undefined}>
                {shownTrack ? trackTitle(shownTrack) : "Nothing in the queue"}
              </div>
              {shownTrack ? (
                <>
                  <div className="player-artist">{[shownTrack.artist, shownTrack.album].filter(Boolean).join(" / ") || shownTrack.fileName}</div>
                  <div className="player-pills">
                    <span className="pill">{shownTrack.format}</span>
                    <span className="pill">{fmtRate(shownTrack.sampleRate)}</span>
                    <span className="pill">{shownTrack.bitDepth !== null ? `${shownTrack.bitDepth}-bit` : "Lossy"}</span>
                    {shownTrack.channels > 0 && <span className="pill">{shownTrack.channels === 1 ? "Mono" : shownTrack.channels === 2 ? "Stereo" : `${shownTrack.channels} channels`}</span>}
                    {shownTrack.track && <span className="pill">Track {shownTrack.track}</span>}
                  </div>
                  <div className="player-file hint" title={shownTrack.fileName}>
                    {shownTrack.fileName}
                  </div>
                </>
              ) : (
                <div className="player-artist">Add files or a folder, or drop audio files here.</div>
              )}
              {state.error && (
                <div className="inline-err" role="alert">
                  <span>{state.error}</span>
                </div>
              )}
            </div>
          </div>
          <div className="panel player-controls">
            <div className="player-transport">
              <button
                type="button"
                className="icon-btn player-skip"
                aria-label="Previous track"
                title="Previous track"
                disabled={!track}
                onClick={() => player.previous()}
              >
                <PrevIcon />
              </button>
              <button
                type="button"
                className="btn primary player-play"
                aria-label={state.playing ? "Pause" : "Play"}
                title={state.playing ? "Pause (Space)" : "Play (Space)"}
                disabled={!track && state.queue.length === 0}
                onClick={() => (state.playing ? player.pause() : player.play())}
              >
                {state.playing ? <PauseIcon /> : <PlayIcon />}
                {state.playing ? "Pause" : "Play"}
              </button>
              <button
                type="button"
                className="icon-btn player-skip"
                aria-label="Next track"
                title="Next track"
                disabled={!track}
                onClick={() => player.next()}
              >
                <NextIcon />
              </button>
              {state.buffering && (
                <span className="player-status" role="status">
                  {state.bufferingProgress !== null ? `Buffering… ${Math.round(state.bufferingProgress * 100)}%` : "Buffering…"}
                </span>
              )}
            </div>
            <div className="player-modes">
              <button
                type="button"
                className={"btn small player-mode" + (state.shuffle ? " on" : "")}
                aria-pressed={state.shuffle}
                aria-label="Shuffle"
                title="Shuffle the queue"
                onClick={() => player.setShuffle(!state.shuffle)}
              >
                <ShuffleIcon />
                Shuffle
              </button>
              <button
                type="button"
                className={"btn small player-mode" + (state.repeat !== "off" ? " on" : "")}
                aria-pressed={state.repeat !== "off"}
                aria-label={repeatLabel}
                title={repeatLabel}
                onClick={cycleRepeat}
              >
                <RepeatIcon one={state.repeat === "one"} />
                {state.repeat === "off" ? "Repeat" : state.repeat === "all" ? "Repeat all" : "Repeat one"}
              </button>
            </div>
            <div className="player-seek">
              <input
                type="range"
                className="player-seek-slider"
                aria-label="Seek"
                min={0}
                max={duration !== null ? Math.max(0.1, duration) : 0.1}
                step={0.1}
                value={duration !== null ? shownPosition : 0}
                disabled={!track || duration === null}
                aria-valuetext={formatTrackTime(shownPosition, duration)}
                onChange={(e) => {
                  if (!track || duration === null) return;
                  const value = Number(e.target.value);
                  setSeeking(value);
                  player.seek(value);
                }}
                onPointerUp={() => setSeeking(null)}
                onTouchEnd={() => setSeeking(null)}
                onKeyUp={() => setSeeking(null)}
                onBlur={() => setSeeking(null)}
              />
              <span className="mono player-time" aria-live="off">
                {formatTrackTime(shownPosition, duration)}
              </span>
            </div>
          </div>
          <Preprocess player={player} state={state} />
        </div>
        <div className="panel player-queue" aria-labelledby="player-queue-title">
          <div className="panel-title">
            <h2 id="player-queue-title">Queue</h2>
            <span className="hint">{state.queue.length === 0 ? "Empty" : `${state.queue.length} ${state.queue.length === 1 ? "track" : "tracks"}`}</span>
            {state.queue.length > 0 && (
              <button type="button" className="btn small" title="Clear the queue" onClick={() => player.remove()}>
                Clear
              </button>
            )}
          </div>
          {state.queue.length === 0 ? (
            <p className="hint player-empty">No tracks yet. Add files or a folder, or drop them on this page.</p>
          ) : (
            <ol className="player-queue-list">
              {state.queue.map((item, i) => {
                const current = i === state.index;
                const title = trackTitle(item);
                return (
                  <li
                    key={`${item.path}:${i}`}
                    className={"player-queue-item" + (current ? " current" : "") + (dragIndex === i ? " dragging" : "")}
                    draggable
                    onDragStart={(e) => {
                      setDragIndex(i);
                      e.dataTransfer.effectAllowed = "move";
                      e.dataTransfer.setData("text/plain", String(i));
                    }}
                    onDragEnd={() => setDragIndex(null)}
                    onDragOver={(e) => {
                      if (dragIndex === null || dragIndex === i) return;
                      e.preventDefault();
                      e.stopPropagation();
                      e.dataTransfer.dropEffect = "move";
                    }}
                    onDrop={(e) => {
                      if (dragIndex === null) return;
                      e.preventDefault();
                      e.stopPropagation();
                      player.move(dragIndex, i);
                      setDragIndex(null);
                    }}
                  >
                    <button
                      type="button"
                      className="player-queue-main"
                      aria-current={current ? "true" : undefined}
                      title={item.fileName}
                      onClick={() => player.playIndex(i)}
                    >
                      <span className="player-queue-index mono">{item.track ?? String(i + 1).padStart(2, "0")}</span>
                      <span className="player-queue-art">
                        {item.coverUrl ? <img src={item.coverUrl} alt="" /> : <span aria-hidden="true">♪</span>}
                      </span>
                      <span className="player-queue-text">
                        <span className="player-queue-title">{title}</span>
                        <span className="player-queue-sub">{[item.artist, formatLine(item)].filter(Boolean).join(" / ")}</span>
                      </span>
                      <span className="player-queue-dur mono">{trackDuration(item)}</span>
                    </button>
                    <div className="player-queue-actions">
                      <button
                        type="button"
                        className="icon-btn"
                        aria-label={`Move ${title} up`}
                        title="Move up"
                        disabled={i === 0}
                        onClick={() => player.move(i, i - 1)}
                      >
                        <svg className="i" viewBox="0 0 24 24" aria-hidden="true">
                          <path d="m6 15 6-6 6 6" />
                        </svg>
                      </button>
                      <button
                        type="button"
                        className="icon-btn"
                        aria-label={`Move ${title} down`}
                        title="Move down"
                        disabled={i === state.queue.length - 1}
                        onClick={() => player.move(i, i + 1)}
                      >
                        <svg className="i" viewBox="0 0 24 24" aria-hidden="true">
                          <path d="m6 9 6 6 6-6" />
                        </svg>
                      </button>
                      <button
                        type="button"
                        className="icon-btn"
                        aria-label={`Remove ${title}`}
                        title="Remove"
                        onClick={() => player.remove(i)}
                      >
                        <Trash />
                      </button>
                    </div>
                    {current && state.error && (
                      <div className="inline-err player-queue-error" role="alert">
                        <span>{state.error}</span>
                      </div>
                    )}
                  </li>
                );
              })}
            </ol>
          )}
        </div>
      </div>
    </section>
  );
}
