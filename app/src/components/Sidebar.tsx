import { useEffect, useState } from "react";
import { convList, irKey, irName, irPaths } from "../lib/chain";
import { abStoppedByOverload, describeB } from "../lib/ab/abCompare";
import { fmtTaps } from "../lib/format";
import { convSummary, irTaps, outputSummary, upsamplingSummary } from "../lib/summary";
import { crossfeedSummary, dcBlockSummary, harmonicsSummary, limiterSummary, pitchPageOn, pitchPageSummary, stagesOn } from "../lib/effects";
import { tiltStageSummary } from "../lib/eq/tilt";
import { STAGE_NAME, store, useApp, type StageId, type ViewId } from "../store/store";
import { Chevron, Power } from "./Icons";
import { liveFollowers } from "../lib/device/followers";
import { deviceName } from "../lib/device/devices";
import { windowsDriverMissing } from "../lib/device/windowsDriver";
import { BLIND_ENTRY_TITLE, canEnterPath, enterPath } from "../lib/signalPath/navigation";
import { SIDE_STAGES, sideReading } from "../lib/signalPath/route";
import type { EngineConfig } from "../api/types";

/**
 * The read-only Main signal path. It cannot be opened during a blind test:
 * leaving A/B compare would end the run.
 */
function PathItem() {
  const view = useApp((s) => s.view);
  const blocked = useApp((s) => !canEnterPath(s));
  const sub = useApp((s) => pathSub(s));
  const active = view === "chain";
  return (
    <div className={"nav-item" + (active ? " active" : "")}>
      <span className="pwr-gap" />
      <button
        className="nav-main"
        aria-current={active ? "page" : undefined}
        aria-disabled={blocked || undefined}
        title={blocked ? BLIND_ENTRY_TITLE : "Every stage in order, A and B, and what plays now"}
        onClick={() => {
          if (!blocked) enterPath(store());
        }}
      >
        <span className="nav-name">Signal path</span>
        <span className="nav-sub">{sub}</span>
      </button>
    </div>
  );
}

/** The Signal path item's line, from the settings alone (no live claim). */
function pathSub(s: { config: EngineConfig | null }): string {
  const cfg = s.config;
  if (!cfg) return "";
  if (!cfg.dsp_enabled) return "Bypass is on";
  if (cfg.ab) return `Main · A/B, B: ${describeB(cfg.ab).title}`;
  const n = [...SIDE_STAGES].filter((id) => sideReading(id, cfg.chain, {}).on).length;
  return `Main · ${n} of ${SIDE_STAGES.size} stages on`;
}

/** One of the effect stages: its power button turns it on/off and keeps its settings. */
function StageItem({ id, sub, on }: { id: StageId; sub: string; on: boolean }) {
  const st = store();
  const missing = useApp((s) => s.stageCaps[id] === false);
  const name = STAGE_NAME[id];
  if (missing) return <Item id={id} stage name={name} sub="Needs an engine update" power={false} />;
  return <Item id={id} stage name={name} sub={sub} power={on} onPower={() => st.setStageEnabled(id, !on)} />;
}

function Item({
  id,
  name,
  sub,
  power,
  onPower,
  extra,
  stage,
  powerTitle,
  powerLabel,
  tag,
}: {
  id: ViewId;
  name: string;
  sub: string;
  power?: boolean;
  onPower?: () => void;
  extra?: React.ReactNode;
  stage?: boolean;
  powerTitle?: string;
  /** The power button's accessible name (default: "<name> on"). */
  powerLabel?: string;
  /** A short visible scope beside the name, e.g. whose stage the power button switches. */
  tag?: string;
}) {
  const view = useApp((s) => s.view);
  const st = store();
  return (
    <div className={"nav-item" + (stage ? " stage" : "") + (view === id ? " active" : "") + (power === false ? " off" : "")}>
      {onPower ? (
        <button className="pwr" aria-pressed={!!power} aria-label={powerLabel ?? `${name} on`} title={powerTitle ?? (power ? `Turn ${name} off` : `Turn ${name} on`)} onClick={onPower}>
          <Power />
        </button>
      ) : (
        <span className="pwr-gap" />
      )}
      <button className="nav-main" aria-current={view === id ? "page" : undefined} onClick={() => st.setView(id)}>
        <span className="nav-name">
          {name}
          {tag && (
            <span className="nav-scope" aria-hidden="true">
              {tag}
            </span>
          )}
        </span>
        <span className="nav-sub" title={sub}>
          {sub}
        </span>
      </button>
      {extra}
    </div>
  );
}

