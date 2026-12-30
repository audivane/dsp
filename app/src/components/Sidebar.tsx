import { createContext, useContext, useEffect, useRef, useState } from "react";
import { convList, irKey, irName, irPaths } from "../lib/chain";
import { abStoppedByOverload, describeB } from "../lib/ab/abCompare";
import { fmtTaps } from "../lib/format";
import { convSummary, irTaps, outputSummary, upsamplingSummary } from "../lib/summary";
import { stemsSummary } from "../lib/stems";
import { crossfeedSummary, harmonicsSummary, limiterSummary, pitchPageOn, pitchPageSummary, stagesOn } from "../lib/effects";
import { tiltStageSummary } from "../lib/eq/tilt";
import { desktopFiles } from "../store/mainView";
import { STAGE_NAME } from "../store/shared";
import type { StageId, ViewId } from "../store/types";
import { store, useApp } from "../store/store";
import { Chevron, Close, Power } from "./Icons";
import { AbSwitch, DevicePicker } from "./TopBar";
import { liveFollowers } from "../lib/device/followers";
import { deviceName } from "../lib/device/devices";
import { windowsDriverMissing } from "../lib/device/windowsDriver";
import { engineSupports, isEngineUi } from "../lib/engineUi";
import { codecConflicts, codecSummary } from "../lib/liveCodec";
import { useBrowserStems } from "../views/player/BrowserStems";
import { useBrowserSpeaker } from "../views/player/BrowserSpeaker";
import { canEditSpeaker, doubleCorrection, speakerConflicts, speakerSummary } from "../lib/speaker";
import { STEMS_ENABLED } from "../lib/features";

/** In the drawer: picking a page closes the drawer and shows that page. */
interface DrawerNav {
  onNavigate: () => void;
}
const NavContext = createContext<DrawerNav | null>(null);

/** One of the effect stages: its power button turns it on/off and keeps its settings. */
function StageItem({ id, sub, on, blocked }: { id: StageId; sub: string; on: boolean; blocked?: boolean }) {
  const st = store();
  const missing = useApp((s) => s.stageCaps[id] === false);
  const name = STAGE_NAME[id];
  if (missing) return <Item id={id} stage name={name} sub="Needs an engine update" power={false} />;
  return <Item id={id} stage name={name} sub={sub} power={on} powerDisabled={blocked && !on} onPower={() => st.setStageEnabled(id, !on)} />;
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
  powerDisabled,
  tag,
}: {
  id: ViewId;
  name: string;
  sub?: string;
  power?: boolean;
  onPower?: () => void;
  extra?: React.ReactNode;
  stage?: boolean;
  powerTitle?: string;
  /** The power button's accessible name (default: "<name> on"). */
  powerLabel?: string;
  powerDisabled?: boolean;
  /** A short visible scope beside the name, e.g. whose stage the power button switches. */
  tag?: string;
}) {
  const nav = useContext(NavContext);
  const current = useApp((s) => s.view === id || (id === "ab" && s.view === "codec"));
  const st = store();
  return (
    <div className={"nav-item" + (stage ? " stage" : "") + (current ? " active" : "") + (power === false ? " off" : "")}>
      {onPower ? (
        <button className="pwr" disabled={powerDisabled} aria-pressed={!!power} aria-label={powerLabel ?? `${name} on`} title={powerTitle ?? (power ? `Turn ${name} off` : `Turn ${name} on`)} onClick={onPower}>
          <Power />
        </button>
      ) : (
        <span className="pwr-gap" />
      )}
      <button
        className="nav-main"
        aria-current={current ? "page" : undefined}
        onClick={() => {
          st.setView(id);
          nav?.onNavigate();
        }}
      >
        <span className="nav-name">
          {name}
          {tag && (
            <span className="nav-scope" aria-hidden="true">
              {tag}
            </span>
          )}
        </span>
        {sub && sub !== "Off" && sub !== "No model loaded" && (
          <span className="nav-sub" title={sub}>{sub}</span>
        )}
      </button>
      {extra}
    </div>
  );
}

/** The sidebar as a drawer, below 901 px (the compact and medium layouts). */
export interface SidebarDrawer {
  open: boolean;
  /** Which narrow layout: its head carries what that top bar leaves out. */
  layout: "compact" | "medium";
  /** Escape, the backdrop or the close button. */
  onClose: () => void;
  /** A page was picked: the drawer closes and the page shows. */
  onNavigate: () => void;
}

/** DSP on (the chain runs) or Bypass (straight to the DAC). */
function ProcessingSeg() {
  const st = store();
  const bypass = useApp((s) => (s.config ? !s.config.dsp_enabled : false));
  return (
    <div className="seg" role="group" aria-label="Processing">
      <button aria-pressed={!bypass} onClick={() => bypass && st.setBypass(false)} title="Run the signal path">
        DSP
      </button>
      <button aria-pressed={bypass} onClick={() => !bypass && st.setBypass(true)} title="Send audio straight to the DAC, untouched">
        Bypass
      </button>
    </div>
  );
}

