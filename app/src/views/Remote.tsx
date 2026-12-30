// Remote: the tray popup's level, mute and now playing, plus the global
// preset, the A/B side and the DSP or Bypass state. It is a page like the
// others (view "remote"), opened from the drawer in the compact and medium
// layouts, and the home page of a phone browser (store/mainView.ts). Every
// other page opens from the drawer at full width.
//
// The level writes through the same guarded gestures as the top bar and the
// tray popup (`useVolumeModel`). On a touch screen a stray tap must never
// jump the level, so the slider here moves only when dragged from its thumb.

import { useEffect, useRef } from "react";
import { fmtDb } from "../lib/format";
import { clipMarks } from "../lib/volume/volumeSettings";
import { verdict } from "../lib/passthrough";
import { keyStepDb, quantiseDb, type Taper } from "../lib/volume/taper";
import { AbSwitch, MenuButton, useVolumeModel, VolumeModeTag } from "../components/TopBar";
import { HeldHeadroomTag } from "../components/HeldHeadroom";
import { PresetControl } from "../components/PresetMenu";
import type { SliderMark } from "../components/FineSlider";
import { Speaker } from "../components/Icons";
import { dragTravel, thumbGrab } from "../lib/touch/sliderPointer";
import { type VolumeGesture } from "../store/slices/volume";
import { store, useApp } from "../store/store";
import { isEngineUi } from "../lib/engineUi";

export interface ThumbSliderProps {
  id?: string;
  label: string;
  /** dB, or null while unknown (no thumb, nothing to move). */
  value: number | null;
  taper: Taper;
  disabled?: boolean;
  /** The accessible value text. */
  text: string;
  title?: string;
  marks?: SliderMark[];
  /** Begins a gesture from what is shown now; null: nothing to change from. */
  onBegin: () => unknown;
  onChange: (db: number, mode: "drag" | "commit", gesture: unknown) => boolean | void;
  className?: string;
}

/**
 * A dB slider for touch: dragging the thumb moves it in 0.1 dB, arrows step
 * like the desktop slider (0.5 dB, Shift 0.1, Alt 0.01, Page Up/Down 6 dB).
 * Presses beside the thumb are ignored and left to the page, so a scroll or
 * a stray tap on the track never changes the level.
 */