export function Sidebar() {
  const st = store();
  const cfg = useApp((s) => s.config);
  const status = useApp((s) => s.status);
  const clipNoLimiter = useApp((s) => s.clipNoLimiter);
  const irInfo = useApp((s) => s.irInfo);
  const devices = useApp((s) => s.devices);
  const presetsCap = useApp((s) => s.caps.presets);
  const eqTarget = useApp((s) => s.eqTarget);
  const [convOpen, setConvOpen] = useState(true);
  const harmonicsPresets = useApp((s) => s.harmonicsPresets);
  const harmonicsCircuitPresets = useApp((s) => s.harmonicsCircuitPresets);
  // Layer names for the harmonics summary.
  const harmonicsOn = !!cfg?.chain.harmonics?.enabled;
  useEffect(() => {
    if (harmonicsOn) void st.loadHarmonicsPresets().catch(() => undefined);
  }, [harmonicsOn, st]);
  if (!cfg) return <nav className="side" aria-label="Signal path" />;
  const bypass = !cfg.dsp_enabled;
  const eq = cfg.chain.eq;
  const irs = convList(cfg.chain);
  // The room calibration's item is the daemon's: its own power button
  // switches the calibration, the stage's the whole stage (with the
  // calibration too, when one is loaded).
  const userIrs = irs.filter((c) => !c.calibration);
  const hasCal = userIrs.length < irs.length;
  const calOn = status?.calibration?.enabled ?? cfg.calibration?.enabled ?? true;
  const convOn = (hasCal ? irs : userIrs).some((c) => c.enabled);
  const calTitle = "Room calibration on/off (off also mutes its followers)";
  const stageTitle = hasCal ? (convOn ? "Turn convolution and the room calibration off" : "Turn convolution and the room calibration on") : undefined;
  const setConvStage = () => {
    if (!hasCal) {
      void st.setConvEnabled(!convOn);
    } else if (convOn) {
      void st.setConvEnabled(false);
      void st.setCalibrationEnabled(false);
    } else {
      void st.setCalibrationEnabled(true);
      void st.setConvEnabled(true);
    }
  };
  const ups = cfg.chain.upsampler;
  // What the engine runs now, when the DSP path is live: the summary shows
  // that (a fallback or a fractional landing) rather than the target.
  const upsLive =
    status && cfg.dsp_enabled && status.active_sink !== "direct" && (status.state === "playing" || status.state === "ready") && status.rate_ratio
      ? { graphRate: status.graph_rate, outputRate: status.output_rate, ratio: status.rate_ratio, bridge: status.fractional_bridges?.[status.ab?.current === "b" ? 1 : 0] }
      : null;
  const dev = devices.length ? st.currentDevice() : undefined;
  const eqSub = (() => {
    if (!eq) return "Off";
    if (!eq.left && !eq.right) {
      if (!eq.linked_enabled) return "L+R off";
      return `${eq.bands.length} ${eq.bands.length === 1 ? "band" : "bands"} · L+R`;
    }
    const parts = [eq.linked_enabled ? `L+R ${eq.bands.length}` : "L+R off"];
    if (eq.left) parts.push(eq.left.enabled ? `L ${eq.left.bands.length}` : "L off");
    if (eq.right) parts.push(eq.right.enabled ? `R ${eq.right.bands.length}` : "R off");
    return parts.join(" · ");
  })();
  const tilt = tiltStageSummary(eq);
  const eqSubFull = eq && tilt ? `${eqSub} · ${tilt}` : eqSub;
  const on = stagesOn(cfg.chain);
  const ab = cfg.ab;
  const abSub = !ab
    ? "Off"
    : abStoppedByOverload(ab, status?.overload)
      ? `B: ${describeB(ab).title} · stopped (overload)`
      : `B: ${describeB(ab).title} · ${ab.level.mode === "manual" ? "manual level" : ab.level.mode === "measured" ? "measured match" : ab.level.mode === "off" ? "no level match" : "analytic match"}`;
  const followers = liveFollowers(cfg.outputs).length;
  // Once other devices exist, the EQ power button says it is the main output's.
  const eqScoped = (cfg.outputs?.followers.length ?? 0) > 0 || eqTarget !== null;
  const devSub = `${dev ? deviceName(dev) : cfg.device}${status?.format ? " · " + status.format.toUpperCase().replace("_3", " 3-byte") : ""}${followers ? ` · +${followers} ${followers === 1 ? "device" : "devices"}` : ""}`;

  return (
    <nav className={"side" + (bypass ? " bypassed" : "")} aria-label="Signal path">
      <PathItem />
      <div className="side-label">Stages</div>
      <StageItem id="dc_block" sub={dcBlockSummary(cfg.chain.dc_block)} on={on.dc_block} />
      <StageItem id="pitch" sub={pitchPageSummary(cfg.chain.pitch, cfg.varispeed)} on={pitchPageOn(cfg.chain.pitch, cfg.varispeed)} />
      <StageItem id="crossfeed" sub={crossfeedSummary(cfg.chain.crossfeed)} on={on.crossfeed} />
      <Item
        id="eq"
        stage
        name="Parametric EQ"
        sub={eqSubFull}
        power={!!eq}
        onPower={() => st.setEqEnabled(!eq)}
        tag={eqScoped ? "Main" : undefined}
        powerLabel={eqScoped ? "Main EQ on" : undefined}
        powerTitle={eqScoped ? (eq ? "Turn the main output's EQ off. Devices set to Follow lose it too; Off and Own keep theirs." : "Turn the main output's EQ on. Devices set to Follow play it too.") : undefined}
      />
      <Item
        id="conv"
        stage
        name="Convolution"
        sub={convSummary(cfg, irInfo)}
        power={convOn}
        onPower={irs.length ? setConvStage : undefined}
        powerTitle={stageTitle}
        extra={
          <button className="icon-btn" aria-expanded={convOpen} aria-label="Show impulse responses" onClick={() => setConvOpen(!convOpen)}>
            <Chevron className={"chev" + (convOpen ? " open" : "")} />
          </button>
        }
      />
      {convOpen && (
        <div className="slots">
          {irs.map((c, i) => {
            const taps = irTaps(c, irInfo);
            // `setIr` counts the user's items only.
            const u = userIrs.indexOf(c);
            return (
              <div key={irKey(c) + i} className={"slot" + ((c.calibration ? calOn : c.enabled) ? "" : " off")}>
                {c.calibration ? (
                  <button className="pwr" aria-pressed={calOn} aria-label="Room calibration on" title={calTitle} onClick={() => void st.setCalibrationEnabled(!calOn)}>
                    <Power />
                  </button>
                ) : (
                  <button className="pwr" aria-pressed={c.enabled} aria-label={`${irName(c)} on`} onClick={() => st.setIr(u, { enabled: !c.enabled })}>
                    <Power />
                  </button>
                )}
                <span className="slot-name" title={irPaths(c).join("\n")}>
                  {irName(c)}
                </span>
                {taps !== null && <span className="slot-len mono">{fmtTaps(taps)}</span>}
              </div>
            );
          })}
          <button className="link-btn" onClick={() => void st.addImpulseResponse()}>
            + Add impulse response
          </button>
        </div>
      )}
      <Item id="ups" stage name="Upsampling" sub={upsamplingSummary(ups, upsLive)} power={ups.target !== "off"} onPower={() => st.setUpsamplingEnabled(ups.target === "off")} />
      <StageItem id="harmonics" sub={harmonicsSummary(cfg.chain.harmonics, harmonicsPresets ?? undefined, harmonicsCircuitPresets ?? undefined)} on={on.harmonics} />
      {/* The output limiter always runs: no power button. */}
      <Item id="limiter" stage name={STAGE_NAME.limiter} sub={clipNoLimiter ? "Off · the output clipped" : limiterSummary(cfg.chain.limiter)} power />
      <Item id="out" name="Output" sub={outputSummary(cfg, status?.format)} />
      {bypass && <p className="bypass-note">Bypass is on: all stages are skipped.</p>}
      <div className="side-label">Setup</div>
      {/* Without the Windows driver there are no Audivane outputs to route to. */}
      {!windowsDriverMissing(status) && <Item id="routing" name="Routing" sub={cfg.routing.mode === "system" ? "System-wide" : `Selected apps · ${cfg.routing.rules.length} ${cfg.routing.rules.length === 1 ? "rule" : "rules"}`} />}
      <Item id="ab" name="A/B compare" sub={presetsCap === false && !ab ? "Off" : abSub} />
      <Item id="device" name="Device" sub={devSub} />
    </nav>
  );
}
