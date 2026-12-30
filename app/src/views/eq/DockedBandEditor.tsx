// The band editor docked in the page flow under an EQ graph, at full width:
// the compact and medium layouts' answer to the floating editor
// (BandEditor.tsx), which covers the graph and clips its fields on a phone.
// Type as a select; frequency, gain (where the type has one) and Q as
// number fields with step buttons; power, delete and close. Takes its band
// and edits as props, so the stem editor can reuse it.

import type { FocusEvent } from "react";
import type { Band } from "../../api/types";
import { isGainless } from "../../lib/eq/eqmath";
import { clamp, minus } from "../../lib/format";
import { NumberInput } from "../../components/NumberInput";
import { Close, FILTER_TYPES, Power, Trash } from "../../components/Icons";
import { bandColor } from "./eqColors";
import type { BandEditorLimits } from "./BandEditor";

const fmtF = (v: number) => (v < 100 ? String(Math.round(v * 10) / 10) : String(Math.round(v)));
const fmtG = (v: number) => minus(v.toFixed(1));
const fmtQ = (v: number) => v.toFixed(2);
const roundF = (f: number) => (f < 100 ? Math.round(f * 10) / 10 : Math.round(f));

/** One step button press: a twelfth of an octave, 0.5 dB, or Q by 10 percent. */
export function stepFreq(f: number, dir: 1 | -1, limits: BandEditorLimits): number {
  return roundF(clamp(f * Math.pow(2, dir / 12), limits.freq[0], limits.freq[1]));
}
function stepGain(g: number, dir: 1 | -1, limits: BandEditorLimits): number {
  const next = Math.round((Math.round(g * 2) / 2 + dir * 0.5) * 10) / 10;
  // Off the half-dB grid, the first step lands on it in its direction.
  const onGrid = Math.abs(g * 2 - Math.round(g * 2)) < 1e-6;
  const v = onGrid ? next : (dir > 0 ? Math.ceil(g * 2) : Math.floor(g * 2)) / 2;
  return clamp(v, -limits.typedGain, limits.typedGain);
}
export function stepQ(q: number, dir: 1 | -1, limits: BandEditorLimits): number {
  return Math.round(clamp(dir > 0 ? q * 1.1 : q / 1.1, limits.q[0], limits.q[1]) * 100) / 100;
}

/**
 * How far to scroll a scroller (visible from `viewTop` to `viewBottom`) so
 * the editor (`ed`) shows: positive scrolls down, zero when it already
 * shows. Scrolling down stops before the graph's top (`graphTop`) leaves
 * the view; an editor above the view comes down to its top.
 */
function dockScrollDelta(ed: { top: number; bottom: number }, graphTop: number, viewTop: number, viewBottom: number): number {
  if (ed.top < viewTop) return ed.top - viewTop;
  if (ed.bottom <= viewBottom) return 0;
  return Math.max(0, Math.min(ed.bottom - viewBottom, graphTop - viewTop));
}

/** The nearest ancestor that scrolls vertically, or the document's scroller. */
function scrollerOf(el: HTMLElement): HTMLElement {
  for (let p = el.parentElement; p; p = p.parentElement) {
    const oy = getComputedStyle(p).overflowY;
    if ((oy === "auto" || oy === "scroll") && p.scrollHeight > p.clientHeight) return p;
  }
  return (document.scrollingElement as HTMLElement | null) ?? document.documentElement;
}

/**
 * Bring the docked editor `el` (just under the graph `graph`) into view, as
 * far as the graph allows. For a band picked in the list: a band picked on
 * the graph never scrolls the page under the finger.
 */
export function revealDockedEditor(el: HTMLElement, graph: HTMLElement) {
  const sc = scrollerOf(el);
  const doc = sc === document.scrollingElement || sc === document.documentElement;
  const view = doc ? { top: 0, bottom: window.innerHeight } : sc.getBoundingClientRect();
  const dy = dockScrollDelta(el.getBoundingClientRect(), graph.getBoundingClientRect().top, view.top, view.bottom);
  if (dy !== 0) sc.scrollBy({ top: dy, behavior: "smooth" });
}

/** Keep a focused field above the on-screen keyboard (the visual viewport). */
function keepAboveKeyboard(el: HTMLElement) {
  const vv = window.visualViewport;
  const check = () => {
    if (document.activeElement !== el) return;
    const r = el.getBoundingClientRect();
    const top = vv ? vv.offsetTop : 0;
    const bottom = vv ? vv.offsetTop + vv.height : window.innerHeight;
    if (r.top < top + 8 || r.bottom > bottom - 8) el.scrollIntoView({ block: "center", inline: "nearest" });
  };
  check();
  if (!vv) return;
  // The keyboard opens after the focus: check again when the viewport shrinks.
  const onResize = () => check();
  vv.addEventListener("resize", onResize);
  setTimeout(() => vv.removeEventListener("resize", onResize), 1000);
}

