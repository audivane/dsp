import { useState } from "react";
import type { PitchConfig, TuningStatus } from "../../api/types";
import { fmtCents, pitchCents, pitchForTuning, tuningA } from "../../lib/effects";
import { store, useApp } from "../../store/store";

/** Tonal seconds a scan needs (`TUNING_TONAL_SECONDS`). */
const NEED_SECONDS = 8;

function fmtHz(hz: number): string {
  return `${hz.toFixed(1)} Hz`;
}

/**
 * Pitch → Tuning: scan what plays for its tuning against A = 440 Hz, and
 * offer to correct it. Nothing changes until "Apply to 440 Hz" is clicked.
 */
export function TuningPanel({ p, missing, edit }: { p: PitchConfig; missing: boolean; edit: (fn: (c: PitchConfig) => PitchConfig) => void }) {
  const st = store();
  const tuning: TuningStatus | null = useApp((s) => s.status?.tuning ?? null);
  const direct = useApp((s) => s.status?.active_sink === "direct");
  useApp((s) => s.config?.varispeed);
  useApp((s) => s.varispeedDraft);
  const [error, setError] = useState<string | null>(null);
  const [starting, setStarting] = useState(false);
  const vs = st.varispeed();
  const tape = vs.enabled && !vs.keep_pitch && Math.abs(vs.speed - 1) > 1e-6;

  const state = tuning?.state;
  const listening = state === "listening";
  const cents = tuning?.cents ?? null;
  const canApply = !missing && state === "found" && cents !== null;
  const start = async () => {
    setStarting(true);
    setError(await st.detectTuning());
    setStarting(false);
  };
  const button = listening ? "Restart" : tuning ? "Measure again" : "Detect tuning";

  return (
    <div className={"panel tuning-panel" + (direct ? " off" : "")} aria-labelledby="tuning-title">
      <div className="tuning-head">
        <h2 id="tuning-title">Tuning</h2>
      </div>
      <div className="row">
        <span className="k">Scan</span>
        <button className="btn small" disabled={missing || direct || starting} title={direct ? "Tuning detection listens on the DSP output" : "Needs about 8 seconds of steady pitched music"} onClick={start}>
          {button}
        </button>
        <span className="hint" aria-live="polite">
          {describe(tuning)}
        </span>
      </div>
      {listening && tuning && (
        <div className="row">
          <span className="k">Progress</span>
          <progress className="tuning-progress" max={NEED_SECONDS} value={Math.min(NEED_SECONDS, tuning.seconds)} aria-label="Tonal seconds collected" />
          <span className="hint mono">
            {tuning.seconds.toFixed(1)} of {NEED_SECONDS} s / {Math.round(tuning.confidence * 100)}% confidence
          </span>
        </div>
      )}
      {cents !== null && (state === "found" || state === "stale") && (
        <div className={"row" + (state === "stale" ? " stale" : "")}>
          <span className="k">Estimate</span>
          <span className="mono">
            A = {fmtHz(tuningA(cents))} ({fmtCents(cents)} from 440) / {Math.round((tuning?.confidence ?? 0) * 100)}% confidence
          </span>
          <span className="hint">
            {Math.abs(cents) < 0.05 ? "Already at 440 Hz." : `Apply ${cents < 0 ? "raises" : "lowers"} the pitch by ${fmtCents(Math.abs(cents)).replace("+", "")}.`}
          </span>
        </div>
      )}
      <div className="row">
        <span className="k" />
        <button
          className="btn small"
          disabled={!canApply}
          title={canApply ? "Shift the pitch so this track plays at A = 440 Hz" : "Needs a current result"}
          onClick={() => cents !== null && edit((c) => pitchForTuning(c, cents))}
        >
          Apply to 440 Hz
        </button>
        <span className="hint">Replaces the saved shift (now {fmtCents(pitchCents(p))}) until you change it.</span>
      </div>
      {tape && (
        <p className="tuning-note warn">
          Varispeed is at {vs.speed.toFixed(3)}×: the scan hears the source before speed, so with it on the track plays at about {fmtHz(440 * vs.speed)}.
        </p>
      )}
      {error && <p className="tuning-note warn">{error}</p>}
    </div>
  );
}

function describe(t: TuningStatus | null): string {
  if (!t) return "No scan yet.";
  switch (t.state) {
    case "listening":
      return "Listening…";
    case "found":
      return "Done.";
    case "unclear":
      return "No clear tuning: too little steady pitched music, competing tunings, or a tuning between two semitones.";
    case "stale":
      return "Out of date: playback reset, changed or paused since. Measure again.";
  }
}
