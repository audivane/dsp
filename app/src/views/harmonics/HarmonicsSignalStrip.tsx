import { useEffect, useLayoutEffect, useRef, useState, type ReactNode } from "react";
import type { AmpGain, AmpProtection, HarmonicsVolumePosition } from "../../api/generated";
import { Knob, Plus } from "../../components/Icons";
import { fmtDb } from "../../lib/format";
import type { HarmonicsPath } from "../../lib/harmonics/harmonicsDevices";
import { loadPreset } from "../../lib/harmonics/outputStage";
import { positionText, ROLE_NAME, slotRole, type stripGroups } from "../../lib/harmonics/signalPath";
import { useApp } from "../../store/store";
import { fmtCircuitResistor, fmtOhm as fmtNominal } from "./HarmonicsOutputStage";
import { loadTitle } from "./HarmonicsPathPanelParts";

/** The selected slot: a fixed one, a device by id, or an empty slot to fill. */
export type Sel = "source" | "volume" | "load" | `dev:${string}` | "add:rec" | "add:pre" | "add:power";


export function SignalStrip({ path, names, groups, position, ampGain, ampProtection, ampAt, disabled, sel, collapsed, toggle, setPosition, systemName, edited, onOverflow }: {
  path: HarmonicsPath;
  names: string[];
  groups: ReturnType<typeof stripGroups>;
  position: HarmonicsVolumePosition;
  ampGain?: AmpGain;
  ampProtection?: AmpProtection;
  ampAt: number;
  disabled: boolean;
  sel: Sel;
  collapsed: boolean;
  toggle: (sel: Sel) => void;
  setPosition: (position: HarmonicsVolumePosition) => void;
  systemName: string;
  edited: boolean;
  /** Called with the strip's full width and the width it has when it does not fit and scrolls sideways (the medium layout then shows the list). */
  onOverflow?: (width: number, available: number) => void;
}) {
  const { devices } = path;
  const isOpen = (key: Sel) => key === sel && !collapsed;
  const volumeSelected = isOpen("volume");
  const volDb = useApp((s) => s.status?.volume?.volume_db ?? null);
  const volText = volDb === null ? "-" : fmtDb(volDb, 1);
  const volumeNode = (compact = false) => (
    <button type="button" className={"vnode" + (compact ? " compact" : "")} aria-pressed={volumeSelected} onClick={() => toggle("volume")}
      title={`Volume: ${positionText(position).toLowerCase()}. Select to move it.`}>
      <Knob className="knob" />
      {!compact && <span className="vl">Volume</span>}
      {!compact && <span className="vv mono">{volText}</span>}
    </button>
  );
  // Every place the volume can go keeps its room in the strip, shown or not, so selecting a slot never moves the boxes.
  const spot = (to: HarmonicsVolumePosition, title: string) => volumeSelected ? (
    <button type="button" className="vspot" title={title} aria-label={title} disabled={disabled} onClick={() => setPosition(to)}>
      <Knob className="knob" />
    </button>
  ) : <span className="vspot idle" aria-hidden="true" />;
  // An empty place on the strip reads as wire; the one after the load (nothing follows it) stays blank.
  const afterIdle = position.kind !== "after_harmonics" && !volumeSelected;
  const socket = (kind: "digital" | "pot" | "after_harmonics", title: string): ReactNode =>
    position.kind === kind ? volumeNode() : spot({ kind }, title);

  const factsOf = (index: number) => slotFacts(path, index, { position, ampGain, ampProtection, ampAt, volText });
  const slot = (index: number) => {
    const device = devices[index];
    const role = slotRole(device);
    const key: Sel = `dev:${device.id}`;
    const isVolume = position.kind === "device" && position.device === device.id;
    const canPot = (role === "preamp" || role === "power") && !!device.id;
    const pot = isVolume ? volumeNode(true) : canPot
      ? spot({ kind: "device", device: device.id! }, `Use the ${names[index]}'s own pot as the volume`) : null;
    return (
      <div className={"sp-slot-wrap" + (pot ? " with-pot" : "")}>
        {pot && <span className="pot-in">{pot}</span>}
        <button type="button" className={"sp-slot" + (pot ? " has-pot" : "")} aria-pressed={isOpen(key)} onClick={() => toggle(key)}
          data-slot-role={role}>
          <span className="role">{ROLE_NAME[role]}</span>
          <span className="name">{names[index]}</span>
          {factsOf(index).map((f, i) => <span key={i} className={"facts" + (f.tone ? " " + f.tone : "")}>{f.text}</span>)}
        </button>
      </div>
    );
  };
  const empty = (key: Sel, label: string, what?: string, title?: string) => (
    <button type="button" className={"sp-slot empty" + (what ? "" : " small")} aria-pressed={isOpen(key)} title={title ?? `Add a ${label.toLowerCase()}`}
      aria-label={title ?? `Add a ${label.toLowerCase()}`} disabled={disabled} onClick={() => toggle(key)}>
      <span className="plus"><Plus />{what ? <span className="lbl">{label}</span> : null}</span>
      {what && <span className="what">{what}</span>}
    </button>
  );

  type Item = { kind: string; node: ReactNode; w: string; foot?: string };
  const items: Item[] = [];
  const wire = (digital = false) => items.push({ kind: "wire", node: <div className={"wire" + (digital ? " digital" : "")} />, w: "minmax(var(--wmin), 36px)" });
  const SLOT_W = "minmax(var(--smin), 1fr)";
  const SOCK_W = "var(--sock)";
  for (const index of groups.recording) {
    items.push({ kind: "rec", node: slot(index), w: SLOT_W });
    wire();
  }
  items.push({ kind: "addrec", node: groups.recording.length ? empty("add:rec", "Recording", undefined, "Add another recording device")
    : empty("add:rec", "Recording", "tape, optional", "Add a recording device (tape): part of the record, at a fixed drive"), w: "auto" });
  wire();
  items.push({ kind: "sock", node: socket("digital", "Digital volume before Circuit Lab"), w: SOCK_W });
  wire(true);
  items.push({ kind: "source", node: (
    <button type="button" className="sp-slot" aria-pressed={isOpen("source")} onClick={() => toggle("source")} data-slot-role="source">
      <span className="role">Source (DAC)</span>
      <span className="name">Virtual DAC</span>
      <span className="facts">{sourceFacts(path)}</span>
    </button>
  ), w: SLOT_W });
  wire();
  items.push({ kind: "sock", node: socket("pot", "A passive pot before the first gain device"), w: SOCK_W });
  wire();
  groups.chain.forEach((index) => {
    if (index === groups.addPreAt) {
      items.push({ kind: "addpre", node: groups.chain.some((i) => slotRole(devices[i]) === "preamp") ? empty("add:pre", "Preamp", undefined, "Add another preamp")
        : empty("add:pre", "Preamp", "optional", "Add a preamp or line stage"), w: "auto" });
      wire();
    }
    const role = slotRole(devices[index]);
    items.push({ kind: role, node: slot(index), w: role === "power" ? "minmax(calc(var(--smin) + 16px), 1.3fr)" : SLOT_W });
    wire();
  });
  if (groups.addPreAt === devices.length) {
    items.push({ kind: "addpre", node: groups.chain.length ? empty("add:pre", "Preamp", undefined, "Add another preamp or line stage")
      : empty("add:pre", "Preamp", "optional", "Add a preamp or line stage"), w: "auto" });
    wire();
  }
  if (!groups.hasPower) {
    items.push({ kind: "addpower", node: empty("add:power", "Power amp", "optional", "Add a power or headphone amp"), w: "auto" });
    wire();
  }
  items.push({ kind: "load", node: (
    <button type="button" className="sp-slot load" aria-pressed={isOpen("load")} onClick={() => toggle("load")} data-slot-role="load">
      <span className="role">Load</span>
      <span className="name">{loadTitle(path.termination)}</span>
      <span className="facts">{loadFacts(path)}</span>
    </button>
  ), w: "minmax(calc(var(--smin) + 24px), 1.2fr)" });
  items.push({ kind: "wire", node: <div className={"wire digital" + (afterIdle ? " idle" : "")} />, w: "minmax(var(--wmin), 36px)" });
  items.push({ kind: "sock", node: socket("after_harmonics", "Volume after Circuit Lab"), w: SOCK_W });
  const col = (kind: string) => items.findIndex((x) => x.kind === kind) + 1;
  const loadCol = col("load");
  const sysEnd = loadCol - 1;

  // Keep the selected slot in view when the strip scrolls sideways.
  const scroller = useRef<HTMLDivElement>(null);
  const overflowRef = useRef(onOverflow);
  overflowRef.current = onOverflow;
  const [fade, setFade] = useState({ l: false, r: false });
  useLayoutEffect(() => {
    const el = scroller.current;
    if (!el) return;
    const update = () => {
      setFade({ l: el.scrollLeft > 2, r: el.scrollLeft + el.clientWidth < el.scrollWidth - 2 });
      if (overflowRef.current && el.scrollWidth > el.clientWidth) overflowRef.current(el.scrollWidth, el.clientWidth);
    };
    update();
    el.addEventListener("scroll", update, { passive: true });
    const ro = new ResizeObserver(update);
    ro.observe(el);
    return () => {
      el.removeEventListener("scroll", update);
      ro.disconnect();
    };
  }, []);
  useEffect(() => {
    scroller.current?.querySelector<HTMLElement>('.sp-grid [aria-pressed="true"]')?.scrollIntoView({ block: "nearest", inline: "nearest" });
  }, [sel]);

  return (
    <div ref={scroller} className={"sp-scroll" + (fade.l ? " more-l" : "") + (fade.r ? " more-r" : "")}>
      <div className="sp-grid" role="group" aria-label="Signal path" style={{ gridTemplateColumns: items.map((x) => x.w).join(" ") }}>
        <div className="sp-bracket" style={{ gridColumn: `1 / ${sysEnd}` }}>
          <span title={systemName}>System{edited && <span className="edited"> · edited</span>}</span>
        </div>
        <div className="sp-bracket kept" style={{ gridColumn: `${loadCol} / ${loadCol + 1}` }} title="The load is set once and kept when you load another system"><span><span className="sp-long">Shared load</span><span className="sp-short">Kept</span></span></div>
        {items.map((x, i) => <div key={i} className={"sp-cell" + (x.kind === "sock" ? " vsock" + (i === items.length - 1 && afterIdle ? " end" : "") : "")} style={{ gridColumn: i + 1 }}>{x.node}</div>)}
      </div>
    </div>
  );
}

