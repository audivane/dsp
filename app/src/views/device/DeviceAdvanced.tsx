import { ExpertSetting } from "../harmonics/ExpertSetting";
import { useId, useImperativeHandle, useRef, useState, type Ref } from "react";
import { Chevron } from "../../components/Icons";
import { windowsEngine } from "../../lib/device/windowsEngine";
import { isEngineUi } from "../../lib/engineUi";
import { DEFAULT_ALSA_PERIODS, DEFAULT_QUANTUM, blockEstimateLabel, bufferFrames, processingBlockTiming, quantumChoices } from "../../lib/device/bufferSize";
import { DEFAULT_MAX_FOLLOWERS, validFollowerLimit } from "../../lib/device/followers";
import { fmtInt, fmtRate } from "../../lib/format";
import { errorText } from "../../store/shared";
import { store, useApp } from "../../store/store";
import { FollowerLimitControl } from "./FollowerLimitControl";
import { Hint } from "../../components/Hint";

/** Independent Apply buttons. Opening from “Also play on” focuses the limit. `advice`: the page's suggested limit. */
export function DeviceAdvanced({ extraOutputs, advice, ref }: { extraOutputs: boolean; advice?: number; ref: Ref<() => void> }) {
  const cfg = useApp((s) => s.config);
  const epoch = useApp((s) => s.connEpoch);
  const input = useRef<HTMLInputElement>(null);
  const quantum = cfg?.quantum;
  const status = useApp((s) => s.status);
  const transport = useApp((s) => s.transport);
  const periods = !windowsEngine(status) && !isEngineUi(transport) ? cfg?.alsa_periods : undefined;
  const [open, setOpen] = useState<boolean>(loadOpen);
  const [draft, setDraft] = useState<number | null>(null);
  const [queueDraft, setQueueDraft] = useState<number | null>(null);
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
  const native = ["web", "tauri"].includes(store().transport.kind);
  if (!cfg || (quantum === undefined && !hasLimit && !native)) return null;
  const { rate, duration } = processingBlockTiming(cfg, status);
  const picked = draft ?? cfg.quantum;
  const queue = periods === undefined ? undefined : queueDraft ?? periods;
  const changed = picked !== quantum || queue !== periods;
  const customQueue = periods !== undefined && periods !== DEFAULT_ALSA_PERIODS;
  const apply = async (reset = false) => {
    setSaving(true);
    setError(null);
    await store().setProcessingTiming(
      reset ? DEFAULT_QUANTUM : draft ?? undefined,
      periods === undefined ? undefined : reset ? DEFAULT_ALSA_PERIODS : queueDraft ?? undefined,
      (e) => setError(errorText(e)),
    );
    setDraft(null);
    setQueueDraft(null);
    setSaving(false);
  };

  return (
    <div className="ups-adv dev-adv">
      <button type="button" className="ups-adv-toggle" aria-expanded={open} aria-controls={`${id}-body`} onClick={() => show(!open)}>
        <Chevron className={"chev" + (open ? " open" : "")} />
        <span>Advanced</span>
        {!open && hasLimit && cfg.outputs.max_followers !== DEFAULT_MAX_FOLLOWERS && <span className="hint">Maximum extra outputs {cfg.outputs.max_followers}</span>}
        {!open && quantum !== undefined && quantum !== DEFAULT_QUANTUM && <span className="hint">Processing block {duration(quantum)}</span>}
        {!open && customQueue && <span className="hint">Low latency</span>}
      </button>
      {open && (
        <div id={`${id}-body`} className="ups-adv-body">
          {quantum !== undefined && (
            <>
              <div className="row">
                <Hint
                  as="label"
                  className="k"
                  htmlFor={`${id}-q`}
                  text="Audio processed in one engine cycle. Smaller blocks can cause dropouts under heavy load."
                  name="About Processing block"
                >
                  Processing block
                </Hint>
                <div className="row-ctl" style={{ flexBasis: "18rem" }}>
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
                        {duration(q)}
                        {queue !== undefined && ` · ${blockEstimateLabel(cfg, status, q, queue)}`}
                        {q === DEFAULT_QUANTUM ? " (default)" : ""}
                      </option>
                    ))}
                  </select>
                  <span className="hint">{fmtInt(bufferFrames(picked, rate))} frames at {fmtRate(rate)}</span>
                </div>
              </div>
              <div className="row">
                {queue !== undefined && (
                  <Hint as="label" className="k" htmlFor={`${id}-queue`} name="About Main queue"
                    text="Audio queued for the main output. Two periods reduce latency but can cause dropouts. Extra outputs keep their own queues.">
                    Main queue
                  </Hint>
                )}
                <div className="row-ctl" style={{ flexBasis: "18rem" }}>
                  {queue !== undefined && (
                    <select
                      id={`${id}-queue`}
                      className="plain"
                      value={queue}
                      disabled={saving}
                      onChange={(e) => {
                        const value = Number(e.target.value);
                        setQueueDraft(value === periods ? null : value);
                        setError(null);
                      }}
                    >
                      <option value={DEFAULT_ALSA_PERIODS}>Standard (3 periods)</option>
                      <option value={2}>Low latency (2 periods)</option>
                    </select>
                  )}
                  <button type="button" className="btn small primary" disabled={saving || !changed} onClick={() => void apply()}>
                    Apply
                  </button>
                  {(quantum !== DEFAULT_QUANTUM || customQueue) && (
                    <button type="button" className="btn small" disabled={saving} onClick={() => void apply(true)}>
                      Use default
                    </button>
                  )}
                  <span className="hint" role="status">{saving ? "Reopening the device…" : "Applying pauses playback briefly."}</span>
                </div>
              </div>
              {error && (
                <div className="notice warn" role="alert">
                  Not applied: {error}
                </div>
              )}
            </>
          )}
          {hasLimit && <FollowerLimitControl cfg={cfg} suggested={advice} ref={input} key={`${epoch}:${cfg.outputs.max_followers}`} />}
          {native && <ExpertSetting disabled={saving} />}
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
