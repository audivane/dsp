// A plain range slider that commits once: on release, key-up or a pause in
// the mouse wheel. While it moves it keeps a local draft (reported through
// `onDraft` so a field next to it can show the moving value). After a commit
// it keeps showing the committed value until the edit has landed (the
// promise `onCommit` returns settles, or `value` reaches it), so a slow edit
// never shows the old value in between. Touch in the compact and medium
// layouts moves it only by a drag that starts on the thumb
// (`lib/touch/sliderPointer.ts`).

import { useEffect, useRef, useState } from "react";
import { RangeTouch } from "../lib/touch/sliderPointer";
import { WHEEL_HINT, WHEEL_IDLE_MS, WheelAccumulator, attachSliderWheelGate, wheelNotchPx, wheelDirection } from "./sliderWheel";
import { stepValue } from "./valueSliderKeys";
import "../styles/touch.css";

/** How long a committed value stays shown when `onCommit` returns no promise and `value` never reaches it, ms. */
const HOLD_FALLBACK_MS = 3000;

export interface StepRange {
  min: number;
  max: number;
  step: number;
}

export function StepSlider({
  value,
  onCommit,
  onDraft,
  label,
  range,
  format,
  showValue = false,
  disabled = false,
  className,
  id,
}: {
  value: number;
  onCommit: (v: number) => void | Promise<unknown>;
  onDraft?: (v: number | null) => void;
  label: string;
  range: StepRange;
  /** The readout and the screen-reader value, e.g. "3.0 dB". */
  format: (v: number) => string;
  showValue?: boolean;
  disabled?: boolean;
  className?: string;
  id?: string;
}) {
  const [draft, setDraftState] = useState<number | null>(null);
  const [held, setHeldState] = useState<number | null>(null);
  const heldRef = useRef<number | null>(null);
  const commitSeq = useRef(0);
  const inputRef = useRef<HTMLInputElement>(null);
  const lastRef = useRef<number | null>(null);
  const wheelTimer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const wheelAcc = useRef(new WheelAccumulator());
  const touch = useRef(new RangeTouch());
  const now = useRef({ value, onCommit, onDraft, range, disabled });
  now.current = { value, onCommit, onDraft, range, disabled };
  const setDraft = (v: number | null) => {
    setDraftState(v);
    now.current.onDraft?.(v);
  };
  const setDraftRef = useRef(setDraft);
  setDraftRef.current = setDraft;
  const setHeld = (v: number | null) => {
    heldRef.current = v;
    setHeldState(v);
  };
  /** Commit `v` and show it until that edit has landed (the latest commit only). */
  const commit = (v: number) => {
    const my = ++commitSeq.current;
    setHeld(v);
    const release = () => {
      if (commitSeq.current === my) setHeld(null);
    };
    const r = now.current.onCommit(v);
    if (r && typeof (r as Promise<unknown>).then === "function") (r as Promise<unknown>).then(release, release);
    else setTimeout(release, HOLD_FALLBACK_MS);
  };
  const commitRef = useRef(commit);
  commitRef.current = commit;
  // The config caught up: show it again.
  useEffect(() => {
    if (heldRef.current !== null && value === heldRef.current) {
      commitSeq.current++;
      setHeld(null);
    }
  }, [value]);

  useEffect(() => {
    const el = inputRef.current;
    if (!el) return;
    const gate = attachSliderWheelGate(el);
    const onWheel = (e: WheelEvent) => {
      if (e.ctrlKey || now.current.disabled) return;
      const dir = wheelDirection(wheelNotchPx(e));
      if (dir === 0) return;
      const ts = performance.now();
      if (!gate.canTakeWheel(ts)) {
        wheelAcc.current.reset();
        return;
      }
      const r = now.current.range;
      const cur = lastRef.current ?? heldRef.current ?? now.current.value;
      if (stepValue(dir, cur, r) === cur) {
        wheelAcc.current.reset();
        return;
      }
      const { steps } = wheelAcc.current.pushPx(wheelNotchPx(e), ts);
      if (steps === 0) return;
      const next = stepValue(steps, cur, r);
      if (next === cur) return;
      e.preventDefault();
      lastRef.current = next;
      setDraftRef.current(next);
      if (wheelTimer.current) clearTimeout(wheelTimer.current);
      wheelTimer.current = setTimeout(() => {
        wheelTimer.current = null;
        const finalV = lastRef.current;
        lastRef.current = null;
        setDraftRef.current(null);
        if (finalV !== null && finalV !== (heldRef.current ?? now.current.value)) commitRef.current(finalV);
      }, WHEEL_IDLE_MS);
    };
    el.addEventListener("wheel", onWheel, { passive: false });
    return () => {
      el.removeEventListener("wheel", onWheel);
      gate.dispose();
      if (wheelTimer.current) {
        clearTimeout(wheelTimer.current);
        wheelTimer.current = null;
        const finalV = lastRef.current;
        lastRef.current = null;
        if (finalV !== null && finalV !== (heldRef.current ?? now.current.value)) void now.current.onCommit(finalV);
      }
    };
  }, []);

  const v = draft ?? held ?? value;
  const finish = () => {
    if (wheelTimer.current) {
      clearTimeout(wheelTimer.current);
      wheelTimer.current = null;
    }
    const finalV = lastRef.current ?? draft;
    lastRef.current = null;
    if (finalV !== null && finalV !== (held ?? value)) commit(finalV);
    if (draft !== null) setDraft(null);
  };
  /** A value from the slider itself (native or touch). */
  const slide = (next: number) => {
    if (wheelTimer.current) {
      clearTimeout(wheelTimer.current);
      wheelTimer.current = null;
    }
    lastRef.current = next;
    setDraft(next);
  };
  const span = range.max - range.min;
  return (
    <div className={className}>
      <input
        ref={inputRef}
        id={id}
        type="range"
        min={range.min}
        max={range.max}
        step={range.step}
        value={v}
        disabled={disabled}
        aria-label={label}
        aria-valuetext={format(v)}
        title={WHEEL_HINT}
        onPointerDown={(e) => {
          const at = span > 0 ? (Math.max(range.min, Math.min(range.max, v)) - range.min) / span : 0;
          const kind = disabled ? "other" : touch.current.down(e, e.currentTarget.getBoundingClientRect(), at);
          if (kind === "miss") return;
          if (kind === "grab") {
            // No compatibility mouse events: the browser's own slider
            // would jump to the press.
            e.preventDefault();
            e.currentTarget.setPointerCapture(e.pointerId);
          }
          e.currentTarget.focus();
        }}
        onPointerMove={(e) => {
          const at = touch.current.move(e);
          if (at === null) return;
          const raw = range.min + at * span;
          const q = Math.round((raw - range.min) / range.step) * range.step + range.min;
          const next = Number(Math.max(range.min, Math.min(range.max, q)).toFixed(6));
          if (next !== (lastRef.current ?? v)) slide(next);
        }}
        onPointerCancel={(e) => {
          if (touch.current.end(e)) finish();
        }}
        onLostPointerCapture={(e) => {
          if (touch.current.end(e)) finish();
        }}
        onChange={(e) => {
          // A touch moves the slider through `onPointerMove` only.
          if (touch.current.owns()) return;
          slide(Number(e.target.value));
        }}
        onPointerUp={(e) => {
          touch.current.end(e);
          finish();
        }}
        onKeyDown={() => touch.current.release()}
        onKeyUp={finish}
      />
      {showValue && <output>{format(v)}</output>}
    </div>
  );
}
