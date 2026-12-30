// One channel strip of the Stems console: the stem's name in its colour,
// chips for its Stereo, EQ and Dynamics sections, a vertical fader beside
// its level meter, and Mute and Solo.

import { useEffect, useRef, useState, type CSSProperties } from "react";
import type { StemName } from "../../api/types";
import { isTauri } from "../../api/tauri";
import { demoStemFrame } from "../../api/mock/stems";
import { parseNumber } from "../../lib/format";
import { STEM_GAIN, clampGain } from "../../lib/stems";
import { THUMB_REACH_PX, usesTouchRules } from "../../lib/touch/sliderPointer";
import { store } from "../../store/store";
import { Hint } from "../../components/Hint";
import { Chevron, DynIcon, EqIcon, Headphones, Speaker, StereoIcon } from "../../components/Icons";

export type StemTab = "stereo" | "eq" | "dynamics";
export type StripId = StemName | "residual";

const METER_FLOOR = -48;
const FADER_TICKS = [6, 0, -6, -12, -18, -24];
const METER_TICKS = [0, -6, -12, -24, -36, -48];
/** Meter release, dB a second, and how long the peak mark holds. */
const FALL_DB_S = 26;
const HOLD_MS = 1200;

const faderPos = (db: number) => (STEM_GAIN.max - db) / (STEM_GAIN.max - STEM_GAIN.min);
const meterPos = (db: number) => Math.min(1, Math.max(0, db / METER_FLOOR));
const fmtFader = (db: number) => (db === 0 ? "0.0" : `${db > 0 ? "+" : "−"}${Math.abs(db).toFixed(1)}`);

/** The browser demo's level source: the engine reports no per-stem levels, so the real app shows none. */
export const DEMO_METERS = !isTauri();

/** Runs `tick` with the demo frame for `id` about 30 times a second. */
export function useDemoFrame(id: StripId, tick: (f: { peak: number; gr: number } | null, dt: number) => void) {
  const fn = useRef(tick);
  fn.current = tick;
  useEffect(() => {
    if (!DEMO_METERS) return;
    let raf = 0;
    let last = performance.now();
    const loop = (t: number) => {
      raf = requestAnimationFrame(loop);
      if (t - last < 30) return;
      const dt = (t - last) / 1000;
      last = t;
      const st = store();
      const s = st.getState().status?.stems;
      const playing = !!s && (s.state === "active" || s.state === "fallback");
      fn.current(demoStemFrame(st.stemsConfig(), playing, t / 1000)[id] ?? null, dt);
    };
    raf = requestAnimationFrame(loop);
    return () => cancelAnimationFrame(raf);
  }, [id]);
}

function Meter({ id }: { id: StripId }) {
  const bar = useRef<HTMLDivElement>(null);
  const peak = useRef<HTMLDivElement>(null);
  const shown = useRef(-Infinity);
  const hold = useRef({ db: -Infinity, at: 0 });
  useDemoFrame(id, (f, dt) => {
    const v = f?.peak ?? -Infinity;
    shown.current = Math.max(v, shown.current - FALL_DB_S * dt);
    const now = performance.now();
    if (v >= hold.current.db || now - hold.current.at > HOLD_MS) hold.current = { db: v, at: now };
    if (bar.current) bar.current.style.transform = `scaleY(${meterPos(shown.current)})`;
    if (peak.current) {
      const h = hold.current.db;
      peak.current.style.bottom = `${(1 - meterPos(h)) * 100}%`;
      peak.current.style.opacity = Number.isFinite(h) && h > METER_FLOOR ? "1" : "0";
      peak.current.classList.toggle("hot", h > -3);
    }
  });
  if (!DEMO_METERS) return null;
  return (
    <div className="strip-meter" role="presentation" title="Output level of this stem (demo)">
      <div className="strip-meter-track">
        <div className="strip-meter-fill" ref={bar} />
        <div className="strip-meter-peak" ref={peak} />
      </div>
      <div className="strip-meter-scale" aria-hidden>
        {METER_TICKS.map((d) => (
          <span key={d} style={{ top: `${meterPos(d) * 100}%` }}>
            {d === 0 ? "0" : `−${Math.abs(d)}`}
          </span>
        ))}
      </div>
    </div>
  );
}

