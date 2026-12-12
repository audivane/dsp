/** The flux layer's transformer core and its link to the output stage. */

import type { CoreMaterial, FluxLayer, HarmonicsLayer, OutputStage } from "../../api/types";
import { ValueSlider } from "../../components/ValueSlider";
import { FLUX_BOOST, FLUX_CAL, FLUX_CAL_LEVEL, FLUX_CORNER, FLUX_H3, TRANSFORMER_DC_BIAS, TRANSFORMER_GAP, TRANSFORMER_HYSTERESIS, withLayer } from "../../lib/effects";
import { FLUX_H3_DB_PER_DB, FLUX_HEADROOM, FLUX_POWER_RATIO, FLUX_PUSH_PULL_POWER_RATIO, FLUX_SINGLE_ENDED_POWER_RATIO, fullPowerHz, hasTransformer, resolveFlux } from "../../lib/harmonics/fluxLink";
import { fmtDb } from "../../lib/format";
import { coreCornersHz } from "../../lib/harmonics/outputStage";
import type { LayerEdit as Edit } from "./HarmonicsEdit";
import { fmtHz } from "./HarmonicsFormat";

const CORE_MATERIALS: [CoreMaterial, string][] = [
  ["grain_oriented_steel", "Grain-oriented silicon steel"],
  ["non_oriented_steel", "Non-oriented silicon steel"],
  ["nickel50", "50 % nickel alloy"],
  ["nickel80", "80 % nickel alloy"],
  ["amorphous", "Amorphous"],
  ["nanocrystalline", "Nanocrystalline"],
];

