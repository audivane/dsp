import { useId, useImperativeHandle, useRef, useState, type Ref } from "react";
import { Chevron } from "../../components/Icons";
import { DEFAULT_QUANTUM, bufferFrames, bufferLabel, quantumChoices } from "../../lib/device/bufferSize";
import { DEFAULT_MAX_FOLLOWERS, liveFollowers, validFollowerLimit } from "../../lib/device/followers";
import { fmtInt, fmtRate } from "../../lib/format";
import { errorText } from "../../store/shared";
import { store, useApp } from "../../store/store";
import { FollowerLimitControl } from "./FollowerLimitControl";

/** Independent Apply buttons. Opening from “Also play on” focuses the limit. `advice`: the page's suggested limit. */
export function DeviceAdvanced({ extraOutputs, advice, ref }: { extraOutputs: boolean; advice?: number; ref: Ref<() => void> }) {
  const cfg = useApp((s) => s.config);
  const epoch = useApp((s) => s.connEpoch);
  const input = useRef<HTMLInputElement>(null);
  const quantum = cfg?.quantum;
  const defaultRate = useApp((s) => s.status?.effective_default_rate ?? s.config?.rate.default_rate ?? 48000);
  const graphRate = useApp((s) => (s.status && s.status.state !== "idle" ? s.status.graph_rate : 0));
  const hasFollowers = liveFollowers(cfg?.outputs).length > 0;
  const [open, setOpen] = useState<boolean>(loadOpen);
  const [draft, setDraft] = useState<number | null>(null);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const id = useId();
  const show = (value: boolean) => {
    setOpen(value);
    saveOpen(value);
  };
  useImperativeHandle(ref, () => () => {
    show(true);
    requestAnimationFrame(() => input.current?.focus());
  });
  const hasLimit = extraOutputs && validFollowerLimit(cfg?.outputs?.max_followers);
  if (!cfg || (quantum === undefined && !hasLimit)) return null;
  const rate = graphRate > 0 ? graphRate : defaultRate;
  const picked = draft ?? cfg.quantum;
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
      <button type="button" className="ups-adv-toggle" aria-expanded={open} aria-controls={`${id}-body`} onClick={() => show(!open)}>
        <Chevron className={"chev" + (open ? " open" : "")} />
        <span>Advanced</span>
        {!open && hasLimit && cfg.outputs.max_followers !== DEFAULT_MAX_FOLLOWERS && <span className="hint">Maximum extra outputs {cfg.outputs.max_followers}</span>}
        {!open && quantum !== undefined && quantum !== DEFAULT_QUANTUM && <span className="hint">Buffer size {bufferLabel(quantum)}</span>}
      </button>
      {open && (
        <div id={`${id}-body`} className="ups-adv-body">
          {quantum !== undefined && (
            <>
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
            </>
          )}
          {hasLimit && <FollowerLimitControl cfg={cfg} suggested={advice} ref={input} key={`${epoch}:${cfg.outputs.max_followers}`} />}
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