function Stepper({
  label,
  unit,
  value,
  format,
  disabled,
  onCommit,
  onStep,
  nudge,
}: {
  label: string;
  unit?: string;
  value: number;
  format: (v: number) => string;
  disabled?: boolean;
  onCommit: (v: number) => void;
  onStep: (dir: 1 | -1) => void;
  nudge: { step?: number; min?: number; max?: number };
}) {
  return (
    <div className={"dock-field" + (disabled ? " disabled" : "")} role="group" aria-label={label}>
      <span className="lbl" aria-hidden="true">
        {label}
      </span>
      <div className="dock-step">
        <button type="button" className="dock-btn" aria-label={`Lower ${label.toLowerCase()}`} disabled={disabled} onClick={() => onStep(-1)}>
          {minus("-")}
        </button>
        <label className="dock-input">
          <NumberInput aria-label={unit ? `${label} in ${unit}` : label} value={value} format={format} disabled={disabled} onCommit={onCommit} {...nudge} />
          {unit && <span className="unit">{unit}</span>}
        </label>
        <button type="button" className="dock-btn" aria-label={`Raise ${label.toLowerCase()}`} disabled={disabled} onClick={() => onStep(1)}>
          +
        </button>
      </div>
    </div>
  );
}

export function DockedBandEditor({
  band,
  index,
  channelNote,
  limits,
  onChange,
  onDelete,
  onClose,
}: {
  band: Band;
  index: number;
  /** Text after "Band n" (" · L"). */
  channelNote: string;
  limits: BandEditorLimits;
  onChange: (patch: Partial<Band>) => void;
  onDelete: () => void;
  onClose: () => void;
}) {
  const gl = isGainless(band.kind);
  const set = onChange;

  const onFocus = (e: FocusEvent<HTMLDivElement>) => {
    const t = e.target;
    if (t instanceof HTMLInputElement || t instanceof HTMLSelectElement) keepAboveKeyboard(t);
  };

  return (
    <div className="dock-editor" role="group" aria-label={`Band ${index + 1} editor`} onFocus={onFocus}>
      <div className="dock-top">
        <span className="ed-num">
          <i style={{ background: bandColor(index) }} />
          <span>
            Band {index + 1}
            {channelNote}
          </span>
        </span>
        <label className="dock-type">
          <span className="sr-only">Filter type</span>
          <select
            aria-label="Filter type"
            value={band.kind}
            onChange={(e) => {
              const kind = e.target.value as Band["kind"];
              const patch: Partial<Band> = { kind };
              if ((kind === "low_pass" || kind === "high_pass") && !(band.kind === "low_pass" || band.kind === "high_pass")) patch.q = 0.71;
              set(patch);
            }}
          >
            {FILTER_TYPES.map((t) => (
              <option key={t.kind} value={t.kind}>
                {t.label}
              </option>
            ))}
          </select>
        </label>
        <div className="dock-tools">
          <button className="pwr" aria-pressed={band.enabled} aria-label={`Band ${index + 1} on`} title={band.enabled ? "Turn band off" : "Turn band on"} onClick={() => set({ enabled: !band.enabled })}>
            <Power />
          </button>
          <button className="icon-btn" aria-label="Delete band" title="Delete band" onClick={onDelete}>
            <Trash />
          </button>
          <button className="icon-btn" aria-label="Close editor" title="Close" onClick={onClose}>
            <Close />
          </button>
        </div>
      </div>
      <div className="dock-fields">
        <Stepper
          label="Freq"
          unit="Hz"
          value={band.freq_hz}
          format={fmtF}
          nudge={{ min: limits.freq[0], max: limits.freq[1] }}
          onCommit={(v) => set({ freq_hz: clamp(v, limits.freq[0], limits.freq[1]) })}
          onStep={(d) => set({ freq_hz: stepFreq(band.freq_hz, d, limits) })}
        />
        {!gl && (
          <Stepper
            label="Gain"
            unit="dB"
            value={band.gain_db}
            format={fmtG}
            nudge={{ step: 0.5, min: -limits.typedGain, max: limits.typedGain }}
            onCommit={(v) => set({ gain_db: Math.round(clamp(v, -limits.typedGain, limits.typedGain) * 10) / 10 })}
            onStep={(d) => set({ gain_db: stepGain(band.gain_db, d, limits) })}
          />
        )}
        <Stepper
          label="Q"
          value={band.q}
          format={fmtQ}
          nudge={{ min: limits.q[0], max: limits.q[1] }}
          onCommit={(v) => set({ q: Math.round(clamp(v, limits.q[0], limits.q[1]) * 100) / 100 })}
          onStep={(d) => set({ q: stepQ(band.q, d, limits) })}
        />
      </div>
    </div>
  );
}
