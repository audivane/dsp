// The app's number field: type a value (Enter or leaving the field commits,
// Escape restores), or nudge it with the arrow keys or the mouse wheel (Shift
// for fine steps). The wheel acts when the field has focus, or after the
// pointer rests on it without the page scrolling (the sliders' rule, see
// sliderWheel.ts), so scrolling the page past a field never changes it. A run
// of nudges commits once, after a short pause, on Enter or on leaving.

import { useEffect, useRef, useState, type CSSProperties, type RefObject } from "react";
import { parseNumber } from "../lib/format";
import { nudge, type NudgeRule } from "../lib/numberStep";
import { WHEEL_IDLE_MS, WheelAccumulator, attachSliderWheelGate, wheelNotchPx } from "./sliderWheel";

export interface NumberInputProps extends NudgeRule {
  value: number;
  onCommit: (v: number) => void;
  /** How the value shows (default: as is). */
  format?: (v: number) => string;
  /** Typed text to a number (null: not one). Default `parseNumber`. */
  parse?: (text: string) => number | null;
  disabled?: boolean;
  id?: string;
  className?: string;
  style?: CSSProperties;
  title?: string;
  "aria-label"?: string;
  "aria-describedby"?: string;
}

const plain = (v: number) => String(v);

/**
 * Wheel nudges for a number field: whole notches, only when the field may
 * take the wheel (focused, or the pointer rested on it without the page
 * scrolling). Shared by every number field in the app.
 */
export function useWheelNudge(ref: RefObject<HTMLInputElement | null>, onSteps: (dir: 1 | -1, fine: boolean, times: number) => void, disabled: () => boolean) {
  const cb = useRef({ onSteps, disabled });
  cb.current = { onSteps, disabled };
  // The listener must be non-passive to stop the page scrolling, so it is attached by hand.
  useEffect(() => {
    const el = ref.current;
    if (!el) return;
    const gate = attachSliderWheelGate(el);
    const acc = new WheelAccumulator();
    const onWheel = (e: WheelEvent) => {
      if (cb.current.disabled() || e.ctrlKey) return;
      const t = performance.now();
      if (!gate.canTakeWheel(t)) return;
      const { steps, dir } = acc.pushPx(wheelNotchPx(e), t);
      if (dir === 0) return;
      e.preventDefault();
      if (steps !== 0) cb.current.onSteps(steps > 0 ? 1 : -1, e.shiftKey, Math.abs(steps));
    };
    el.addEventListener("wheel", onWheel, { passive: false });
    return () => {
      el.removeEventListener("wheel", onWheel);
      gate.dispose();
    };
  }, [ref]);
}
export const NUDGE_HINT = "Arrow keys or wheel to adjust, Shift for fine steps.";

export function NumberInput(props: NumberInputProps) {
  const { value, format = plain, parse = parseNumber, disabled, min, max } = props;
  const [text, setText] = useState(format(value));
  const [focused, setFocused] = useState(false);
  // A run of nudges not yet committed: what the field shows meanwhile.
  const pending = useRef<number | null>(null);
  const timer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const cancelled = useRef(false);
  const input = useRef<HTMLInputElement>(null);
  const now = useRef(props);
  now.current = props;

  // Bumped when a run of nudges commits, so an unfocused field redraws even when the value stays.
  const [settled, setSettled] = useState(0);

  useEffect(() => {
    if (!focused && pending.current === null) setText(format(value));
  }, [value, focused, format, settled]);

  const flush = () => {
    if (timer.current) clearTimeout(timer.current);
    timer.current = null;
    const v = pending.current;
    pending.current = null;
    if (v === null) return;
    if (v !== now.current.value) now.current.onCommit(v);
    // Redraw from the value the owner kept: it may round or refuse the run,
    // and then no new value arrives to replace the nudged text.
    setSettled((n) => n + 1);
  };
  useEffect(() => () => flush(), []);

  /** One or more nudges from the shown value; commits after a pause. */
  const step1 = (dir: 1 | -1, fine: boolean, times = 1) => {
    const p = now.current;
    const typed = parse(input.current?.value ?? "");
    let v = pending.current ?? (focused && typed !== null ? typed : p.value);
    for (let i = 0; i < times; i++) v = nudge(v, dir, fine, { step: p.step, fineStep: p.fineStep, min: p.min, max: p.max, ladder: p.ladder });
    pending.current = v;
    setText((p.format ?? plain)(v));
    if (timer.current) clearTimeout(timer.current);
    timer.current = setTimeout(flush, WHEEL_IDLE_MS);
  };
  const stepRef = useRef(step1);
  stepRef.current = step1;

  useWheelNudge(input, (dir, fine, times) => stepRef.current(dir, fine, times), () => !!now.current.disabled);

  const commitTyped = () => {
    if (pending.current !== null) return flush();
    // Leaving the field with the shown text untouched never rewrites the value (a rounded display).
    if (text === format(value)) return;
    const v = parse(text);
    if (v === null || !Number.isFinite(v) || (min !== undefined && v < min) || (max !== undefined && v > max)) setText(format(value));
    else if (v !== value) props.onCommit(v);
    else setText(format(value));
  };

  return (
    <input
      ref={input}
      id={props.id}
      className={props.className ? `${props.className} nudge` : "nudge"}
      style={props.style}
      value={disabled ? "-" : text}
      disabled={disabled}
      inputMode="decimal"
      autoComplete="off"
      spellCheck={false}
      title={props.title ? `${props.title}. ${NUDGE_HINT}` : NUDGE_HINT}
      aria-label={props["aria-label"]}
      aria-describedby={props["aria-describedby"]}
      aria-valuemin={min}
      aria-valuemax={max}
      onFocus={() => setFocused(true)}
      onBlur={() => {
        setFocused(false);
        if (cancelled.current) cancelled.current = false;
        else commitTyped();
      }}
      onChange={(e) => {
        if (timer.current) clearTimeout(timer.current);
        timer.current = null;
        pending.current = null;
        setText(e.target.value);
      }}
      onKeyDown={(e) => {
        if (e.key === "ArrowUp" || e.key === "ArrowDown") {
          e.preventDefault();
          step1(e.key === "ArrowUp" ? 1 : -1, e.shiftKey);
        } else if (e.key === "Enter") {
          e.currentTarget.blur();
        } else if (e.key === "Escape") {
          if (timer.current) clearTimeout(timer.current);
          timer.current = null;
          pending.current = null;
          cancelled.current = true;
          setText(format(value));
          e.currentTarget.blur();
        }
      }}
    />
  );
}