/**
 * A vertical fader from −24 to +6 dB: drag, wheel, arrow keys (0.5 dB,
 * Shift 0.1), Page Up and Down (3 dB); double-click the cap for 0 dB.
 */
function Fader({ label, value, disabled, onChange, onEnd }: { label: string; value: number; disabled: boolean; onChange: (v: number, mode: "drag" | "commit") => void; onEnd: () => void }) {
  const track = useRef<HTMLDivElement>(null);
  const grab = useRef<{ y: number; v: number; pointer: number } | null>(null);
  const wheelTimer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const cur = useRef({ value, onChange, onEnd, disabled });
  cur.current = { value, onChange, onEnd, disabled };
  const set = (v: number, mode: "drag" | "commit") => onChange(clampGain(Math.round(v * 10) / 10), mode);

  useEffect(() => {
    const el = track.current!;
    const onWheel = (e: WheelEvent) => {
      if (cur.current.disabled) return;
      e.preventDefault();
      const step = e.shiftKey ? 0.1 : 0.5;
      cur.current.onChange(clampGain(Math.round((cur.current.value + (e.deltaY < 0 ? step : -step)) * 10) / 10), "drag");
      if (wheelTimer.current) clearTimeout(wheelTimer.current);
      wheelTimer.current = setTimeout(() => {
        wheelTimer.current = null;
        cur.current.onEnd();
      }, 400);
    };
    el.addEventListener("wheel", onWheel, { passive: false });
    return () => el.removeEventListener("wheel", onWheel);
  }, []);

  const range = STEM_GAIN.max - STEM_GAIN.min;
  const onPointerDown = (e: React.PointerEvent<HTMLDivElement>) => {
    if (disabled || e.button !== 0) return;
    // A finger in the compact and medium layouts moves the fader only from
    // its cap: a touch elsewhere on the track scrolls the page (stems.css)
    // and never jumps the stem's level.
    const touch = usesTouchRules(e.pointerType);
    if (touch) {
      const cap = track.current!.querySelector(".fader-cap")!.getBoundingClientRect();
      if (Math.abs(e.clientY - (cap.top + cap.height / 2)) > THUMB_REACH_PX) return;
    }
    e.preventDefault();
    const r = track.current!.getBoundingClientRect();
    const onCap = touch || (e.target as HTMLElement).classList.contains("fader-cap");
    // A press on the cap moves relative to it; on the track the cap jumps there.
    const v = onCap ? value : STEM_GAIN.max - ((e.clientY - r.top) / r.height) * range;
    grab.current = { y: e.clientY, v, pointer: e.pointerId };
    track.current!.setPointerCapture(e.pointerId);
    track.current!.focus();
    if (!onCap) set(v, "drag");
  };
  const onPointerMove = (e: React.PointerEvent<HTMLDivElement>) => {
    const g = grab.current;
    if (!g) return;
    const h = track.current!.getBoundingClientRect().height;
    const fine = e.shiftKey ? 0.25 : 1;
    set(g.v - ((e.clientY - g.y) / h) * range * fine, "drag");
  };
  const end = () => {
    if (!grab.current) return;
    grab.current = null;
    onEnd();
  };
  const onKeyDown = (e: React.KeyboardEvent) => {
    if (disabled) return;
    const step = e.shiftKey ? 0.1 : 0.5;
    const next =
      e.key === "ArrowUp" || e.key === "ArrowRight"
        ? value + step
        : e.key === "ArrowDown" || e.key === "ArrowLeft"
          ? value - step
          : e.key === "PageUp"
            ? value + 3
            : e.key === "PageDown"
              ? value - 3
              : e.key === "Home"
                ? STEM_GAIN.max
                : e.key === "End"
                  ? STEM_GAIN.min
                  : null;
    if (next === null) return;
    e.preventDefault();
    set(next, "commit");
  };

  return (
    <div className="fader">
      <div className="fader-scale" aria-hidden>
        {FADER_TICKS.map((d) => (
          <span key={d} className={d === 0 ? "zero" : undefined} style={{ top: `${faderPos(d) * 100}%` }}>
            {d > 0 ? `+${d}` : d === 0 ? "0" : `−${Math.abs(d)}`}
          </span>
        ))}
      </div>
      <div
        ref={track}
        className="fader-track"
        role="slider"
        tabIndex={disabled ? -1 : 0}
        aria-label={label}
        aria-valuemin={STEM_GAIN.min}
        aria-valuemax={STEM_GAIN.max}
        aria-valuenow={value}
        aria-valuetext={`${fmtFader(value)} dB`}
        aria-orientation="vertical"
        aria-disabled={disabled || undefined}
        title="Drag or scroll; Shift for fine steps. Double-click the cap for 0 dB."
        onPointerDown={onPointerDown}
        onPointerMove={onPointerMove}
        onPointerUp={end}
        onPointerCancel={end}
        onLostPointerCapture={end}
        onKeyDown={onKeyDown}
        onDoubleClick={(e) => !disabled && (e.target as HTMLElement).classList.contains("fader-cap") && set(0, "commit")}
      >
        <div className="fader-groove" />
        <div className="fader-fill" style={{ top: `${Math.min(faderPos(value), faderPos(0)) * 100}%`, bottom: `${(1 - Math.max(faderPos(value), faderPos(0))) * 100}%` }} />
        <div className="fader-zero" style={{ top: `${faderPos(0) * 100}%` }} />
        <div className="fader-cap" style={{ top: `${faderPos(value) * 100}%` }} />
      </div>
    </div>
  );
}