function DrawerHead({ drawer }: { drawer: SidebarDrawer }) {
  const remote = useApp((s) => s.view === "remote");
  return (
    <>
      <div className="drawer-head">
        <span className="drawer-title">Audivane DSP</span>
        <button className="icon-btn" aria-label="Close menu" onClick={drawer.onClose}>
          <Close />
        </button>
      </div>
      {drawer.layout === "medium" && (
        <div className="drawer-quick quick-device">
          <DevicePicker id="drawer-device" />
        </div>
      )}
      <div className="drawer-quick quick-switch">
        <AbSwitch />
        <ProcessingSeg />
      </div>
      <div className={"nav-item" + (remote ? " active" : "")}>
        <span className="pwr-gap" />
        <button
          className="nav-main"
          aria-current={remote ? "page" : undefined}
          onClick={() => {
            store().setView("remote");
            drawer.onNavigate();
          }}
          data-drawer-first
        >
          <span className="nav-name">Remote</span>
        </button>
      </div>
    </>
  );
}

/** Escape closes the open drawer; opening it puts the focus inside. */
function useDrawerFocus(drawer: SidebarDrawer | undefined, nav: React.RefObject<HTMLElement | null>) {
  const open = !!drawer?.open;
  const close = useRef(drawer?.onClose);
  close.current = drawer?.onClose;
  useEffect(() => {
    if (!open) return;
    nav.current?.querySelector<HTMLElement>("[data-drawer-first]")?.focus();
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape" || e.defaultPrevented) return;
      e.preventDefault();
      close.current?.();
    };
    document.addEventListener("keydown", onKey);
    return () => document.removeEventListener("keydown", onKey);
  }, [open, nav]);
}

