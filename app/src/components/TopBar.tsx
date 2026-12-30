import { useEffect, useRef, useState } from "react";
import { BALANCE_MAX_DB, VOLUME_MAX_DB, VOLUME_MIN_DB, type VolumeStatus } from "../api/types";
import { fmtDb, fmtLevelDb } from "../lib/format";
import { dacHeadroomText } from "../lib/harmonics/signalPath";
import { balanceTaper, volumeSliderTaper } from "../lib/volume/taper";
import { abStoppedByOverload, topBarLabel } from "../lib/ab/abCompare";
import { volumeWritable, type VolumeGesture } from "../store/slices/volume";
import type { VolumeDraft } from "../store/types";
import { store, useApp } from "../store/store";
import { SKINS, setSkin, useSkin } from "../theme";
import { FineSlider } from "./FineSlider";
import { useDacHeadroom, useHeadroomCovered } from "./useLimiterMeter";
import { WHEEL_HINT } from "./sliderWheel";
import { Arrow, Brand, Check, Device, Speaker, ThemeIcon } from "./Icons";
import { PresetControl } from "./PresetMenu";
import { deviceLabel } from "../lib/device/devices";
import { clipMarks } from "../lib/volume/volumeSettings";
import { browserOutputs, isEngineUi, supportsSinkSelection } from "../lib/engineUi";

export { deviceLabel } from "../lib/device/devices";

export function DevicePicker({ className = "chip", id = "device" }: { className?: string; id?: string }) {
  const st = store();
  const device = useApp((s) => s.config?.device ?? "");
  const devices = useApp((s) => s.devices);
  const caps = useApp((s) => s.caps.devices);
  const browser = isEngineUi(useApp((s) => s.transport));
  if (browser) {
    const canSelect = supportsSinkSelection();
    const options = browserOutputs(devices, canSelect);
    const wanted = (devices.length && st.currentDevice()?.id) || device || "default";
    const value = options.some((o) => o.id === wanted) ? wanted : options[0].id;
    return (
      <label
        className={className}
        htmlFor={id}
        title={canSelect ? "Browser audio output" : "This browser does not let a page choose the audio output"}
      >
        <Device />
        <select id={id} aria-label="Output device" value={value} disabled={!canSelect} onChange={(e) => void st.setDevice(e.target.value)}>
          {options.map((o) => (
            <option key={o.id} value={o.id}>
              {o.label}
            </option>
          ))}
        </select>
      </label>
    );
  }
  const list = devices.length ? devices : [{ id: device, name: device || "No device", card: "", hdmi: false, loopback: false, active: true }];
  const value = (devices.length && st.currentDevice()?.id) || device;
  const known = list.some((d) => d.id === value);
  return (
    <label className={className} htmlFor={id} title={caps === false ? "This engine version cannot list devices yet" : "Output device"}>
      <Device />
      <select id={id} aria-label="Output device" value={value} disabled={caps !== true} onChange={(e) => void st.setDevice(e.target.value)}>
        {!known && device && <option value={device}>{device}</option>}
        {list.map((d) => (
          <option key={d.id} value={d.id}>
            {devices.length ? deviceLabel(d, devices) : d.name}
            {d.hdmi ? " (HDMI)" : d.loopback ? " (loopback)" : ""}
          </option>
        ))}
      </select>
    </label>
  );
}

/** What a volume control shows and how it may change: shared by the top
 *  bar and the tray popup, so both read and write the level the same way
 *  (`store.volumeView`, guarded gestures). */
