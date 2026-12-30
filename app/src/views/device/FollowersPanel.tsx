import { liveStages } from "../../lib/ab/liveStages";
import { useState } from "react";
import type { DeviceInfo } from "../../api/types";
import { store, useApp } from "../../store/store";
import { deviceLabel, nameOf } from "../../lib/device/devices";
import { ValueSlider } from "../../components/ValueSlider";
import { Close, Plus, Power, Trash } from "../../components/Icons";
import { OutputPairPicker } from "./OutputPairPicker";
import { Hint } from "../../components/Hint";
import { adviceBelowUsage } from "./followerAdvice";
import { followerRateLimit, windowsEngine, windowsFollowerFailure } from "../../lib/device/windowsEngine";
import { followerPending, followerScopeChip, mainScopeLine, type ScopeContext } from "./followerScope";
import {
  FOLLOWER_MIN_DB,
  FOLLOWER_TRIM_MS,
  DEFAULT_MAX_FOLLOWERS,
  validFollowerLimit,
  addBlockedReason,
  followerCandidates,
  followerDetail,
  followerLatencyTitle,
  ownChainLabel,
  followerRows,
  followerAmpNote,
  followerHarmonicsOn,
  followsVolume,
  fmtTrim,
  freshFollowerNote,
  followerKey,
  OUTPUT_EQ_MODE_LABEL,
  OUTPUT_EQ_MODE_TITLE,
  speedCapNote,
  type FollowerRow,
} from "../../lib/device/followers";

const TRIM_TITLE =
  "Its delay behind the main device, −50 to +50 ms (negative plays it earlier). Use it for the DACs' own latencies or speaker distance: 1 ms is about 34 cm. A change makes it re-lock for a moment.";
const VOLUME_TITLE = "Its own digital volume, −120 to 0 dB. Below 0 dB it is not bit-perfect (followers never are: each one corrects its clock).";
const TRIM_VOLUME_TITLE =
  "Its own digital volume, −120 to 0 dB. It follows the main volume: a change of the main volume moves it by as much, so its level to the main device stays what you set here.";
const FOLLOW_TITLE =
  "Main volume changes (and its balance and mute) move this device too, on top of its own level, so the devices stay in balance: a subwoofer, a second pair in the same room. Off, its volume is its own, for a device in another room. A room calibration turns it on for the devices it calibrates.";


const fmtLevel = (v: number) => `${v === 0 ? "0" : v.toFixed(1).replace("-", "−")} dB`;

function ErrorLine({ text, onClose }: { text: string; onClose: () => void }) {
  return (
    <div className="inline-err" role="alert">
      <span>{text}</span>
      <button className="icon-btn" aria-label="Dismiss" onClick={onClose}>
        <Close />
      </button>
    </div>
  );
}