export type SlotFact = { text: string; tone?: "vol" | "flag" };

/** A device slot's lines under its name: the model, then the amp's switches and trim, or that it holds the volume. */
export function slotFacts(path: HarmonicsPath, index: number, { position, ampGain, ampProtection, ampAt, volText }: {
  position: HarmonicsVolumePosition;
  ampGain?: AmpGain;
  ampProtection?: AmpProtection;
  ampAt: number;
  volText: string;
}): SlotFact[] {
  const device = path.devices[index];
  if (device.kind === "load_box") return [{ text: `Pad ${fmtDb(-device.pad_db, 0)} dB` }];
  const role = slotRole(device);
  const facts: SlotFact[] = [{
    text: device.active_model === "circuit" ? `Physical, ${({ auto: "Auto", low: "Low", standard: "Standard", high: "High", highest: "Highest", output: "at output rate" } as const)[device.circuit?.solver_rate ?? "standard"]}` : "Parametric",
  }];
  if (role === "recording") {
    facts.push({ text: "Fixed drive" });
    return facts;
  }
  const extra: string[] = [];
  if (index === ampAt && ampGain && ampGain !== "unity") extra.push(`Gain ${ampGain === "plus3" ? "+3" : "+6"} dB`);
  if (index === ampAt && ampProtection === "limiter") extra.push("Limiter");
  const isVolume = position.kind === "device" && position.device === device.id;
  if (!isVolume && device.trim_db) extra.push(`Trim ${fmtDb(device.trim_db, 1)} dB`);
  if (extra.length) facts.push({ text: extra.join(", ") });
  if (isVolume) facts.push({ text: `Volume pot, ${volText} dB`, tone: "vol" });
  return facts;
}

/** The Source slot's line. */
export const sourceFacts = (path: HarmonicsPath) => `${path.source.peak_v.toFixed(2)} V peak, ${fmtCircuitResistor(path.source.impedance_ohm)}`;

export function loadFacts(path: HarmonicsPath): string {
  const t = path.termination;
  if (t.kind === "line") return "Line level";
  if (t.load.kind === "resistor") return "Same at every frequency";
  if (t.load.kind === "curve") return `Imported, ${t.load.points.length} points`;
  const p = loadPreset(t.load.id);
  return p ? `${fmtNominal(p.nominal_ohm)} nominal` : "";
}
