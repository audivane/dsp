import { useId, useState } from "react";
import { Chevron } from "../components/Icons";
import { DEFAULT_QUANTUM, bufferFrames, bufferLabel, quantumChoices } from "../lib/bufferSize";
import { fmtInt, fmtRate } from "../lib/format";
import { errorText } from "../store/shared";
import { store, useApp } from "../store/store";

/**
 * The Device page's Advanced disclosure: the engine's buffer size
 * (`quantum`). A pick waits for Apply, since applying reopens the device.
 */
export function DeviceAdvanced() {
  const quantum = useApp((s) => s.config?.quantum);
  const defaultRate = useApp((s) => s.status?.effective_default_rate ?? s.config?.rate.default_rate ?? 48000);
  const graphRate = useApp((s) => (s.status && s.status.state !== "idle" ? s.status.graph_rate : 0));
  const hasFollowers = useApp((s) => (s.config?.outputs?.followers.length ?? 0) > 0);
  const [open, setOpen] = useState<boolean>(loadOpen);
  const [draft, setDraft] = useState<number | null>(null);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const id = useId();
  if (quantum === undefined) return null;
  const rate = graphRate > 0 ? graphRate : defaultRate;
  const picked = draft ?? quantum;

  const toggle = () => {
    setOpen(!open);
    saveOpen(!open);
  };
  const apply = async (next: number) => {
    setSaving(true);
    setError(null);
    await store().setQuantum(next, (e) => setError(errorText(e)));
    // Applied or refused, the select shows what the engine now holds.
    setDraft(null);
    setSaving(false);
  };

  return (
    <div className="ups-adv dev-adv">
      <button type="button" className="ups-adv-toggle" aria-expanded={open} aria-controls={`${id}-body`} onClick={toggle}>
        <Chevron className={"chev" + (open ? " open" : "")} />
        <span>Advanced</span>
        {!open && quantum !== DEFAULT_QUANTUM && <span className="hint">Buffer size {bufferLabel(quantum)}</span>}
      </button>
      {open && (
        <div id={`${id}-body`} className="ups-adv-body">
          <div className="row">
            <label
              className="k"
              htmlFor={`${id}-q`}
              title="How long one engine cycle lasts. Smaller is lower latency; larger gives the CPU more room."
            >
              Buffer size
            </label>
            <div className="row-ctl">
              <select
                id={`${id}-q`}
                className="plain"
                value={picked}
                disabled={saving}
                onChange={(e) => {
                  const v = Number(e.target.value);
                  setDraft(v === quantum ? null : v);
                  setError(null);
                }}
              >
                {quantumChoices(quantum).map((q) => (
                  <option key={q} value={q}>
                    {bufferLabel(q)}
                    {q === DEFAULT_QUANTUM ? " (default)" : ""}
                  </option>
                ))}
              </select>
              <button type="button" className="btn small primary" disabled={saving || picked === quantum} onClick={() => void apply(picked)}>
                Apply
              </button>
              {quantum !== DEFAULT_QUANTUM && (
                <button type="button" className="btn small" disabled={saving} title={`Apply the default, ${bufferLabel(DEFAULT_QUANTUM)}`} onClick={() => void apply(DEFAULT_QUANTUM)}>
                  Use default
                </button>
              )}
              <span className="hint" role="status">
                {saving
                  ? "Reopening the device…"
                  : `${fmtInt(bufferFrames(picked, rate))} frames at ${fmtRate(rate)}`}
              </span>
            </div>
          </div>
          <p className="hint dev-buffer-note">
            Smaller buffers can drop out with heavy processing such as the Class AB circuit. Applying pauses playback briefly.
            {hasFollowers ? " Devices under Also play on keep their own buffer." : ""}
          </p>
          {error && (
            <div className="notice warn" role="alert">
              Not applied: {error}. The buffer size stays at {bufferLabel(quantum)}.
            </div>
          )}
        </div>
      )}
    </div>
  );
}

const OPEN_KEY = "avdsp-device-advanced";

function loadOpen(): boolean {
  try {
    return localStorage.getItem(OPEN_KEY) === "1";
  } catch {
    return false;
  }
}

function saveOpen(open: boolean): void {
  try {
    localStorage.setItem(OPEN_KEY, open ? "1" : "0");
  } catch {
    /* storage unavailable */
  }
}