export function FluxEditor({ index, layer, output, disabled, edit, end }: { index: number; layer: FluxLayer; output: OutputStage | null | undefined; disabled: boolean; edit: Edit; end: () => void }) {
  const set = (patch: Partial<FluxLayer>, mode: "drag" | "commit" = "commit") => edit((c) => withLayer(c, index, (l) => ({ ...l, ...patch }) as HarmonicsLayer), mode);
  const id = (n: string) => `harm-${index}-${n}`;
  // Switched off, the link keeps its core size for turning it back on.
  const link = layer.follow_output ?? { enabled: false, power_ratio: FLUX_SINGLE_ENDED_POWER_RATIO };
  const transformer = hasTransformer(output);
  const run = resolveFlux(layer, output);
  const fp = fullPowerHz(layer, output);
  const linked = fp !== null;
  const setRatio = (power_ratio: number, mode: "drag" | "commit" = "commit") => set({ follow_output: { ...link, power_ratio } }, mode);
  const headroom = link.headroom_db ?? 0;
  const setHeadroom = (headroom_db: number, mode: "drag" | "commit" = "commit") => set({ follow_output: { ...link, headroom_db } }, mode);
  const core = layer.transformer;
  const setCore = (patch: Partial<NonNullable<FluxLayer["transformer"]>>, mode: "drag" | "commit" = "commit") => set({ transformer: { ...core!, ...patch } }, mode);
  const corners = linked && output ? coreCornersHz(output) : null;
  const measure = run.calibration_thd ? "THD" : "H3";
  return (
    <>
      <div className="row">
        <span className="k" />
        <label className="check" title="On: a voltage-driven transformer with material, gap, DC bias and hysteresis. Its bass flux depends on the amp and load. Off: a current-driven record head that produces mostly odd harmonics.">
          <input type="checkbox" checked={!!core} disabled={disabled} onChange={(e) => set({ transformer: e.target.checked ? { material: "grain_oriented_steel" } : undefined })} />
          <span>Transformer core</span>
        </label>
      </div>
      {core && (
        <div className="row">
          <label className="k" htmlFor={id("material")} title="The core's iron: its saturation knee, permeability past the knee and hysteresis.">
            Material
          </label>
          <select id={id("material")} className="plain" value={core.material} disabled={disabled} onChange={(e) => setCore({ material: e.target.value as CoreMaterial })}>
            {CORE_MATERIALS.map(([v, name]) => (
              <option key={v} value={v}>
                {name}
              </option>
            ))}
          </select>
        </div>
      )}
      {core && (
        <div className="row">
          <label className="k" htmlFor={id("core-curve")} title="Material uses the selected steel or alloy's default saturation knee. Smooth uses the reversible curve in the push-pull triode circuit model.">
            Core curve
          </label>
          <select id={id("core-curve")} className="plain" value={core.magnetization ?? "material"} disabled={disabled} onChange={(e) => setCore({ magnetization: e.target.value === "smooth" ? "smooth" : undefined })}>
            <option value="material">Material</option>
            <option value="smooth">Smooth</option>
          </select>
        </div>
      )}
      {core && (
        <div className="row">
          <label className="k" htmlFor={id("gap")} title="The air gap's reluctance over the iron's: a single-ended core is gapped (about 2 to 10) so its standing current does not saturate it; push-pull cores are ungapped (0).">
            Air gap
          </label>
          <ValueSlider id={id("gap")} label="Air gap" value={core.gap ?? 0} min={TRANSFORMER_GAP.min} max={TRANSFORMER_GAP.max} step={0.01} disabled={disabled} format={(x) => `${x.toFixed(2)}×`} onChange={(x, mode) => setCore({ gap: x }, mode)} onEnd={end} />
        </div>
      )}
      {core && (
        <div className="row">
          <label className="k" htmlFor={id("bias")} title="Standing flux from the idle current, or from unequal idle currents in a push-pull pair. It makes the core asymmetric and adds H2. An exactly balanced pair has zero standing flux.">
            DC bias
          </label>
          <ValueSlider id={id("bias")} label="DC bias" value={core.dc_bias ?? 0} min={TRANSFORMER_DC_BIAS.min} max={TRANSFORMER_DC_BIAS.max} step={0.01} disabled={disabled} format={(x) => `${x < -0.005 ? "−" : ""}${Math.abs(100 * x).toFixed(0)} %`} onChange={(x, mode) => setCore({ dc_bias: x }, mode)} onEnd={end} />
        </div>
      )}
      {core && (
        <div className="row">
          <label className="k" htmlFor={id("hyst")} title="Scale on the material's low-level (Rayleigh) hysteresis: 1 as the material, 0 none. A biased core's minor loops are nearly reversible (about 0.1).">
            Hysteresis
          </label>
          <ValueSlider id={id("hyst")} label="Hysteresis" value={core.hysteresis ?? 1} min={TRANSFORMER_HYSTERESIS.min} max={TRANSFORMER_HYSTERESIS.max} step={0.01} disabled={disabled} format={(x) => `${x.toFixed(2)}×`} onChange={(x, mode) => setCore({ hysteresis: x }, mode)} onEnd={end} />
        </div>
      )}
      <div className="row">
        <span className="k" />
        <label className="check" title={transformer ? "Derive the corner and the H3 calibration from the output stage's transformer (its bass corner) and the core size, so the saturation matches the transformer's bandwidth." : "Needs an output stage with a transformer (a bass corner)."}>
          <input type="checkbox" checked={link.enabled} disabled={disabled || (!transformer && !link.enabled)} onChange={(e) => set({ follow_output: { ...link, enabled: e.target.checked } })} />
          <span>
            Follows the output stage
            {link.enabled && !transformer ? <span className="hint"> (no output transformer: own settings apply)</span> : null}
          </span>
        </label>
      </div>
      {link.enabled && (
        <div className="row">
          <label className="k" htmlFor={id("core")} title={`Core size: the full-power low corner over the transformer's bass corner. About ${FLUX_SINGLE_ENDED_POWER_RATIO} for a gapped single-ended transformer, ${FLUX_PUSH_PULL_POWER_RATIO} for push-pull; higher is a smaller core that saturates sooner.`}>
            Core size
          </label>
          <ValueSlider id={id("core")} label="Core size (full-power corner over bass corner)" value={link.power_ratio} min={FLUX_POWER_RATIO.min} max={FLUX_POWER_RATIO.max} step={0.1} log disabled={disabled} format={(x) => `${x.toFixed(1)}×`} onChange={(x, mode) => setRatio(x, mode)} onEnd={end} />
          <button type="button" className="btn small" disabled={disabled} title="A gapped single-ended transformer" onClick={() => setRatio(FLUX_SINGLE_ENDED_POWER_RATIO)}>
            SE
          </button>
          <button type="button" className="btn small" disabled={disabled} title="A push-pull transformer" onClick={() => setRatio(FLUX_PUSH_PULL_POWER_RATIO)}>
            PP
          </button>
        </div>
      )}
      {link.enabled && (
        <div className="row">
          <label className="k" htmlFor={id("headroom")} title="How far 0 dBFS sits below the amp's rated power: a system whose power stage is backed off to a listening-level peak sets the same back-off here, and the core's H3 drops 2 dB per dB.">
            Below rated
          </label>
          <ValueSlider id={id("headroom")} label="0 dBFS below rated power" value={headroom} min={FLUX_HEADROOM.min} max={FLUX_HEADROOM.max} step={0.5} disabled={disabled} format={(x) => `${x.toFixed(1)} dB`} onChange={(x, mode) => setHeadroom(x, mode)} onEnd={end} />
        </div>
      )}
      {linked && core && (
        <p className="hint">
          Full power reaches 1 % THD at {fmtHz(fp)}
          {corners && corners[0] < corners[1] ? `, less by the feedback's cut in the source impedance (${fmtDb(run.target_h3_db + 40, 1)} dB)` : ""}
          {headroom > 0 ? `; calibrated ${headroom.toFixed(1)} dB above full scale` : ""}; the core turns at {fmtHz(run.corner_hz)}.
        </p>
      )}
      {linked && !core && (
        <p className="hint">
          Full power reaches 1 % H3 at {fmtHz(fp)}
          {headroom > 0 ? `; 0 dBFS, ${headroom.toFixed(1)} dB below it, ${(FLUX_H3_DB_PER_DB * headroom).toFixed(0)} dB less` : ""}; the flux stops rising below the {fmtHz(output!.low_hz!)} bass corner.
        </p>
      )}
      <div className="row">
        <label className="k" htmlFor={id("h3")} title={linked ? "Set by the output stage and the core size." : `${measure} relative to the fundamental for a sine at the calibration level and frequency.`}>
          {measure} level
        </label>
        <ValueSlider id={id("h3")} label={`${measure} level`} value={run.target_h3_db} min={FLUX_H3.min} max={FLUX_H3.max} step={0.5} disabled={disabled || linked} format={(x) => `${fmtDb(x, 1)} dB`} onChange={(x, mode) => set({ target_h3_db: x }, mode)} onEnd={end} />
      </div>
      <div className="row">
        <label className="k" htmlFor={id("cal")} title={linked ? "The full-power corner (set by the output stage and the core size)." : "The frequency the H3 level is set at."}>
          At frequency
        </label>
        <ValueSlider id={id("cal")} label="Calibration frequency" value={run.calibration_hz} min={FLUX_CAL.min} max={FLUX_CAL.max} step={1} log disabled={disabled || linked} format={fmtHz} onChange={(x, mode) => set({ calibration_hz: x }, mode)} onEnd={end} />
      </div>
      <div className="row">
        <label className="k" htmlFor={id("cal-level")} title={linked ? "The headroom below rated power (set by the link)." : "The calibration sine's level, dB re full scale (above 0: rated power sits above full scale)."}>
          At level
        </label>
        <ValueSlider id={id("cal-level")} label="Calibration level" value={run.calibration_level_db ?? 0} min={FLUX_CAL_LEVEL.min} max={FLUX_CAL_LEVEL.max} step={0.5} disabled={disabled || linked} format={(x) => `${fmtDb(x, 1)} dBFS`} onChange={(x, mode) => set({ calibration_level_db: x }, mode)} onEnd={end} />
      </div>
      <div className="row">
        <span className="k" />
        <label className="check" title="Calibrate on total harmonic distortion (as a transformer's rating is quoted) instead of H3.">
          <input type="checkbox" checked={!!run.calibration_thd} disabled={disabled || linked} onChange={(e) => set({ calibration_thd: e.target.checked })} />
          <span>Calibrate on THD</span>
        </label>
      </div>
      <div className="row">
        <label
          className="k"
          htmlFor={id("corner")}
          title={
            core
              ? linked
                ? "The transformer's bass corner against the source impedance the core sees (set by the output stage)."
                : "The primary inductance's corner against the source impedance: below it the flux stops rising."
              : linked
                ? "The bass corner times the maximum rise (set by the output stage)."
                : "Below this frequency the core's flux, and so the distortion, rises."
          }
        >
          Corner
        </label>
        <ValueSlider id={id("corner")} label="Corner frequency" value={run.corner_hz} min={FLUX_CORNER.min} max={FLUX_CORNER.max} step={1} log disabled={disabled || linked} format={fmtHz} onChange={(x, mode) => set({ corner_hz: x }, mode)} onEnd={end} />
      </div>
      <div className="row">
        <label className="k" htmlFor={id("boost")} title="How far the flux rises below the corner before it levels off (as a winding's resistance limits it).">
          Max rise
        </label>
        <ValueSlider id={id("boost")} label="Maximum rise" value={layer.max_boost_db} min={FLUX_BOOST.min} max={FLUX_BOOST.max} step={0.5} disabled={disabled} format={(x) => `${fmtDb(x, 1, false)} dB`} onChange={(x, mode) => set({ max_boost_db: x }, mode)} onEnd={end} />
      </div>
    </>
  );
}