function FollowerCard({ row, devices, epoch, scope, win }: { row: FollowerRow; devices: readonly DeviceInfo[]; epoch: number; scope: ScopeContext; win: boolean }) {
  const st = store();
  const f = row.config;
  const error = useApp((s) => s.followerErrors[f.device]);
  const mainLatency = useApp((s) => s.status?.latency_ms ?? null);
  const graphRate = useApp((s) =>
    s.status?.state === "playing" && s.status.dsp_enabled && s.status.active_sink === "dsp" ? s.status.graph_rate : undefined,
  );
  const chip = followerScopeChip(row, scope);
  const pending = followerPending(row);
  const detail = followerDetail(row.status, mainLatency);
  const latencyTitle = followerLatencyTitle(row.status, mainLatency);
  const own = ownChainLabel(f, row.status);
  const name = nameOf(devices, f.device);
  const follows = followsVolume(f);
  const volumeTitle = follows ? TRIM_VOLUME_TITLE : VOLUME_TITLE;
  const mainHarmonics = useApp((s) => !!s.config?.chain.harmonics?.enabled);
  const ampNote = followerAmpNote(follows, followerHarmonicsOn(f, row.status ?? undefined, mainHarmonics), mainHarmonics);
  const outputId = f.output_id || null;
  // Every edit from this card is bound to the follower it shows (a replaced one refuses it).
  const id = outputId ?? undefined;
  const eqCap = useApp((s) => s.outputEqCap);
  const eqEntry = useApp((s) => (outputId ? s.outputEq?.followers.find((e) => e.output_id === outputId) : undefined));
  useApp((s) => s.followerFresh);
  const confirm = useApp((s) => s.followerConfirm[f.device] ?? null);
  const fresh = st.followerIsFresh(f.device);
  const freshNote = fresh && !row.parked ? freshFollowerNote(f) : null;
  // Windows: no rate chips to grey, so each card says what it cannot follow and why it stopped.
  const rateLimit = win && !row.parked ? followerRateLimit(row.status, graphRate) : null;
  const failure = win && !row.parked ? windowsFollowerFailure(row.status) : null;
  return (
    <li className={"follower-card" + (f.enabled ? "" : " off")} aria-label={name}>
      <div className="follower-head">
        <button
          className="pwr"
          aria-pressed={f.enabled}
          aria-label={`Play on ${name}`}
          disabled={row.parked}
          title={
            row.parked
              ? chip.title
              : f.enabled
                ? `Mute this device. It keeps its device and stays in sync, so turning it back on is instant.${win ? " Other apps cannot use it meanwhile." : ""}`
                : "Play on this device again"
          }
          onClick={() => (f.enabled ? st.editFollower(f.device, { enabled: false }, "commit", id) : st.enableFollower(f.device, id))}
        >
          <Power />
        </button>
        <div className="follower-name">
          <div className="n" title={f.device}>
            {name}
          </div>
          <div className="m mono" aria-live="polite" title={detail ? latencyTitle : undefined}>
            {detail ?? f.device}
          </div>
        </div>
        <span className="follower-state">
          {pending && <span className="follower-pending">{pending}</span>}
          <Hint className={`follower-chip ${chip.tone}`} text={chip.title} role="status" name={`About ${chip.text}`}>
            {chip.text}
          </Hint>
        </span>
        <button className="icon-btn" aria-label={`Remove ${name}`} title="Remove this device and its saved settings" onClick={() => st.removeFollower(f.device, id)}>
          <Trash />
        </button>
      </div>
      {!row.parked && <div className="follower-ctl" key={epoch}>
        <Hint as="label" className="k" htmlFor={`trim-${f.device}`} text={TRIM_TITLE} name="About Delay">
          Delay
        </Hint>
        <ValueSlider
          id={`trim-${f.device}`}
          label={`Delay of ${name}`}
          value={f.trim_ms}
          min={-FOLLOWER_TRIM_MS}
          max={FOLLOWER_TRIM_MS}
          step={0.1}
          format={fmtTrim}
          title={TRIM_TITLE}
          onChange={(v, mode) => st.editFollower(f.device, { trim_ms: v }, mode, id)}
          onEnd={() => st.endFollowerDrag(f.device)}
        />
        <Hint as="label" className="k" htmlFor={`vol-${f.device}`} text={volumeTitle} name="About Volume">
          Volume
        </Hint>
        <ValueSlider
          id={`vol-${f.device}`}
          label={`Volume of ${name}`}
          value={row.level}
          min={FOLLOWER_MIN_DB}
          max={0}
          step={0.5}
          format={(v) => `${v === 0 ? "0" : v.toFixed(1).replace("-", "−")} dB`}
          title={volumeTitle}
          onChange={(v, mode) => st.editFollower(f.device, { volume_db: v }, mode, id)}
          onEnd={() => st.endFollowerDrag(f.device)}
        />
        {follows !== null && (
          <label className="check" title={FOLLOW_TITLE}>
            <input type="checkbox" checked={follows} aria-label={`${name} follows the main volume`} onChange={(e) => st.editFollower(f.device, { follow_volume: e.target.checked }, "commit", id)} />
            <span>Follow main volume</span>
          </label>
        )}
      </div>}
      {row.status && (
        <OutputPairPicker
          id={`pair-${f.device}`}
          label={`Output channels of ${name}`}
          opened={row.status.device_channels}
          channels={row.status.device_channels_max}
          pair={f.output_channels}
          onChange={(p) => st.editFollower(f.device, { output_channels: p }, "commit", id)}
        />
      )}
      {freshNote && (
        <div className="follower-fresh" role="note">
          <span>{freshNote}</span>
          <button className="btn small primary" aria-label={`Turn on ${name}`} title="Start playing on this device" onClick={() => st.enableFollower(f.device, id)}>
            Turn on
          </button>
        </div>
      )}
      {!row.parked && confirm && (
        <div className="follower-fresh" role="alertdialog" aria-label={`How loud to turn on ${name}`}>
          <span>
            It has its own volume at {fmtLevel(confirm.volume_db)}
            {confirm.volume_db > confirm.main_db ? `, louder than the main output at ${fmtLevel(confirm.main_db)}` : ""}
            {confirm.muted ? ", and the main output is muted, which does not reach it" : ""}.
          </span>
          {(confirm.follows !== null || !confirm.muted) && (
            <button className="btn small primary" onClick={() => st.confirmFollowerOn(f.device, "main")}>
              {confirm.follows !== null ? "Turn on following the main volume" : "Turn on at the main level"}
            </button>
          )}
          {!confirm.muted && (
            <button className="btn small" onClick={() => st.confirmFollowerOn(f.device, "own")}>
              Turn on at {fmtLevel(confirm.volume_db)}
            </button>
          )}
          <button className="btn small" onClick={() => st.confirmFollowerOn(f.device, "cancel")}>
            Cancel
          </button>
        </div>
      )}
      {outputId && eqCap === true && (
        <div className="follower-eq">
          <button
            className="btn small"
            aria-label={`Edit the EQ of ${name}`}
            title={eqEntry ? OUTPUT_EQ_MODE_TITLE[eqEntry.mode] + " Opens the EQ page on this device." : "Opens the EQ page on this device."}
            onClick={() => st.openOutputEq(outputId)}
          >
            EQ{eqEntry ? `: ${OUTPUT_EQ_MODE_LABEL[eqEntry.mode]}` : ""}
          </button>
        </div>
      )}
      {rateLimit && <p className="follower-note" role="status">{rateLimit}</p>}
      {failure && <p className="follower-note" role="status">{failure}</p>}
      {!row.parked && ampNote && <p className="follower-note">{ampNote}</p>}
      {!row.parked && own && (
        <Hint as="div" className="follower-own" text="This device uses its own settings for some stages. It follows all other changes to the main chain.">
          {own}
        </Hint>
      )}
      {error && <ErrorLine text={error} onClose={() => st.clearFollowerError(f.device)} />}
    </li>
  );
}

