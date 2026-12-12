/** The hysteresis (tape) layer editor and its tape machine rows. */

import type { HarmonicsLayer, HysteresisLayer, TapeEq, TapeMachine } from "../../api/types";
import { Seg } from "../../components/Seg";
import { ValueSlider } from "../../components/ValueSlider";
import { HYSTERESIS_ASYMMETRY, HYSTERESIS_CAL, HYSTERESIS_EQ_DB, HYSTERESIS_EQ_HZ, HYSTERESIS_H3, TAPE_BIAS_DB, TAPE_FORMULATIONS, TAPE_GAP_UM, TAPE_HEAD_BUMP_DB, TAPE_HEAD_BUMP_HZ, TAPE_SOL_GAP_DB, TAPE_SPEEDS_IPS, defaultHysteresisEq, hysteresisEqOn, tapeEqsAt, tapeHeadBumpHz, tapeMachineDefaults, withLayer } from "../../lib/effects";
import { fmtDb } from "../../lib/format";
import type { LayerEdit as Edit } from "./HarmonicsEdit";
import { fmtHz } from "./HarmonicsFormat";

export function HysteresisEditor({ index, layer, disabled, edit, end }: { index: number; layer: HysteresisLayer; disabled: boolean; edit: Edit; end: () => void }) {
  const set = (patch: Partial<HysteresisLayer>, mode: "drag" | "commit" = "commit") => edit((c) => withLayer(c, index, (l) => ({ ...l, ...patch }) as HarmonicsLayer), mode);
  const id = (n: string) => `harm-${index}-${n}`;
  // Switched off, the EQ keeps its values (shown greyed) for turning it back on.
  const eq = layer.bass_eq ?? { ...defaultHysteresisEq(), enabled: false };
  return (
    <>
      <div className="row">
        <label className="k" htmlFor={id("h3")} title="H3 relative to the fundamental for a full-scale sine at the calibration frequency (at 100 % amount).">
          H3 level
        </label>
        <ValueSlider id={id("h3")} label="H3 level" value={layer.target_h3_db} min={HYSTERESIS_H3.min} max={HYSTERESIS_H3.max} step={0.5} disabled={disabled} format={(x) => `${fmtDb(x, 1)} dB`} onChange={(x, mode) => set({ target_h3_db: x }, mode)} onEnd={end} />
      </div>
      <div className="row">
        <label className="k" htmlFor={id("cal")} title="The frequency the H3 level is calibrated at.">
          At frequency
        </label>
        <ValueSlider id={id("cal")} label="Calibration frequency" value={layer.calibration_hz} min={HYSTERESIS_CAL.min} max={HYSTERESIS_CAL.max} step={1} log disabled={disabled} format={fmtHz} onChange={(x, mode) => set({ calibration_hz: x }, mode)} onEnd={end} />
      </div>
      <div className="row">
        <label className="k" htmlFor={id("width")} title="Magnetic loop width: 0 % is anhysteretic Langevin saturation, 100 % is a wide pinning loop.">
          Width
        </label>
        <ValueSlider
          id={id("width")}
          label="Loop width"
          value={Math.round(layer.width * 100)}
          min={0}
          max={100}
          step={1}
          disabled={disabled}
          format={(x) => `${x.toFixed(0)} %`}
          onChange={(x, mode) => set({ width: x / 100 }, mode)}
          onEnd={end}
        />
      </div>
      <div className="row">
        <label className="k" htmlFor={id("sat")} title="Lower values emphasize Rayleigh pinning across programme levels; higher values push deeper into the soft saturation knee near full scale.">
          Saturation
        </label>
        <ValueSlider
          id={id("sat")}
          label="Saturation character"
          value={Math.round(layer.saturation * 100)}
          min={0}
          max={100}
          step={1}
          disabled={disabled}
          format={(x) => `${x.toFixed(0)} %`}
          onChange={(x, mode) => set({ saturation: x / 100 }, mode)}
          onEnd={end}
        />
      </div>
      <div className="row">
        <label className="k" htmlFor={id("amount")} title="Scales the approximation’s distortion residual: 100 % is the calibrated level, 0 % none.">
          Amount
        </label>
        <ValueSlider
          id={id("amount")}
          label="Amount"
          value={Math.round(layer.amount * 100)}
          min={0}
          max={100}
          step={1}
          disabled={disabled}
          format={(x) => `${x.toFixed(0)} %`}
          onChange={(x, mode) => set({ amount: x / 100 }, mode)}
          onEnd={end}
        />
      </div>
      <div className="row">
        <span className="k" />
        <label className="check" title="A record/playback EQ pair around the magnetic core: bass goes into the core boosted and the distortion leaves through the exact inverse, so the music stays flat and only the distortion rises toward the bass, as on a real tape machine.">
          <input type="checkbox" checked={hysteresisEqOn(eq)} disabled={disabled} onChange={(e) => set({ bass_eq: { ...eq, enabled: e.target.checked, db: eq.db === 0 ? defaultHysteresisEq().db : eq.db } })} />
          <span>Bass EQ (distortion rises toward the bass)</span>
        </label>
      </div>
      <div className="row">
        <label className="k" htmlFor={id("eq-db")} title="How much the bass is boosted into the core (12 dB per octave below the corner, until it reaches this). H3 at 40 Hz rises about three times this.">
          Bass boost
        </label>
        <ValueSlider id={id("eq-db")} label="Bass boost into the core" value={eq.db} min={HYSTERESIS_EQ_DB.min} max={HYSTERESIS_EQ_DB.max} step={0.5} disabled={disabled || eq.enabled === false} format={(x) => `${fmtDb(x, 1, false)} dB`} onChange={(x, mode) => set({ bass_eq: { ...eq, db: x } }, mode)} onEnd={end} />
      </div>
      <div className="row">
        <label className="k" htmlFor={id("eq-hz")} title="Below this frequency the bass is boosted into the core.">
          Bass corner
        </label>
        <ValueSlider id={id("eq-hz")} label="Bass EQ corner" value={eq.hz} min={HYSTERESIS_EQ_HZ.min} max={HYSTERESIS_EQ_HZ.max} step={1} log disabled={disabled || !hysteresisEqOn(eq)} format={fmtHz} onChange={(x, mode) => set({ bass_eq: { ...eq, hz: x } }, mode)} onEnd={end} />
      </div>
      <div className="row">
        <label className="k" htmlFor={id("asym")} title="A DC offset of the magnetic field (as a misaligned bias leaves it), in percent of the core's saturation knee: adds H2 and the other even orders, with a phase that holds across levels. 0 is symmetric; the sign flips the H2 polarity.">
          Asymmetry
        </label>
        <ValueSlider
          id={id("asym")}
          label="Field asymmetry"
          value={Math.round((layer.asymmetry ?? 0) * 100)}
          min={HYSTERESIS_ASYMMETRY.min * 100}
          max={HYSTERESIS_ASYMMETRY.max * 100}
          step={1}
          disabled={disabled}
          format={(x) => `${x > 0 ? "+" : ""}${x.toFixed(0)} %`}
          onChange={(x, mode) => set({ asymmetry: x / 100 }, mode)}
          onEnd={end}
        />
      </div>
      <TapeMachineRows index={index} machine={layer.machine ?? null} disabled={disabled} set={set} end={end} />
    </>
  );
}

