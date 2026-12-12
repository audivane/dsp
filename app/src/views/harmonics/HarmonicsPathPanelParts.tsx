import type { ReactNode } from "react";
import type { HarmonicsPotTaper } from "../../api/generated";
import { NumberInput } from "../../components/NumberInput";
import { Seg } from "../../components/Seg";
import type { HarmonicsPath } from "../../lib/harmonics/harmonicsDevices";
import { loadName } from "../../lib/harmonics/outputStage";
import { POT_OHM_MAX, POT_OHM_MIN, type Pot } from "../../lib/harmonics/signalPath";
import { fmtCircuitResistor } from "./HarmonicsOutputStage";

const TAPER_TITLE = "How the pot's attenuation follows its rotation. It moves where the knob points, not the sound: a log pot is at 15 % of its track at half rotation.";
const POT_TITLE = "The pot's track resistance. Part way down, its output resistance and the next input's capacitance lose a little treble, most near -6 dB.";

/** A real pot's value and taper (the passive pot or a device's own). */
/** Common pot values, kΩ: the wheel and arrow keys walk them (Shift: fine steps); typing stays free. */
const POT_LADDER_K = [10, 20, 25, 50, 100, 250, 500, 1000] as const;

export function PotFields({ id, pot, disabled, onChange }: { id: string; pot: Pot; disabled: boolean; onChange: (pot: Pot) => void }) {
  return <>
    <div className="pn-f">
      <label className="k" htmlFor={`${id}-ohm`} title={POT_TITLE}>Value</label>
      <span className="val">
        <NumberInput id={`${id}-ohm`} className="num-input" value={pot.ohm / 1000} min={POT_OHM_MIN / 1000} max={POT_OHM_MAX / 1000} ladder={POT_LADDER_K} disabled={disabled}
          format={(v) => String(Number(v.toPrecision(4)))} onCommit={(k) => onChange({ ...pot, ohm: Math.round(k * 1000) })} />
        <span className="unit">kΩ</span>
      </span>
    </div>
    <div className="pn-f">
      <span className="k" title={TAPER_TITLE}>Taper</span>
      <span className="val">
        <Seg<HarmonicsPotTaper> label="Pot taper" value={pot.taper} disabled={disabled} onChange={(taper) => onChange({ ...pot, taper })} options={[
          ["log", "Log", "Audio taper, as on most volume knobs."],
          ["linear", "Linear", "Attenuation spread evenly over the rotation."],
        ]} />
      </span>
    </div>
  </>;
}

export function PanelHead({ role, name, children }: { role: string; name: string; children?: ReactNode }) {
  return (
    <div className="pn-head">
      <div className="pn-title"><span className="role">{role}</span><h2>{name}</h2></div>
      {children}
    </div>
  );
}

export function loadTitle(t: HarmonicsPath["termination"]): string {
  if (t.kind === "line") return `Line input, ${fmtCircuitResistor(t.impedance_ohm)}`;
  return loadName(t.load);
}