/** The dB readout under the fader: double-click to type a level. */
function Readout({ value, muted, disabled, onCommit }: { value: number; muted: boolean; disabled: boolean; onCommit: (v: number) => void }) {
  const [text, setText] = useState<string | null>(null);
  if (text !== null)
    return (
      <input
        className="strip-readout editing"
        autoFocus
        value={text}
        aria-label="Level in dB"
        onChange={(e) => setText(e.target.value)}
        onFocus={(e) => e.target.select()}
        onBlur={() => {
          const v = parseNumber(text);
          if (v !== null && Number.isFinite(v)) onCommit(clampGain(Math.round(v * 10) / 10));
          setText(null);
        }}
        onKeyDown={(e) => {
          if (e.key === "Enter") (e.target as HTMLInputElement).blur();
          if (e.key === "Escape") setText(null);
        }}
      />
    );
  return (
    <button className={"strip-readout" + (muted ? " muted" : "")} disabled={disabled} title="Double-click to type a level" onDoubleClick={() => setText(value.toFixed(1))}>
      {muted ? "Muted" : `${fmtFader(value)} dB`}
    </button>
  );
}

const CHIP_ICON: Record<StemTab, (p: { className?: string }) => React.ReactElement> = { stereo: StereoIcon, eq: EqIcon, dynamics: DynIcon };

export interface Chip {
  tab: StemTab;
  label: string;
  /** The one-line summary when the section is active, else null. */
  on: string | null;
  title: string;
}

