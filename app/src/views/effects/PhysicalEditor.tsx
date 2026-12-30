import { NumberInput } from "../../components/NumberInput";
import { amplifiers, type PhysicalDesign, type PhysicalInfo } from "../../lib/physicalDesign";
import "./physical-editor.css";

const scales = ["Motor", "Suspension", "Inductance", "Port losses", "Coil heating"];

export function PhysicalEditor({ source, value, change }: {
  source: PhysicalInfo;
  value: PhysicalDesign;
  change: (value: PhysicalDesign) => void;
}) {
  const patch = (fields: Partial<PhysicalDesign>) => change({ ...value, ...fields });
  const { amp, crossover_hz } = value;
  return <section className="physical-editor" aria-label="Physical speaker controls">
    <div className="physical-heading">
      <strong>{source.vented ? "Vented" : "Sealed"} speaker</strong>
      {source.compensated && <span className="hint">Roomcal included · choose DSP + destination</span>}
      <button className="btn small" type="button" onClick={() => change(source.design)}>Reset design</button>
    </div>
    <div className="physical-fields">
      <label>Amplifier
        <select className="plain" value={amp} onChange={e => {
          const amp = e.target.value as PhysicalDesign["amp"];
          patch({ amp, shared: amp !== "ideal" && value.shared });
        }}>
          {Object.entries(amplifiers).map(([key, label]) => <option key={key} value={key}>{label}</option>)}
        </select>
      </label>
      {amp !== "ideal" && amp !== "set" && <label>Supply
        <select className="plain" value={value.shared ? "shared" : "independent"}
          onChange={e => patch({ shared: e.target.value === "shared" })}>
          <option value="independent">Independent</option>
          <option value="shared">Shared stereo</option>
        </select>
      </label>}
      {(amp === "set" || amp === "set_tube") && <label>Primary inductance (H)
        <NumberInput min={1} max={500} step={0.1} value={value.primary_h} onCommit={primary_h => patch({ primary_h })} />
      </label>}
      <label>Electrical rate
        <select className="plain" value={value.factor} onChange={e => patch({ factor: e.target.value === "8" ? 8 : 4 })}>
          <option value="4">4× · 192 kHz</option>
          <option value="8">8× · 384 kHz</option>
        </select>
      </label>
      <label>Crossover (Hz)
        <NumberInput min={0} max={6000} step={100} value={crossover_hz} title="0 disables the tweeter"
          onCommit={hz => patch({ crossover_hz: hz, tweeter: hz ? value.tweeter : "flat" })} />
      </label>
      <label>Tweeter
        <select className="plain" value={crossover_hz ? value.tweeter : "off"} disabled={!crossover_hz}
          onChange={e => patch({ tweeter: e.target.value as PhysicalDesign["tweeter"] })}>
          {!crossover_hz && <option value="off">Off · woofer only</option>}
          <option value="flat">Flat</option>
          <option value="physical">Physical</option>
        </select>
      </label>
    </div>
    <div className="physical-heading"><strong>Nonlinear scales</strong><span className="hint">0 off · 1× reference</span></div>
    <div className="physical-fields">
      {scales.map((label, index) => {
        const inactive = index === 3 && !source.vented;
        return <label key={label}>
          <span>{label} <span className="scale-value">{inactive ? "Sealed" : value.scales[index] + "×"}</span></span>
          <input type="range" aria-label={label} min="0" max="2" step="0.01" disabled={inactive}
            value={value.scales[index]} onChange={e => {
              const scales: PhysicalDesign["scales"] = [...value.scales];
              scales[index] = e.target.valueAsNumber;
              patch({ scales });
            }} />
        </label>;
      })}
    </div>
  </section>;
}