const EQ_NAMES: Record<TapeEq, [string, string]> = {
  nab: ["NAB", "NAB: 50 us treble and 3180 us bass at 15 and 7.5 ips (90 us at 3.75 ips). The bass goes onto tape boosted, so bass saturates earlier."],
  iec: ["IEC", "IEC (CCIR): 35 us at 15 ips, 70 us at 7.5 ips (90 us and 3180 us at 3.75 ips), no bass boost above 3.75 ips."],
  aes: ["AES", "AES: 17.5 us at 30 ips, no bass boost."],
};

function TapeMachineRows({ index, machine, disabled, set, end }: { index: number; machine: TapeMachine | null; disabled: boolean; set: (patch: Partial<HysteresisLayer>, mode?: "drag" | "commit") => void; end: () => void }) {
  const id = (n: string) => `harm-${index}-tape-${n}`;
  // Switched off, the machine keeps its values (shown greyed) for turning it back on.
  const m = { ...tapeMachineDefaults(), ...(machine ?? { enabled: false }) };
  const on = !!machine && machine.enabled !== false;
  const off = disabled || !on;
  const put = (patch: Partial<TapeMachine>, mode: "drag" | "commit" = "commit") => set({ machine: { ...m, ...patch } }, mode);
  const formulation = TAPE_FORMULATIONS.find((f) => f.gap === m.sol_gap_db)?.id ?? "custom";
  return (
    <>
      <div className="row">
        <span className="k" />
        <label className="check" title="The tape machine around the core: its record EQ drives the treble into the tape harder (so hot treble saturates first and the distortion leaves through the playback EQ), and its playback response (bias, head bump, gap loss) shapes the music too.">
          <input type="checkbox" checked={on} disabled={disabled} onChange={(e) => set({ machine: { ...m, enabled: e.target.checked } })} />
          <span>Tape machine (speed, EQ, bias, heads)</span>
        </label>
      </div>
      <div className="row">
        <span className="k">Speed</span>
        <Seg<number>
          label="Tape speed"
          value={m.speed_ips}
          disabled={off}
          options={TAPE_SPEEDS_IPS.map((v) => [v, `${v} ips`, `${v} inches per second: the record losses, the head bump and the gap loss all scale with the wavelength.`] as [number, string, string])}
          onChange={(v) => put({ speed_ips: v, eq: tapeEqsAt(v).includes(m.eq) ? m.eq : tapeEqsAt(v)[0] })}
        />
      </div>
      <div className="row">
        <span className="k">EQ</span>
        <Seg<TapeEq> label="EQ standard" value={m.eq} disabled={off} options={tapeEqsAt(m.speed_ips).map((e) => [e, EQ_NAMES[e][0], EQ_NAMES[e][1]] as [TapeEq, string, string])} onChange={(e) => put({ eq: e })} />
      </div>
      <div className="row">
        <span className="k">Tape</span>
        <Seg<string>
          label="Tape formulation"
          value={formulation}
          disabled={off}
          options={[...TAPE_FORMULATIONS.map((f) => [f.id, f.name, `Treble saturation output 10 kHz ${f.gap} dB below the 1 kHz MOL at 15 ips IEC.`] as [string, string, string]), ["custom", "Custom", "Set the treble saturation below.", true]]}
          onChange={(f) => {
            const t = TAPE_FORMULATIONS.find((x) => x.id === f);
            if (t) put({ sol_gap_db: t.gap });
          }}
        />
      </div>
      <div className="row">
        <label className="k" htmlFor={id("sol")} title="How far below the 1 kHz maximum output level the tape saturates at 10 kHz, at 15 ips IEC (datasheets quote it as SOL). Other speeds follow by wavelength.">
          Treble SOL
        </label>
        <ValueSlider id={id("sol")} label="Treble saturation below MOL" value={m.sol_gap_db} min={TAPE_SOL_GAP_DB.min} max={TAPE_SOL_GAP_DB.max} step={0.5} disabled={off} format={(x) => `${fmtDb(-x, 1)} dB`} onChange={(x, mode) => put({ sol_gap_db: x }, mode)} onEnd={end} />
      </div>
      <div className="row">
        <label className="k" htmlFor={id("bias")} title="Record bias against the standard alignment, dB of over-bias at the alignment wavelength (10 kHz at 15 ips). Over-bias loses treble and narrows the loop; under-bias lifts the treble and widens the loop (more distortion).">
          Bias
        </label>
        <ValueSlider id={id("bias")} label="Record bias" value={m.bias_db} min={TAPE_BIAS_DB.min} max={TAPE_BIAS_DB.max} step={0.25} disabled={off} format={(x) => (x === 0 ? "aligned" : `${x > 0 ? "over" : "under"} ${fmtDb(Math.abs(x), 2, false)} dB`)} onChange={(x, mode) => put({ bias_db: x }, mode)} onEnd={end} />
      </div>
      <div className="row">
        <label className="k" htmlFor={id("bump")} title="The playback head's low-frequency contour ripple: a peak, a smaller dip an octave below and the fall below that. 0: none.">
          Head bump
        </label>
        <ValueSlider id={id("bump")} label="Head bump" value={m.head_bump_db} min={TAPE_HEAD_BUMP_DB.min} max={TAPE_HEAD_BUMP_DB.max} step={0.25} disabled={off} format={(x) => `${fmtDb(x, 2, false)} dB`} onChange={(x, mode) => put({ head_bump_db: x }, mode)} onEnd={end} />
      </div>
      <div className="row">
        <label className="k" htmlFor={id("bump-hz")} title="The head bump's peak. By default 3.33 Hz per ips (a head contour of about 7.6 mm); moving the speed moves it unless set here.">
          Bump at
        </label>
        <ValueSlider id={id("bump-hz")} label="Head bump frequency" value={tapeHeadBumpHz(m)} min={TAPE_HEAD_BUMP_HZ.min} max={TAPE_HEAD_BUMP_HZ.max} step={1} log disabled={off || m.head_bump_db === 0} format={fmtHz} onChange={(x, mode) => put({ head_bump_hz: x }, mode)} onEnd={end} />
      </div>
      <div className="row">
        <label className="k" htmlFor={id("gap")} title="The playback head's gap length: it averages the flux over its length, a sin(x)/x treble loss that grows at lower speeds. 0: none.">
          Head gap
        </label>
        <ValueSlider id={id("gap")} label="Playback gap" value={m.gap_um} min={TAPE_GAP_UM.min} max={TAPE_GAP_UM.max} step={0.1} disabled={off} format={(x) => `${x.toFixed(1)} µm`} onChange={(x, mode) => put({ gap_um: x }, mode)} onEnd={end} />
      </div>
    </>
  );
}
