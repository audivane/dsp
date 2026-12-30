import { useId, useState, type Ref } from "react";
import type { EngineConfig } from "../../api/types";
import { nameOf } from "../../lib/device/devices";
import { blockingCalibration, DEFAULT_MAX_FOLLOWERS, followerLimitKey, parseFollowerLimit } from "../../lib/device/followers";
import { errorText } from "../../store/shared";
import { store, useApp } from "../../store/store";
import { adviceBelowUsage } from "./followerAdvice";

/** `suggested`: the Device page's shared estimate (see `useFollowerAdvice`). */
export function FollowerLimitControl({ cfg, suggested, ref }: { cfg: EngineConfig; suggested?: number; ref: Ref<HTMLInputElement> }) {
  const id = useId();
  const devices = useApp((s) => s.devices);
  const connected = useApp((s) => s.conn === "up");
  const [draft, setDraft] = useState<string | null>(null);
  const [confirm, setConfirm] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const { followers, max_followers: limit } = cfg.outputs;
  const value = draft ?? String(limit);
  const next = parseFollowerLimit(value);
  const key = followerLimitKey(cfg.outputs);
  const parking = next !== null && next < limit ? followers.slice(next, limit) : [];
  const returning = next !== null && next > limit ? followers.slice(limit, next) : [];
  const blocked = parking.length > 0 && next !== null ? blockingCalibration(cfg, next) : null;
  const asking = parking.length > 0 && !blocked && confirm === key;
  const edit = (text: string | null) => {
    setError(null);
    setConfirm(null);
    setDraft(text);
  };
  const apply = async () => {
    if (next === null || next === limit || blocked || saving || !connected) return;
    if (parking.length && !asking) {
      setConfirm(key);
      return;
    }
    setSaving(true);
    setConfirm(null);
    if (await store().setMaxFollowers(next, key, (e) => setError(errorText(e)))) edit(null);
    setSaving(false);
  };
  const names = (list: typeof followers) => list.map((f) => nameOf(devices, f.device)).join(", ");
  return (
    <>
      <div className="row">
        <label className="k" htmlFor={id}>Maximum extra outputs</label>
        <div className="row-ctl">
          <input
            ref={ref}
            id={id}
            className="num-input dev-limit"
            type="number"
            min={0}
            step={1}
            inputMode="numeric"
            value={value}
            disabled={!connected || saving}
            aria-invalid={next === null}
            aria-describedby={`${id}-note`}
            onChange={(e) => edit(e.target.value)}
          />
          <button type="button" className="btn small primary" disabled={!connected || saving || asking || !!blocked || next === null || next === limit} onClick={() => void apply()}>
            Apply
          </button>
          <span className="hint" role="status">
            {next === null ? "Enter a whole number from 0 to 4294967295." : `${Math.min(followers.length, limit)} of ${limit} in use / Default ${DEFAULT_MAX_FOLLOWERS}`}
          </span>
        </div>
      </div>
      <p id={`${id}-note`} className="hint dev-buffer-note">
        Use 0 for the main output alone. Devices count in list order, even when muted or unplugged.
        Each extra output uses memory and CPU and can cause dropouts.
      </p>
      {adviceBelowUsage(cfg, suggested) && (
        <div className="notice warn" role="status">
          The current outputs may exceed the CPU budget. The estimate is approximate. Try a limit of {suggested}{suggested === 0 ? " (main only)" : ""}.{" "}
          <button type="button" className="btn small" disabled={saving || next === suggested} onClick={() => edit(String(suggested))}>
            Use {suggested}
          </button>
        </div>
      )}
      {blocked ? (
        <div className="notice warn" role="alert">Turn off room calibration “{blocked}” in Convolution before parking {names(parking)}.</div>
      ) : parking.length > 0 ? (
        <div className="notice warn" role={asking ? "alertdialog" : "status"} aria-label="Park extra outputs">
          {names(parking)} will stop. {parking.length === 1 ? "This device keeps its settings and returns" : "These devices keep their settings and return"} muted.
          {asking && (
            <div className="row">
              <button type="button" className="btn small primary" disabled={!connected} onClick={() => void apply()}>Park and apply</button>
              <button type="button" className="btn small" onClick={() => edit(null)}>Cancel</button>
            </div>
          )}
        </div>
      ) : returning.length > 0 && (
        <p className="hint" role="status">{names(returning)} will return muted. Use the power button under “Also play on” to start playback.</p>
      )}
      {error && <div className="notice warn" role="alert">{error}</div>}
    </>
  );
}