/** The left rail on wide screens; the drawer when `drawer` is given. */
export function Sidebar({ drawer }: { drawer?: SidebarDrawer } = {}) {
  const navRef = useRef<HTMLElement>(null);
  useDrawerFocus(drawer, navRef);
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
  const music = useApp((s) => s.music);
  const transport = useApp((s) => s.transport);
  const engineUi = isEngineUi(transport);
  const offline = useBrowserSpeaker();
  const stems = useBrowserStems();
  // Layer names for the harmonics summary.
  const harmonicsOn = !!cfg?.chain.harmonics?.enabled;
  useEffect(() => {
    if (harmonicsOn) void st.loadHarmonicsPresets().catch(() => undefined);
  }, [harmonicsOn, st]);
  const navProps = {
    ref: navRef,
    "aria-label": "Signal path",
    ...(drawer ? { id: "side", inert: !drawer.open } : {}),
  };
  const drawerClass = drawer ? " drawer" + (drawer.open ? " open" : "") : "";
  /** In the drawer: the backdrop, and the drawer's navigation for its items. */
  const wrap = (nav: React.ReactElement) =>
    drawer ? (
      <NavContext.Provider value={{ onNavigate: drawer.onNavigate }}>
        {drawer.open && <div className="drawer-backdrop" aria-hidden="true" onClick={drawer.onClose} />}
        {nav}
      </NavContext.Provider>
    ) : (
      nav
    );
  if (!cfg) return wrap(<nav className={"side" + drawerClass} {...navProps}>{drawer && <DrawerHead drawer={drawer} />}</nav>);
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
      return `${eq.bands.length} ${eq.bands.length === 1 ? "band" : "bands"} / L+R`;
    }
    const parts = [eq.linked_enabled ? `L+R ${eq.bands.length}` : "L+R off"];
    if (eq.left) parts.push(eq.left.enabled ? `L ${eq.left.bands.length}` : "L off");
    if (eq.right) parts.push(eq.right.enabled ? `R ${eq.right.bands.length}` : "R off");
    return parts.join(" / ");
  })();
  const tilt = tiltStageSummary(eq);
  const eqSubFull = eq && tilt ? `${eqSub} / ${tilt}` : eqSub;
  const codecFault = status?.codec_fault;
  const on = stagesOn(cfg.chain);
  const speaker = cfg.chain.speaker;
  const speakerPower = speaker && (speaker.enabled || (!Object.values(speakerConflicts(cfg)).some(Boolean) && !doubleCorrection(cfg)));
  const stemsCfg = cfg.stems;
  const stemsStatus = status?.stems;
  const ab = cfg.ab;
  const abSub = !ab
    ? "Off"
    : abStoppedByOverload(ab, status?.overload)
      ? `B: ${describeB(ab).title} / stopped (overload)`
      : `B: ${describeB(ab).title} / ${ab.level.mode === "manual" ? "manual level" : ab.level.mode === "measured" ? "measured match" : ab.level.mode === "off" ? "no level match" : "analytic match"}`;
  const followers = engineUi ? 0 : liveFollowers(cfg.outputs).length;
  // Once other devices exist, the EQ power button says it is the main output's.
  const eqScoped = !engineUi && ((cfg.outputs?.followers.length ?? 0) > 0 || eqTarget !== null);
  const devSub = `${dev ? deviceName(dev) : cfg.device}${status?.format ? " / " + status.format.toUpperCase().replace("_3", " 3-byte") : ""}${followers ? ` / +${followers} ${followers === 1 ? "device" : "devices"}` : ""}`;

  if (music) {
    // Your music: its own page and A/B compare; every other page is hidden.
    const snap = music.snap;
    const musicSub = music.refused
      ? "Not available on this device"
      : !snap?.file
        ? "Choose a file"
        : snap.render
          ? "Rendering side B"
          : snap.pair
            ? "Side B ready"
            : snap.passage
              ? "Side B not ready"
              : "Choose a passage";
    return wrap(
      <nav className={"side" + drawerClass} {...navProps}>
        {drawer && <DrawerHead drawer={drawer} />}
        <Item id="music" name="Your music" sub={musicSub} />
        {!music.refused && <Item id="ab" name="A/B compare" sub={abSub} />}
      </nav>,
    );
  }

  return wrap(
    <nav className={"side" + (bypass ? " bypassed" : "") + drawerClass} {...navProps}>
      {drawer && <DrawerHead drawer={drawer} />}
      {engineUi && <Item id="player" name="Player" />}
      {desktopFiles(transport) && (
        <Item id="files" name="Files" />
      )}
      <div className="side-label">Stages</div>
      {stems ? (
        <Item id="stems" stage name="Stems" sub={stems.summary}
          power={stems.enabled} onPower={stems.toggle} powerLabel="Toggle Stems" />
      ) : STEMS_ENABLED && (
        <Item
          id="stems"
          stage
          name="Stems"
          sub={stemsSummary(stemsCfg, stemsStatus)}
          power={!!stemsCfg?.enabled}
          onPower={stemsCfg?.model ? () => st.editStems({ enabled: !stemsCfg?.enabled }) : undefined}
          powerTitle={stemsCfg?.enabled ? "Turn stems off: the source plays undelayed" : "Turn stems on"}
        />
      )}
      <StageItem id="opus" sub={codecFault ? "Muted · check input" : codecSummary(cfg.chain.codec)}
        on={!!cfg.chain.codec?.enabled} blocked={Object.values(codecConflicts(cfg, engineUi)).some(Boolean)} />
      <StageItem id="pitch" sub={pitchPageSummary(cfg.chain.pitch, cfg.varispeed)} on={pitchPageOn(cfg.chain.pitch, cfg.varispeed)} />
      {offline && (
        <Item id="speaker" stage name="Virtual speaker" tag="Export"
          sub={offline.settings.model?.name ?? "No model loaded"}
          power={offline.settings.enabled}
          powerTitle={offline.settings.model ? undefined : "Choose a speaker model"}
          onPower={offline.settings.model ? () => offline.change({ enabled: !offline.settings.enabled }) : () => st.setView("speaker")}
        />
      )}
      {canEditSpeaker(transport) && (
        <Item id="speaker" stage name="Virtual speaker"
          sub={status?.speaker_fault ? "Muted · check model" : speakerSummary(speaker)}
          power={!!speaker?.enabled}
          powerDisabled={!!speaker && !speakerPower}
          powerTitle={!speaker ? "Choose a speaker model" : !speakerPower ? "Open Virtual speaker to check playback settings" : undefined}
          onPower={speaker ? () => void st.editSpeaker(speaker.path, { enabled: !speaker.enabled }) : () => st.setView("speaker")}
        />
      )}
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
      <StageItem id="limiter" on={on.limiter} sub={clipNoLimiter ? "Output clipped" : limiterSummary(cfg.chain.limiter)} />
      <Item id="out" name="Output" sub={outputSummary(cfg, status?.format)} />
      <Item id="visualizer" name="Visualizer" />
      {bypass && <p className="bypass-note">Bypass is on: all stages are skipped.</p>}
      <div className="side-label">Setup</div>
      {/* Without the Windows driver there are no Audivane outputs to route to. */}
      {engineSupports(transport, "route") && !windowsDriverMissing(status) && <Item id="routing" name="Routing" sub={cfg.routing.mode === "system" ? "System-wide" : `Selected apps / ${cfg.routing.rules.length} ${cfg.routing.rules.length === 1 ? "rule" : "rules"}`} />}
      <Item id="ab" name="A/B compare" sub={presetsCap === false && !ab ? "Off" : abSub} />
      <Item id="device" name="Device" sub={devSub} />
    </nav>
  );
}
