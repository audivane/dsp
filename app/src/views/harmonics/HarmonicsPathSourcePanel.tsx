import { fmtDb } from "../../lib/format";
import type { HarmonicsPath } from "../../lib/harmonics/harmonicsDevices";
import { store, useApp } from "../../store/store";
import { ExpertSetting } from "./ExpertSetting";
import { HarmonicsNumber } from "./HarmonicsNumber";
import { PanelHead } from "./HarmonicsPathPanelParts";
import { HarmonicsStageOverlap } from "./HarmonicsStageOverlap";

export function SourcePanel({ source, dcBlock, disabled, setPeak, setImpedance, setDcBlock }: {
  source: HarmonicsPath["source"];
  dcBlock: boolean;
  disabled: boolean;
  setPeak: (peak: number) => void;
  setImpedance: (ohm: number) => void;
  setDcBlock: (enabled: boolean) => void;
}) {
  const st = store();
  const mode = useApp((s) => s.config?.chain.limiter?.mode ?? "auto_headroom");
  const held = useApp((s) => s.status?.limiter_held_db ?? 0);
  return <>
    <PanelHead role="Source (DAC)" name="Virtual DAC">
      <span className="hint">Room correction, EQ and upsampling run before this point.</span>
    </PanelHead>
    <div className="pn-body">
      <div className="pn-col">
        <h3>Output</h3>
        <HarmonicsNumber label="Full-scale output (V peak)" value={source.peak_v} min={0.01} max={1000} disabled={disabled}
          onCommit={setPeak} />
        <HarmonicsNumber label="Output impedance (Ω)" value={source.impedance_ohm} min={0} max={1_000_000} disabled={disabled}
          onCommit={setImpedance} />
      </div>
      <div className="pn-col">
        <h3>Headroom</h3>
        <div className="kv">
          <span className="k">Virtual DAC headroom</span><span className="v txt">{mode === "auto_headroom" ? "Auto" : "Off"}</span>
          <span className="k">Cut now</span><span className="v">{fmtDb(-held, 1)} dB</span>
        </div>
        <p>Turns the signal down here when room correction or EQ push peaks over full scale; the volume gives it back. Set on the{" "}
          <button type="button" className="link-btn inline" onClick={() => st.setView("limiter")}>Limiter page</button>.</p>
      </div>
      <div className="pn-col">
        <h3>Path</h3>
        <label className="check harm-dc">
          <input type="checkbox" checked={dcBlock} disabled={disabled} onChange={(event) => setDcBlock(event.target.checked)} />
          <span>Remove DC from even orders</span>
        </label>
        <HarmonicsStageOverlap />
        <ExpertSetting disabled={disabled} />
      </div>
    </div>
  </>;
}