export function ThumbSlider(props: ThumbSliderProps) {
  const { id, label, taper, text, title } = props;
  const known = props.value !== null;
  const value = props.value ?? taper.max;
  const disabled = (props.disabled ?? false) || !known;
  const track = useRef<HTMLDivElement>(null);
  const drag = useRef<{ pointer: number; grab: number; gesture: unknown; last: number } | null>(null);
  const now = useRef(props);
  now.current = props;

  // A gesture never outlives the slider: end it with what it last showed.
  useEffect(
    () => () => {
      const d = drag.current;
      drag.current = null;
      if (d) now.current.onChange(d.last, "commit", d.gesture);
    },
    [],
  );

  const rect = () => track.current!.getBoundingClientRect();

  const onPointerDown = (e: React.PointerEvent<HTMLDivElement>) => {
    if (disabled || e.button !== 0 || drag.current) return;
    const r = rect();
    const grab = thumbGrab(e.clientX, r.left + taper.pos(value) * r.width);
    if (grab === null) return;
    e.preventDefault();
    e.currentTarget.focus();
    const g = props.onBegin();
    if (g === null) return;
    drag.current = { pointer: e.pointerId, grab, gesture: g, last: value };
    e.currentTarget.setPointerCapture(e.pointerId);
  };

  const onPointerMove = (e: React.PointerEvent<HTMLDivElement>) => {
    const d = drag.current;
    if (!d || d.pointer !== e.pointerId) return;
    const r = rect();
    const db = quantiseDb(taper.db(dragTravel(e.clientX, d.grab, r.left, r.width)), taper);
    if (db === d.last) return;
    d.last = db;
    if (props.onChange(db, "drag", d.gesture) === false) drag.current = null;
  };

  const endDrag = (e: React.PointerEvent<HTMLDivElement>) => {
    const d = drag.current;
    if (!d || d.pointer !== e.pointerId) return;
    drag.current = null;
    props.onChange(d.last, "commit", d.gesture);
  };

  const onKeyDown = (e: React.KeyboardEvent<HTMLDivElement>) => {
    if (disabled) return;
    const db = keyStepDb(e.key, e.shiftKey, value, taper, e.altKey);
    if (db === null) return;
    e.preventDefault();
    if (db === value) return;
    const g = props.onBegin();
    if (g !== null) props.onChange(db, "commit", g);
  };

  const pct = Math.max(0, Math.min(100, taper.pos(value) * 100));
  return (
    <div
      id={id}
      className={"thumb-slider" + (props.className ? " " + props.className : "")}
      role="slider"
      tabIndex={disabled ? -1 : 0}
      aria-label={label}
      aria-orientation="horizontal"
      aria-valuemin={taper.min}
      aria-valuemax={taper.max}
      aria-valuenow={known ? Math.round(value * 100) / 100 : undefined}
      aria-valuetext={text}
      aria-disabled={disabled || undefined}
      title={title}
      onPointerDown={onPointerDown}
      onPointerMove={onPointerMove}
      onPointerUp={endDrag}
      onPointerCancel={endDrag}
      onLostPointerCapture={endDrag}
      onKeyDown={onKeyDown}
    >
      <div className="fine-track" ref={track}>
        {props.marks?.map((m) => {
          const left = `${Math.max(0, Math.min(100, taper.pos(m.db) * 100))}%`;
          return (
            <span key={m.db}>
              {m.over && <span className="fine-over" style={{ left }} aria-hidden="true" />}
              <span className="fine-mark" title={m.title} style={{ left }} />
            </span>
          );
        })}
        {known && (
          <>
            <span className="fine-fill" style={{ left: 0, width: `${pct}%` }} />
            <span className="thumb-knob" style={{ left: `${pct}%` }} aria-hidden="true" />
          </>
        )}
      </div>
    </div>
  );
}

/** The level as a thumb-only slider, wired to the guarded volume gestures. */
export function LevelSlider({ id, className }: { id: string; className?: string }) {
  const { st, vs, v, epoch, begin, off, title, volTaper, volText } = useVolumeModel();
  return (
    <ThumbSlider
      key={`${id}-${epoch}`}
      id={id}
      className={className}
      label="Volume"
      value={v && vs ? v.volume_db : null}
      taper={volTaper}
      disabled={off}
      text={volText}
      title={off ? title : "Drag the thumb to change the level"}
      marks={clipMarks(vs)}
      onBegin={begin}
      onChange={(db, mode, g) => st.setVolume({ volume_db: db }, mode, g as VolumeGesture | null)}
    />
  );
}

/** The mute button, 44 px on a phone. */
export function MuteButton() {
  const { st, vs, v, begin, title } = useVolumeModel();
  return (
    <button
      className="icon-btn mute"
      aria-pressed={!!v?.muted}
      aria-label="Mute"
      title={!v || !vs ? title : v.muted ? "Unmute" : "Mute"}
      disabled={!v || !vs}
      onClick={() => v && st.setVolume({ muted: !v.muted }, "commit", begin())}
    >
      <Speaker muted={!!v?.muted} />
    </button>
  );
}

function nowPlayingText(np: { player: string; artist?: string | null; title?: string | null } | null): string | null {
  if (!np || !(np.title || np.artist)) return null;
  return [np.artist, np.title].filter(Boolean).join(" / ");
}