export function StemStrip({
  id,
  name,
  color,
  gain,
  muted,
  soloed,
  selected,
  disabled,
  chips,
  mixerOnly = false,
  openTab,
  tag,
  title,
  onSelect,
  onChip,
  onGain,
  onEnd,
  onMute,
  onSolo,
}: {
  id: StripId;
  name: string;
  color: string;
  gain: number;
  muted: boolean;
  soloed: boolean;
  selected: boolean;
  disabled: boolean;
  chips: Chip[] | null;
  mixerOnly?: boolean;
  /** The section the editor shows for this strip, when it is the selected one. */
  openTab?: StemTab | null;
  tag: { text: string; warn?: boolean } | null;
  title?: string;
  onSelect?: () => void;
  onChip?: (tab: StemTab) => void;
  onGain: (v: number, mode: "drag" | "commit") => void;
  onEnd: () => void;
  onMute: () => void;
  onSolo?: () => void;
}) {
  const style = { "--stem": color } as CSSProperties;
  return (
    <div
      className={"strip" + (selected ? " selected" : "") + (muted ? " muted" : "") + (onSelect ? " selectable" : "") + (id === "residual" ? " residual" : "")}
      style={style}
      role="group"
      aria-label={name}
      onPointerDown={(e) => {
        if (onSelect && !(e.target as HTMLElement).closest("button, input, select")) onSelect();
      }}
    >
      {onSelect ? (
        <button className="strip-head" aria-pressed={selected} title={title ?? `Edit ${name} below`} onClick={onSelect}>
          <span className="strip-dot" />
          <span className="strip-name">{name}</span>
          {tag && <span className={"strip-tag" + (tag.warn ? " warn" : "")}>{tag.text}</span>}
        </button>
      ) : (
        <div className="strip-head">
          <span className="strip-dot" />
          {title ? (
            <Hint className="strip-name" text={title} name={`About ${name}`}>
              {name}
            </Hint>
          ) : (
            <span className="strip-name">{name}</span>
          )}
          {tag && <span className={"strip-tag" + (tag.warn ? " warn" : "")}>{tag.text}</span>}
        </div>
      )}
      {!mixerOnly && <div className="strip-chips">
        {chips ? (
          chips.map((c) => {
            const Icon = CHIP_ICON[c.tab];
            return (
              <button
                key={c.tab}
                className={"strip-chip" + (c.on ? " on" : "")}
                aria-current={openTab === c.tab ? "true" : undefined}
                aria-label={`${name} ${c.label}: ${c.on ?? "off"}. Open in the editor`}
                title={`${c.on ? `${c.label} on: ${c.title}` : `${c.label} off. ${c.title}`}. Click to edit.`}
                disabled={disabled}
                onClick={() => onChip?.(c.tab)}
              >
                <span className="strip-chip-led" aria-hidden />
                <Icon className="strip-chip-i" />
                <span className="strip-chip-k">{c.label}</span>
                <span className="strip-chip-v">{c.on ?? "Off"}</span>
                <Chevron className="strip-chip-go" />
              </button>
            );
          })
        ) : (
          <p className="strip-note">Gain and mute only</p>
        )}
      </div>}
      <div className="strip-body">
        <Fader label={`${name} level`} value={gain} disabled={disabled} onChange={onGain} onEnd={onEnd} />
        {!mixerOnly && <Meter id={id} />}
      </div>
      <Readout value={gain} muted={muted} disabled={disabled} onCommit={(v) => onGain(v, "commit")} />
      <div className="strip-btns">
        <button className="strip-btn mute" aria-pressed={muted} aria-label={`Mute ${name}`} disabled={disabled} title={muted ? `${name} is muted: click to unmute` : `Mute ${name}`} onClick={onMute}>
          <Speaker muted className="strip-btn-i" />
          Mute
        </button>
        {onSolo ? (
          <button
            className="strip-btn solo"
            aria-pressed={soloed}
            aria-label={`Solo ${name}`}
            disabled={disabled}
            title={soloed ? `${name} is soloed: click to unsolo` : `Hear ${name} alone (solo more stems to add them)`}
            onClick={onSolo}
          >
            <Headphones className="strip-btn-i" />
            Solo
          </button>
        ) : (
          <span className="strip-btn ghost" aria-hidden />
        )}
      </div>
    </div>
  );
}