export function useVolumeModel() {
  const st = store();
  useApp((s) => s.volumeDraft);
  const vs = useApp((s) => s.status?.volume ?? null);
  // Until the first status arrives the level is unknown: nothing is drawn
  // (never the top of the range, which reads as 0 dB).
  const haveStatus = useApp((s) => s.status !== null);
  // After a reconnect or a refused write the held status may be old: wait
  // for a current one (`store.volume()` is null until then).
  const fresh = useApp((s) => s.volumeFresh);
  // A daemon that predates volume revisions gets no writes from the app.
  const legacy = !!vs && !volumeWritable(vs);
  // A new connection remounts the sliders, ending any gesture in progress.
  const epoch = useApp((s) => s.connEpoch);
  // What the controls show, and the level state a gesture begins from.
  const view = st.volumeView();
  const v = view?.level ?? null;
  const begin = () => st.beginVolumeGesture(view);
  // The volume is digital on every path: bit-perfect only at unity.
  const bitPerfect = !!vs && vs.software_db === 0 && vs.balance_db === 0 && !vs.muted;
  const off = !v || !vs;
  const title = !haveStatus
    ? "Waiting for the engine"
    : legacy
      ? "Update the engine to adjust volume safely here. For now, use the system volume control."
      : vs && !fresh
        ? "Waiting for the engine"
        : !v || !vs ? "Volume needs a newer engine" : undefined;
  // -40..ceiling gets 80% of the travel; the rest reaches the engine's minimum.
  // A level below the reported range (an engine that reports its card's
  // floor) still shows where it is.
  const volTaper = volumeSliderTaper(vs?.min_db, vs?.max_db, v && vs ? v.volume_db : null, VOLUME_MIN_DB, VOLUME_MAX_DB);
  const volText = v && vs ? `${fmtLevelDb(v.volume_db)} dB` : "-";
  return { st, vs, v, epoch, begin, bitPerfect, off, title, volTaper, volText };
}

/** DIG next to the volume while the engine scales the signal: the volume
 *  is always digital (on Direct too), so the output is bit-perfect only at
 *  0 dB, centred and unmuted. The knob never writes the DAC's mixer. */
export function VolumeModeTag({ vs, v, bitPerfect }: { vs: VolumeStatus | null; v: VolumeDraft | null; bitPerfect: boolean }) {
  if (!vs || !v || bitPerfect) return null;
  return (
    <span className="sw" title="Digital volume: the engine scales the signal in 64-bit float before dither, on every path, so the output is not bit-perfect.">
      DIG
    </span>
  );
}

/** `balance`: false leaves the balance out (the medium top bar; Device keeps it). */
function VolumeControls({ balance = true }: { balance?: boolean } = {}) {
  const { st, vs, v, epoch, begin, bitPerfect, off, title, volTaper, volText } = useVolumeModel();
  // Digital, like the volume, on every path (DSP, Direct, Bypass).
  const BAL_TIP = "Balance is digital on every path, Direct and Bypass included: off centre the output is not bit-perfect.";
  const bal = v?.balance_db ?? 0;
  const balText = !v ? "-" : bal === 0 ? "C" : (bal < 0 ? "L " : "R ") + fmtLevelDb(Math.abs(bal));
  const balTaper = balanceTaper(BALANCE_MAX_DB);
  const hint = `Arrow keys or wheel: 0.5 dB, with Shift 0.1 dB, with Alt 0.01 dB; Page Up/Down: 6 dB. Double-click the value to type it. ${WHEEL_HINT}`;
  return (
    <>
      <div className="ctl" title={off ? title : hint}>
        <label htmlFor="vol">Vol</label>
        <div className="vol-col">
          <FineSlider
            key={`vol-${epoch}`}
            id="vol"
            label="Volume"
            value={v && vs ? v.volume_db : null}
            taper={volTaper}
            disabled={off}
            text={volText}
            title={off ? title : hint}
            marks={clipMarks(vs)}
            onBegin={begin}
            onChange={(db, mode, g) => st.setVolume({ volume_db: db }, mode, g as VolumeGesture | null)}
          />
          <VolumeCaption clipDb={vs?.amp_clip_db} volumeDb={v && vs ? v.volume_db : null} />
        </div>
        <VolumeModeTag vs={vs} v={v} bitPerfect={bitPerfect} />
      </div>
      {balance && <div className="ctl" title={off ? title : `${BAL_TIP} ${hint} Double-click the slider to centre.`}>
        <label htmlFor="bal">Bal</label>
        <FineSlider
          key={`bal-${epoch}`}
          id="bal"
          label="Balance"
          value={v ? bal : null}
          taper={balTaper}
          disabled={off}
          fillFrom="centre"
          text={balText}
          title={off ? title : `${BAL_TIP} ±3 dB takes 70% of the travel. Double-click to centre. ${WHEEL_HINT}`}
          onBegin={begin}
          onChange={(db, mode, g) => st.setVolume({ balance_db: db }, mode, g as VolumeGesture | null)}
          onReset={() => st.setVolume({ balance_db: 0 }, "commit", begin())}
        />
      </div>}
      <button
        className="icon-btn mute"
        aria-pressed={!!v?.muted}
        aria-label="Mute"
        title={!v || !vs ? title : v?.muted ? "Unmute" : "Mute"}
        disabled={!v || !vs}
        onClick={() => v && st.setVolume({ muted: !v.muted }, "commit", begin())}
      >
        <Speaker muted={!!v?.muted} />
      </button>
    </>
  );
}

