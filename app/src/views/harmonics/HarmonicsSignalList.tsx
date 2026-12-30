// The signal path as a vertical list, for the compact layout (and a medium
// one the strip does not fit): one row per slot in signal order, the volume
// at its place, the add points where the strip has them. A row opens its
// slot's panel as a detail (HarmonicsSignalPath.tsx).

import { useEffect, useRef, type ReactNode } from "react";
import type { AmpGain, AmpProtection, HarmonicsVolumePosition } from "../../api/generated";
import { Chevron, Knob, Plus } from "../../components/Icons";
import { fmtDb } from "../../lib/format";
import type { HarmonicsPath } from "../../lib/harmonics/harmonicsDevices";
import { positionText, ROLE_NAME, slotRole, type stripGroups } from "../../lib/harmonics/signalPath";
import { useApp } from "../../store/store";
import { loadTitle } from "./HarmonicsPathPanelParts";
import { loadFacts, slotFacts, sourceFacts, type Sel } from "./HarmonicsSignalStrip";

export function SignalList({ path, names, groups, position, ampGain, ampProtection, ampAt, disabled, sel, open, systemName, edited, onWidth }: {
  path: HarmonicsPath;
  names: string[];
  groups: ReturnType<typeof stripGroups>;
  position: HarmonicsVolumePosition;
  ampGain?: AmpGain;
  ampProtection?: AmpProtection;
  ampAt: number;
  disabled: boolean;
  /** The slot last opened: marked, and its row is the one Back returns to. */
  sel: Sel;
  open: (sel: Sel) => void;
  systemName: string;
  edited: boolean;
  /** The list's width as it changes, px (the medium layout goes back to the strip once it fits). */
  onWidth?: (width: number) => void;
}) {
  const { devices } = path;
  const volDb = useApp((s) => s.status?.volume?.volume_db ?? null);
  const volText = volDb === null ? "-" : fmtDb(volDb, 1);
  const ref = useRef<HTMLOListElement>(null);
  useEffect(() => {
    const el = ref.current;
    if (!el || !onWidth) return;
    const ro = new ResizeObserver(() => onWidth(el.clientWidth));
    ro.observe(el);
    return () => ro.disconnect();
  }, [onWidth]);

  type Row = { key: Sel; role: string; name: ReactNode; facts?: { text: string; tone?: "vol" | "flag" }[]; level?: ReactNode; tone?: "vol" | "add" | "load"; label?: string };
  const rows: Row[] = [];
  const volumeRow = () => rows.push({
    key: "volume", role: "Volume", name: positionText(position), tone: "vol",
    level: <span className="vol">{volText} dB</span>, label: `Volume, ${positionText(position).toLowerCase()}, ${volText} dB`,
  });
  const device = (index: number) => {
    const d = devices[index];
    const role = slotRole(d);
    const isVolume = position.kind === "device" && position.device === d.id;
    const facts = slotFacts(path, index, { position, ampGain, ampProtection, ampAt, volText }).filter((f) => f.tone !== "vol");
    const level = isVolume ? <span className="vol">{volText} dB</span>
      : d.kind === "load_box" ? null
      : role === "recording" ? <span className="muted">fixed</span>
      : <span>{fmtDb(d.trim_db ?? 0, 1)} dB</span>;
    rows.push({ key: `dev:${d.id}`, role: ROLE_NAME[role] + (isVolume ? ", volume pot" : ""), name: names[index], facts, level });
  };
  const add = (key: Sel, label: string, what: string) => rows.push({ key, role: "", name: label, facts: [{ text: what }], tone: "add", label: `${label} (${what})` });

  for (const index of groups.recording) device(index);
  add("add:rec", groups.recording.length ? "Add another recording device" : "Add a recording device", "tape, optional");
  if (position.kind === "digital") volumeRow();
  rows.push({ key: "source", role: "Source (DAC)", name: "Virtual DAC", facts: [{ text: sourceFacts(path) }] });
  if (position.kind === "pot") volumeRow();
  const hasPre = groups.chain.some((i) => slotRole(devices[i]) === "preamp");
  groups.chain.forEach((index) => {
    if (index === groups.addPreAt) add("add:pre", hasPre ? "Add another preamp" : "Add a preamp", "or line stage, optional");
    device(index);
  });
  if (groups.addPreAt === devices.length) add("add:pre", hasPre ? "Add another preamp" : "Add a preamp", "or line stage, optional");
  if (!groups.hasPower) add("add:power", "Add a power amp", "or headphone amp, optional");
  rows.push({ key: "load", role: "Load, kept across systems", name: loadTitle(path.termination), facts: [{ text: loadFacts(path) }], tone: "load" });
  if (position.kind === "after_harmonics") volumeRow();

  return (
    <div className="sp-list-wrap">
      <p className="sp-list-from">From the system <b>{systemName}</b>{edited && <span className="edited">, edited</span>}</p>
      <ol ref={ref} className="sp-list" aria-label="Signal path">
        {rows.map((r) => (
          <li key={r.key} className={"sp-row-item" + (r.tone ? " " + r.tone : "")}>
            <button type="button" className="sp-row" data-sel={r.key} aria-current={r.key === sel ? "true" : undefined}
              disabled={disabled && r.tone === "add"} aria-label={r.label} onClick={() => open(r.key)}>
              <span className="sp-row-icon" aria-hidden="true">{r.tone === "add" ? <Plus /> : r.tone === "vol" ? <Knob /> : null}</span>
              <span className="sp-row-main">
                {r.role && <span className="role">{r.role}</span>}
                <span className="name">{r.name}</span>
                {r.facts?.map((f, i) => <span key={i} className={"facts" + (f.tone ? " " + f.tone : "")}>{f.text}</span>)}
              </span>
              {r.level && <span className="sp-row-level mono">{r.level}</span>}
              <Chevron className="sp-row-go" />
            </button>
          </li>
        ))}
      </ol>
    </div>
  );
}