/** "Also play on": the follower devices (multi-device output). `advice`: the page's suggested limit. */
export function FollowersPanel({ advice, showLimit }: { advice?: number; showLimit: () => void }) {
  const st = store();
  const cfg = useApp((s) => s.config);
  const outputs = useApp((s) => s.status?.outputs);
  const drafts = useApp((s) => s.followerDrafts);
  const devices = useApp((s) => s.devices);
  const addError = useApp((s) => s.followerErrors[""]);
  const epoch = useApp((s) => s.connEpoch);
  const connected = useApp((s) => s.conn === "up");
  const mainMuted = useApp((s) => s.status?.volume?.muted ?? null);
  const activeSink = useApp((s) => s.status?.active_sink);
  const dspEnabled = useApp((s) => s.status?.dsp_enabled);
  const win = useApp((s) => windowsEngine(s.status));
  const [pick, setPick] = useState("");
  if (!cfg) return null;
  const known = cfg.outputs !== undefined;
  const followers = cfg.outputs?.followers ?? [];
  const adjustable = validFollowerLimit(cfg.outputs?.max_followers);
  const limit = adjustable ? cfg.outputs.max_followers : DEFAULT_MAX_FOLLOWERS;
  const live = Math.min(limit, followers.length);
  const parked = followers.length - live;
  const rows = followerRows(followers, outputs?.followers, drafts, limit);
  const candidates = followerCandidates(devices, cfg.device, followers, limit);
  const stages = liveStages(cfg);
  const blocked = stages.codec || stages.speaker
    ? "Turn off Codec and virtual speakers on both sides before adding followers."
    : addBlockedReason(candidates, followers, limit);
  const chosen = candidates.some((d) => d.id === pick) ? pick : (candidates[0]?.id ?? "");
  const capNote = speedCapNote(live, cfg.varispeed.enabled);
  const alignment = live ? outputs?.alignment_ms ?? 0 : 0;
  const overBudget = adjustable && adviceBelowUsage(cfg, advice);
  const scope: ScopeContext = { mainMuted, activeSink, dspEnabled, calibration: cfg.calibration };
  const reach = mainScopeLine(rows, (device) => nameOf(devices, device), mainMuted);
  return (
    <div className="panel followers" aria-labelledby="followers-title">
      <div className="followers-head">
        <Hint
          as="h2"
          id="followers-title"
          text="Play the same music on other DACs at the same time, in sync with the main device. Each one runs its own copy of the processing, so it costs CPU per device."
          name="About Also play on"
        >
          Also play on
        </Hint>
        {known && <span className="tag">{live} of {limit} in use{parked > 0 && ` / ${parked} parked`}</span>}
        {alignment > 0 && (
          <span className="hint" title="The main device waits this long so the other devices have their audio in time. It grows when one needs more and stays until they are removed.">
            Main device delayed {alignment.toFixed(0)} ms to line them up
          </span>
        )}
      </div>
      {!known ? (
        <p className="followers-note">This engine plays on one device only. Update the engine to play on more.</p>
      ) : (
        <>
          {parked > 0 && (
            <p className="followers-note">
              Parked devices keep their settings and return muted when you raise the limit.
              {live > 0 && ` Removing a device in use brings back ${nameOf(devices, followers[live].device)} muted.`}
            </p>
          )}
          {reach && (
            <Hint as="div" className={"followers-scope" + (mainMuted ? " muted" : "")} role="status" text={reach.title}>
              {reach.text}
            </Hint>
          )}
          {rows.length > 0 && (
            <ul className="follower-list">
              {rows.map((r) => (
                <FollowerCard key={followerKey(r.config)} row={r} devices={devices} epoch={epoch} scope={scope} win={win} />
              ))}
            </ul>
          )}
          <div className="row">
            <label className="chip" htmlFor="follower-add" title={blocked ?? "A device to play on as well as the main one"}>
              <select id="follower-add" aria-label="Device to add" value={chosen} disabled={!!blocked || !connected} onChange={(e) => setPick(e.target.value)}>
                {candidates.length === 0 && <option value="">No device to add</option>}
                {candidates.map((d) => (
                  <option key={d.id} value={d.id}>
                    {deviceLabel(d, devices)}
                    {d.hdmi ? " (HDMI)" : d.loopback ? " (loopback)" : ""}
                  </option>
                ))}
              </select>
            </label>
            <button className="btn small" disabled={!!blocked || !chosen || !connected} onClick={() => st.addFollower(chosen)} title={blocked ?? "Add this device muted"}>
              <Plus />
              Add device
            </button>
            {blocked && <span className="hint">{blocked}</span>}
            {live === limit && !overBudget && (adjustable ? (
              <button type="button" className="btn small" disabled={!connected} onClick={showLimit}>Change limit in Advanced</button>
            ) : (
              <span className="hint">Update the engine to change the limit.</span>
            ))}
          </div>
          {overBudget && (
            <div className="notice warn" role="status">
              The devices in use may exceed the CPU budget. The estimate is approximate. A limit of {advice}{advice === 0 ? " (main only)" : ""} may avoid dropouts.{" "}
              <button type="button" className="btn small" disabled={!connected} onClick={showLimit}>Review in Advanced</button>
            </div>
          )}
          {addError && <ErrorLine text={addError} onClose={() => st.clearFollowerError("")} />}
          {win && (
            <p className="followers-note">
              Audivane keeps active DACs in sync even while muted. To use a DAC in another app, remove it here or release the DACs.
            </p>
          )}
          {live > 0 && (
            <p className="followers-note">
              Each device in use has its own processing. The Direct path and DSP off play on the main device only. A/B compare stays on the main device.
            </p>
          )}
          {capNote && <p className="followers-note">{capNote}</p>}
        </>
      )}
    </div>
  );
}