/** Under the volume: where the amp clips, and the learned DAC headroom (only while there is some). */
export function VolumeCaption({ clipDb, volumeDb }: { clipDb: number | null | undefined; volumeDb: number | null }) {
  const { learned } = useDacHeadroom();
  const covered = useHeadroomCovered();
  const headroom = dacHeadroomText(learned, volumeDb, covered);
  if (clipDb == null && !headroom) return null;
  return (
    <div className="vol-cap">
      {clipDb != null && (
        <span className="c" title="From here up a full-scale recording clips the amp in Circuit Lab. Moves with Gain, the A/B side's level and the learned DAC headroom where the volume does not cover it.">
          Amp clips from {fmtDb(clipDb, 1)} dB
        </span>
      )}
      {headroom && (
        <span title={covered
          ? "The virtual DAC turns down for overs from room correction and EQ; the volume gives it back once it is at least that far down. Set on the Limiter page."
          : "The virtual DAC turns down for overs from room correction and EQ. With the Circuit Lab volume at a pot, a device's pot or after the path it is a cut at any volume: hot tracks play that much quieter. Set on the Limiter page."}>{headroom}</span>
      )}
    </div>
  );
}

export function ThemeMenu() {
  const skin = useSkin();
  const [open, setOpen] = useState(false);
  const root = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (!open) return;
    const off = (e: MouseEvent) => !root.current?.contains(e.target as Node) && setOpen(false);
    const esc = (e: KeyboardEvent) => e.key === "Escape" && setOpen(false);
    document.addEventListener("mousedown", off);
    document.addEventListener("keydown", esc);
    root.current?.querySelector<HTMLElement>('[aria-checked="true"]')?.focus();
    return () => {
      document.removeEventListener("mousedown", off);
      document.removeEventListener("keydown", esc);
    };
  }, [open]);
  const label = SKINS.find((x) => x.id === skin)?.label ?? "System";
  return (
    <div className="theme-menu" ref={root}>
      <button className="icon-btn" aria-haspopup="menu" aria-expanded={open} aria-label={`Theme: ${label}`} title={`Theme: ${label}`} onClick={() => setOpen(!open)}>
        <ThemeIcon />
      </button>
      {open && (
        <div className="menu right" role="menu" aria-label="Theme">
          <div className="label">Theme</div>
          {SKINS.map((s) => (
            <button
              key={s.id}
              className="item"
              role="menuitemradio"
              aria-checked={skin === s.id}
              onClick={() => {
                setSkin(s.id);
                setOpen(false);
              }}
            >
              <span className="check">{skin === s.id && <Check />}</span>
              <span className={`swatch sw-${s.id}`} />
              {s.label}
              {s.id === "system" && <span className="sub">follows the desktop</span>}
            </button>
          ))}
        </div>
      )}
    </div>
  );
}

