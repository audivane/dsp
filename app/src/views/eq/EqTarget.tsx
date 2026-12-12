// The EQ page's target: the main output or one "Also play on" device, and
// that device's EQ mode (the main EQ, none, or its own).

import type { OutputEqMode } from "../../api/types";
import { Close } from "../../components/Icons";
import { Seg } from "../../components/Seg";
import { nameOf } from "../../lib/device/devices";
import { DEFAULT_MAX_FOLLOWERS, followerChip, OUTPUT_EQ_MODE_LABEL, OUTPUT_EQ_MODE_TITLE } from "../../lib/device/followers";
import { store, useApp } from "../../store/store";

const MAIN = "";

/** The edited device's name, or null while the page edits the main output. */
export function useEqTargetName(): string | null {
  const target = useApp((s) => s.eqTarget);
  const followers = useApp((s) => s.config?.outputs?.followers);
  const entries = useApp((s) => s.outputEq?.followers);
  const devices = useApp((s) => s.devices);
  if (target === null) return null;
  // Its name now (a replug can rename the device), else the one the engine last gave.
  const device = followers?.find((f) => f.output_id === target)?.device ?? entries?.find((e) => e.output_id === target)?.device ?? null;
  return device ? nameOf(devices, device) : "Removed device";
}

/** The target picker and, for a device, its EQ mode and the ways back. Shown once a device can have its own EQ. */
export function EqTargetBar() {
  const st = store();
  const target = useApp((s) => s.eqTarget);
  const cap = useApp((s) => s.outputEqCap);
  const outputEq = useApp((s) => s.outputEq);
  const outputs = useApp((s) => s.config?.outputs);
  const live = useApp((s) => s.status?.outputs?.followers);
  const followers = outputs?.followers ?? [];
  const devices = useApp((s) => s.devices);
  const error = useApp((s) => (s.eqTarget !== null ? s.outputEqErrors[s.eqTarget] : undefined));
  const name = useEqTargetName();
  const limit = outputs?.max_followers ?? DEFAULT_MAX_FOLLOWERS;
  const listed = followers.filter((f) => !!f.output_id);
  if (target === null && (cap !== true || listed.length === 0)) return null;
  const entry = target !== null ? (outputEq?.followers.find((e) => e.output_id === target) ?? null) : null;
  const follower = target !== null ? listed.find((f) => f.output_id === target) : undefined;
  const gone = target !== null && cap === true && outputEq !== null && !entry;
  const locked = target !== null ? st.eqLockedReason(target) : null;
  // Parked and lost devices keep their EQ: the picker and the strip say why they are silent.
  const parkedAt = (i: number) => i >= limit;
  const stateOf = (device: string, i: number) => {
    if (parkedAt(i)) return "parked";
    const s = live?.find((x) => x.device === device)?.state;
    return s === "parked" || s === "lost" ? s : null;
  };
  const chip = follower ? followerChip(live?.find((x) => x.device === follower.device) ?? null, parkedAt(followers.indexOf(follower))) : null;
  const showChip = !!chip && (chip.text === "Parked" || chip.tone === "bad");
  const shownName = name ?? "Main output";
  // Leaving Own drops the device's own bands: the choices that do say so.
  const replaces = entry?.mode === "own" ? " Replaces this device's own EQ." : "";
  return (
    <div className={"eq-target" + (target !== null ? " device" : "")} role="group" aria-label={`EQ target: ${shownName}`}>
      <div className="eq-target-row">
        <span className={"eq-target-kind" + (target !== null ? " device" : "")}>{target !== null ? "Also play on" : "Main"}</span>
        <label className="chip eq-target-pick" title="Whose EQ this page shows and edits">
          <span>Editing</span>
          <select aria-label="EQ of" title={shownName} value={target ?? MAIN} onChange={(e) => st.setEqTarget(e.target.value === MAIN ? null : e.target.value)}>
            <option value={MAIN}>Main output</option>
            {listed.map((f) => {
              const state = stateOf(f.device, followers.indexOf(f));
              return (
                <option key={f.output_id} value={f.output_id}>
                  {nameOf(devices, f.device)}
                  {state && ` (${state})`}
                </option>
              );
            })}
            {target !== null && !follower && (
              <option value={target} disabled>
                {name}
              </option>
            )}
          </select>
        </label>
        {showChip && chip && (
          <span className={`tag eq-target-state ${chip.tone}`} title={chip.title} role="status">
            {chip.text}
          </span>
        )}
        {target !== null && entry && (
          <>
            <Seg<OutputEqMode>
              label={`EQ of ${shownName}`}
              value={entry.mode === "custom" ? null : entry.mode}
              disabled={cap !== true}
              onChange={(m) => st.setOutputEqMode(target, m)}
              options={[
                ["inherit", "Follow Main", "Play the main output's EQ and follow every change to it." + replaces],
                ["off", OUTPUT_EQ_MODE_LABEL.off, OUTPUT_EQ_MODE_TITLE.off + replaces],
                ["own", OUTPUT_EQ_MODE_LABEL.own, entry.mode === "custom" ? "Make what it plays now its own EQ, edited here." : "Start from what it plays now. Changes to the main EQ leave it alone."],
              ]}
            />
            {entry.mode === "custom" && (
              <span className="tag" title={OUTPUT_EQ_MODE_TITLE.custom}>
                Custom
              </span>
            )}
          </>
        )}
        {target !== null && (
          <span className="eq-target-back">
            <button type="button" className="btn small" title="Open the main output's EQ here. This device's EQ is not changed." onClick={() => st.setEqTarget(null)}>
              Edit Main
            </button>
            <button type="button" className="btn small" title="Open the Device page, where this device is listed under Also play on." onClick={() => st.setView("device")}>
              Device
            </button>
          </span>
        )}
      </div>
      {target !== null && locked && !gone && <span className="hint">{locked}</span>}
      {target !== null && (
        <span className="hint">Presets, Compare and the EQ power switch control Main.</span>
      )}
      {gone && (
        <div className="inline-err" role="alert">
          <span>This device is no longer in the list. Its edits are off. Use Edit Main to go on.</span>
        </div>
      )}
      {target !== null && error && (
        <div className="inline-err" role="alert">
          <span>{error}</span>
          <button className="icon-btn" aria-label="Dismiss" onClick={() => st.setOutputEqError(target, null)}>
            <Close />
          </button>
        </div>
      )}
    </div>
  );
}
