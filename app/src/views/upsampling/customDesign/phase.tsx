// The phase: linear, minimum or a blend of the two, and the blend slider
// (a draft while dragging, sent once it rests).

import { useEffect, useRef, useState } from "react";
import { Seg } from "../../../components/Seg";
import { attachSliderWheelGate, WheelAccumulator, wheelNotchPx, wheelDirection, WHEEL_HINT } from "../../../components/sliderWheel";
import { stepValue } from "../../../components/valueSliderKeys";
import { setMix, setPhaseType, type KernelDesign } from "../../../lib/upsampling/filterDesign";
import { Row } from "./parts";
import type { Edit } from "./types";

export function PhaseRow({ design: d, onEdit, off }: { design: KernelDesign; onEdit: Edit; off: boolean }) {
  const tukey = d.kind === "windowed_sinc" && d.window.type === "tukey";
  const why = tukey ? "The Tukey window needs linear phase." : d.preserve_samples ? "Keeping the input samples needs linear phase." : null;
  return (
    <Row label="Phase" title="How the filter's delay is spread over frequency: linear (symmetric ringing, delay), minimum (no pre-ringing), or a blend">
        <Seg
          label="Phase"
          value={d.phase.type}
          disabled={off}
          onChange={(t) => onEdit(setPhaseType(d, t))}
          options={[
            ["linear", "Linear", "Linear: ringing is symmetric around each transient and nothing is phase-shifted; adds delay (half the filter length)"],
            ["intermediate", "Intermediate", why ?? "A blend of minimum and linear phase (set the blend): less pre-ringing than linear, less phase shift than minimum. The kernel grows (up to 4×)", why !== null && d.phase.type !== "intermediate"],
            ["minimum", "Minimum", why ?? "Minimum: no pre-ringing and almost no delay; shifts phase near the cutoff", why !== null && d.phase.type !== "minimum"],
          ]}
        />
      {d.phase.type === "intermediate" && <MixSlider value={d.phase.mix} disabled={off} onCommit={(mix) => onEdit(setMix(d, mix))} />}
    </Row>
  );
}

const MIX_RANGE = { min: 0, max: 1, step: 0.05 } as const;

/** The intermediate-phase blend: a draft while dragging, sent once it rests. */
export function MixSlider({ value, disabled, onCommit }: { value: number; disabled?: boolean; onCommit: (v: number) => void }) {
  const [draft, setDraft] = useState<number | null>(null);
  const inputRef = useRef<HTMLInputElement>(null);
  const lastRef = useRef<number | null>(null);
  const timer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const wheelAcc = useRef(new WheelAccumulator());
  const now = useRef({ value, disabled, onCommit });
  now.current = { value, disabled, onCommit };

  const schedule = (v: number) => {
    lastRef.current = v;
    setDraft(v);
    if (timer.current) clearTimeout(timer.current);
    timer.current = setTimeout(() => {
      timer.current = null;
      lastRef.current = null;
      now.current.onCommit(v);
      setDraft(null);
    }, 250);
  };

  useEffect(() => {
    const el = inputRef.current;
    if (!el) return;
    const gate = attachSliderWheelGate(el);
    const onWheel = (e: WheelEvent) => {
      const curP = now.current;
      if (e.ctrlKey || curP.disabled) return;
      const dir = wheelDirection(wheelNotchPx(e));
      if (dir === 0) return;
      const ts = performance.now();
      if (!gate.canTakeWheel(ts)) {
        wheelAcc.current.reset();
        return;
      }
      const cur = lastRef.current ?? curP.value;
      if (stepValue(dir, cur, MIX_RANGE) === cur) {
        wheelAcc.current.reset();
        return;
      }
      const { steps } = wheelAcc.current.pushPx(wheelNotchPx(e), ts);
      if (steps === 0) return;
      const next = stepValue(steps, cur, MIX_RANGE);
      if (next === cur) return;
      e.preventDefault();
      schedule(next);
    };
    el.addEventListener("wheel", onWheel, { passive: false });
    return () => {
      el.removeEventListener("wheel", onWheel);
      gate.dispose();
      if (timer.current) {
        clearTimeout(timer.current);
        timer.current = null;
      }
    };
  }, []);

  const shown = draft ?? value;
  const text = shown <= 0 ? "minimum" : shown >= 1 ? "linear" : `${Math.round(shown * 100)}% linear`;
  return (
    <span className="ups-mix" title={`Blend from minimum phase (0) to linear phase (1). ${WHEEL_HINT}`}>
      <span className="ups-mix-end">Min</span>
      <input
        ref={inputRef}
        type="range"
        min={MIX_RANGE.min}
        max={MIX_RANGE.max}
        step={MIX_RANGE.step}
        value={shown}
        disabled={disabled}
        aria-label="Phase blend"
        aria-valuetext={text}
        onPointerDown={(e) => {
          if (!disabled) e.currentTarget.focus();
        }}
        onChange={(e) => schedule(Number(e.target.value))}
      />
      <span className="ups-mix-end">Lin</span>
      <output className="mono">{text}</output>
    </span>
  );
}