/** The A/B side buttons and side B's label: shared by the top bars, the drawer and Remote. */
export function AbSwitch() {
  const st = store();
  const ab = useApp((s) => s.status?.ab ?? null);
  const abConfig = useApp((s) => s.config?.ab ?? null);
  const abCfg = !!abConfig;
  const abOff = useApp((s) => abStoppedByOverload(s.config?.ab, s.status?.overload));
  const bLabel = topBarLabel(abConfig);
  return (
    <>
      <div className="seg ab" role="group" aria-label="A/B compare">
        {(["a", "b"] as const).map((side) => (
          <button
            key={side}
            aria-pressed={abCfg && !ab?.blind && (ab?.current ?? "a") === side}
            disabled={!!ab?.blind}
            title={ab?.blind ? "A blind test is running: use its buttons in A/B compare" : abCfg ? `Listen to side ${side.toUpperCase()} (key ${side.toUpperCase()}; \` flips)` : "Set up side B in A/B compare"}
            onClick={() => {
              if (abCfg) return void st.abSelect(side);
              st.setView("ab");
            }}
          >
            {side.toUpperCase()}
          </button>
        ))}
      </div>
      {bLabel && (
        <button
          type="button"
          className={"ab-label" + (abOff ? " warn" : "")}
          title={abOff ? "A/B is off after a DSP overload: only A plays. Open A/B compare for details." : `Side B is ${bLabel.slice(3)}. Press \` to flip between A and B; click for the level and settings.`}
          onClick={() => {
            st.setView("ab");
          }}
        >
          {abOff ? "A/B off: overload" : bLabel}
        </button>
      )}
    </>
  );
}

const MenuIcon = () => (
  <svg className="i" viewBox="0 0 24 24" aria-hidden="true">
    <path d="M4 7h16M4 12h16M4 17h16" />
  </svg>
);

/** Opens and closes the drawer (compact and medium layouts). */
export function MenuButton({ open, onClick, buttonRef }: { open: boolean; onClick: () => void; buttonRef: React.RefObject<HTMLButtonElement | null> }) {
  return (
    <button ref={buttonRef} id="menu-btn" className="icon-btn menu-btn" aria-label="Menu" aria-controls="side" aria-expanded={open} onClick={onClick}>
      <MenuIcon />
    </button>
  );
}

function BypassButton() {
  const st = store();
  const bypass = useApp((s) => (s.config ? !s.config.dsp_enabled : false));
  return (
    <button className="btn bypass" aria-pressed={bypass} onClick={() => st.setBypass(!bypass)} title="Send audio straight to the DAC, untouched">
      <Arrow />
      Bypass
    </button>
  );
}

/**
 * The medium top bar (600 to 900 px), one row: menu, preset, A/B, Bypass,
 * level, mute and theme. The device chip is in the drawer's head, the
 * balance on the Device page. Below 760 px A/B and Bypass move to the
 * drawer's head too (narrow.css), so the level keeps a usable width.
 */
export function MediumTopBar({ drawerOpen, onMenu, menuRef }: { drawerOpen: boolean; onMenu: () => void; menuRef: React.RefObject<HTMLButtonElement | null> }) {
  const music = useApp((s) => !!s.music);
  const refused = useApp((s) => !!s.music?.refused);
  return (
    <header className="top medium-top">
      <MenuButton open={drawerOpen} onClick={onMenu} buttonRef={menuRef} />
      {!music && <PresetControl />}
      <div className="top-group top-switch">
        {!refused && <AbSwitch />}
        {!music && <BypassButton />}
      </div>
      <div className="top-group top-level">
        <VolumeControls balance={false} />
      </div>
      <ThemeMenu />
    </header>
  );
}

export function TopBar() {
  // Your music: no simulated device, presets, bypass or balance (and no A/B where it is refused).
  const music = useApp((s) => !!s.music);
  const refused = useApp((s) => !!s.music?.refused);
  return (
    <header className="top">
      <Brand />
      {!music && <DevicePicker />}
      {!music && <PresetControl />}
      <div className="spacer" />
      <div className="top-group">
        {!refused && <AbSwitch />}
        {!music && <BypassButton />}
      </div>
      <div className="top-group">
        <VolumeControls balance={!music} />
      </div>
      <ThemeMenu />
    </header>
  );
}