/** DSP on (the chain runs) or Bypass (straight to the DAC), and whether the Direct sink plays. */
function Processing() {
  const st = store();
  const bypass = useApp((s) => (s.config ? !s.config.dsp_enabled : false));
  const direct = useApp((s) => s.status?.active_sink === "direct");
  return (
    <div className="remote-row">
      <span className="remote-label" id="remote-proc">
        Processing
      </span>
      <div className="seg" role="group" aria-labelledby="remote-proc">
        <button aria-pressed={!bypass} onClick={() => bypass && st.setBypass(false)} title="Run the signal path">
          DSP
        </button>
        <button aria-pressed={bypass} onClick={() => !bypass && st.setBypass(true)} title="Send audio straight to the DAC, untouched">
          Bypass
        </button>
      </div>
      {direct && <p className="remote-note">Playing through Direct: the signal path is not used.</p>}
      {!direct && bypass && <p className="remote-note">Bypass is on: all stages are skipped.</p>}
    </div>
  );
}

export function Remote() {
  const status = useApp((s) => s.status);
  const streams = useApp((s) => s.streams);
  const np = useApp((s) => s.nowPlaying);
  const { vs, v, bitPerfect, volText } = useVolumeModel();
  const browser = isEngineUi(useApp((s) => s.transport));
  const verdictNow = verdict(status?.passthrough, streams);
  const npText = nowPlayingText(np);
  const ceiling = vs?.ceiling_db ?? null;
  return (
    <section className="remote" aria-label="Remote">
      {/* Two columns on a landscape phone (narrow.css); one column otherwise. */}
      <div className="remote-col">
        <div className="remote-np-row">
          <div className="remote-np" title={npText ?? undefined}>
            {npText ?? (status?.state === "playing" ? "Playing" : "")}
          </div>
          {status && (browser ? (
            <span className="badge warn" title="The browser mixes audio before it reaches the output device, so the output is not bit-perfect.">
              Browser output, not bit-perfect
            </span>
          ) : (
            <span className={"badge " + verdictNow.kind} title={[verdictNow.summary, ...verdictNow.reasons].join(" / ")}>
              {verdictNow.label}
            </span>
          ))}
        </div>
        <div className={"remote-level" + (v?.muted ? " muted" : "")}>
          <div className="remote-level-head ctl">
            <output htmlFor="remote-vol" className="remote-db" aria-live="off">
              {volText}
            </output>
            <span className="spacer" />
            <VolumeModeTag vs={vs} v={v} bitPerfect={bitPerfect} />
            {!bitPerfect && <HeldHeadroomTag />}
            <MuteButton />
          </div>
          <LevelSlider id="remote-vol" />
          {ceiling !== null && (
            <div className="remote-cap" title="The volume ceiling (Device → Volume): the loudest the volume can go, from any source">
              Ceiling {fmtDb(ceiling, 1, false)} dB
            </div>
          )}
        </div>
      </div>
      <div className="remote-col">
        <div className="remote-row">
          <span className="remote-label">Preset</span>
          <PresetControl />
        </div>
        <div className="remote-row">
          <span className="remote-label">A/B side</span>
          <AbSwitch />
        </div>
        <Processing />
      </div>
    </section>
  );
}

/**
 * The compact top bar, one row on every page: the menu button, and the level
 * with its dB readout and mute. On Remote, which shows the level large, the
 * bar names the app instead.
 */
export function CompactTopBar({ drawerOpen, onMenu, menuRef }: { drawerOpen: boolean; onMenu: () => void; menuRef: React.RefObject<HTMLButtonElement | null> }) {
  const { volText } = useVolumeModel();
  const remote = useApp((s) => s.view === "remote");
  return (
    <header className="top compact-top">
      <MenuButton open={drawerOpen} onClick={onMenu} buttonRef={menuRef} />
      {remote ? (
        <span className="compact-title">Audivane DSP</span>
      ) : (
        <>
          <LevelSlider id="compact-vol" className="compact-level" />
          <output htmlFor="compact-vol" className="compact-db">
            {volText}
          </output>
          <MuteButton />
        </>
      )}
    </header>
  );
}
