/** The Chebyshev layers' clip, crossover and load-law editors. */

import { Hint } from "../../components/Hint";
import type { BiasClass, ChebyshevLayer, ClipDevice, ClipSide, CrossoverLaw, HarmonicsClip, HarmonicsCrossover, HarmonicsLoadLaw } from "../../api/types";
import { Seg } from "../../components/Seg";
import { ValueSlider } from "../../components/ValueSlider";
import { CLIP_HEADROOM, CLIP_KNEE, CROSSOVER_FEEDBACK_DB, CROSSOVER_IDLE, CROSSOVER_LOOP_HZ, DEFAULT_LOAD_EXPONENT, LOAD_EXPONENT, LOAD_LAW_PROFILES, clipForDevice, editLoadLaw, loadLawEffectiveLow, matchLoadLawProfile, withClip, withCrossover, withLoadLaw } from "../../lib/effects";
import { fmtFreq, minus } from "../../lib/format";
import { EnvelopeRows } from "./HarmonicsDynamicsEditor";
import type { LayerEdit as Edit } from "./HarmonicsEdit";

const CLIP_DEVICES: [ClipDevice, string, string][] = [
  ["generic", "Generic", "A soft symmetric limit."],
  ["triode", "Triode", "Grid current softens the half that drives the grid positive and charges the coupling capacitor (blocking); the other half runs to cutoff."],
  ["pentode", "Pentode", "A harder knee where the plate runs into the screen's knee, grid current on the drive half."],
  ["solid_state", "Solid state", "Hard limits at the rails, a short sticking when a feedback loop recovers."],
  ["class_d", "Class D", "A very hard limit at the rails."],
];

/** One half-wave's limit past the edge: headroom and knee. */
function ClipSideRows({ id, name, side, disabled, onChange, end }: { id: string; name: string; side: ClipSide; disabled: boolean; onChange: (s: ClipSide, mode: "drag" | "commit") => void; end: () => void }) {
  return (
    <>
      <div className="row">
        <label className="k" htmlFor={`${id}-h`} title={`How much further the ${name.toLowerCase()} half swings past the edge before it reaches its limit, in full-scale input units. 0 = a corner at the edge.`}>
          {name} headroom
        </label>
        <ValueSlider id={`${id}-h`} label={`${name} headroom`} value={side.headroom} min={CLIP_HEADROOM.min} max={CLIP_HEADROOM.max} step={0.01} disabled={disabled} format={(x) => x.toFixed(2)} onChange={(x, mode) => onChange({ ...side, headroom: x }, mode)} onEnd={end} />
      </div>
      <div className="row">
        <label className="k" htmlFor={`${id}-p`} title={`How hard the ${name.toLowerCase()} half's knee is: 1 very soft, 32 nearly a corner.`}>
          {name} knee
        </label>
        <ValueSlider id={`${id}-p`} label={`${name} knee`} value={side.knee} min={CLIP_KNEE.min} max={CLIP_KNEE.max} step={0.1} log disabled={disabled} format={(x) => x.toFixed(1)} onChange={(x, mode) => onChange({ ...side, knee: x }, mode)} onEnd={end} />
      </div>
    </>
  );
}

/** How the layer clips past its edge (drive above 0 dB, or a chain driving it past full scale). */
export function ClipEditor({ index, layer, disabled, edit, end }: { index: number; layer: ChebyshevLayer; disabled: boolean; edit: Edit; end: () => void }) {
  const clip = layer.clip ?? clipForDevice("generic");
  const id = `harm-${index}-clip`;
  const set = (c: HarmonicsClip, mode: "drag" | "commit" = "commit") => edit((cfg) => withClip(cfg, index, c), mode);
  const blocking = clip.blocking;
  return (
    <div className="harm-tilt">
      <Hint as="div" className="side-label" text="What the stage does past its curve's edge: with the drive above 0 dB, or when an earlier model drives it past full scale. Presets carry curves fitted to their device.">
        Past the edge
      </Hint>
      <div className="row">
        <label className="k" htmlFor={`${id}-dev`} title="The device the clipping stands for. Picking one fills in its typical curve (tune it after).">
          Device
        </label>
        <select id={`${id}-dev`} className="plain" disabled={disabled} value={clip.device} onChange={(e) => set(clipForDevice(e.target.value as ClipDevice))}>
          {CLIP_DEVICES.map(([k, label, title]) => (
            <option key={k} value={k} title={title}>
              {label}
            </option>
          ))}
        </select>
      </div>
      <ClipSideRows id={`${id}-pos`} name="Positive" side={clip.positive} disabled={disabled} onChange={(p, mode) => set({ ...clip, positive: p }, mode)} end={end} />
      <ClipSideRows id={`${id}-neg`} name="Negative" side={clip.negative} disabled={disabled} onChange={(n, mode) => set({ ...clip, negative: n }, mode)} end={end} />
      <div className="row">
        <span className="k" />
        <label className="check" title="Grid current charges the coupling capacitor on loud peaks: the bias shifts toward cutoff and recovers through the grid leak, so the gain dips for a moment after a burst.">
          <input type="checkbox" checked={!!blocking} disabled={disabled} onChange={(e) => set({ ...clip, blocking: e.target.checked ? { charge_ms: 2, recover_ms: 50 } : undefined })} />
          <span>Blocking</span>
        </label>
      </div>
      {(clip.recovery_ms !== undefined || clip.device === "solid_state") && <div className="row">
        <span className="k" />
        <label className="check" title="Model the feedback loop taking time to recover after clipping.">
          <input type="checkbox" checked={clip.recovery_ms !== undefined} disabled={disabled} onChange={(event) => {
            const { recovery_ms: _duration, ...rest } = clip;
            set(event.target.checked ? { ...rest, recovery_ms: 0.05 } : rest);
          }} />
          <span>Clipping recovery</span>
        </label>
      </div>}
      {blocking && (
        <EnvelopeRows
          id={`${id}-blk`}
          name="Blocking"
          attack={blocking.charge_ms}
          release={blocking.recover_ms}
          disabled={disabled}
          onChange={(charge_ms, recover_ms, mode) => set({ ...clip, blocking: { charge_ms, recover_ms } }, mode)}
          end={end}
        />
      )}
    </div>
  );
}

const CROSSOVER_LAWS: [CrossoverLaw, string, string][] = [
  ["three_halves", "Tubes", "Three-halves power law: a tube pair."],
  ["square", "MOSFETs", "Square law: a MOSFET pair (linear inside the overlap)."],
  ["exponential", "Bipolar", "Exponential law with emitter resistors: a bipolar pair."],
];

/** Crossover distortion of a push-pull pair, with its feedback. */
export function CrossoverEditor({ index, layer, disabled, edit, end }: { index: number; layer: ChebyshevLayer; disabled: boolean; edit: Edit; end: () => void }) {
  const x = layer.crossover;
  const id = `harm-${index}-xo`;
  const set = (v: HarmonicsCrossover | null, mode: "drag" | "commit" = "commit") => edit((c) => withCrossover(c, index, v), mode);
  const on = !!x && x.class !== "a";
  return (
    <div className="harm-tilt">
      <div className="row">
        <span className="k" />
        <label className="check" title="A push-pull pair biased below class A: each half switches off near zero, which adds odd harmonics worst at low levels. Global feedback lowers it where its loop gain is high, so it rises with frequency.">
          <input type="checkbox" checked={on} disabled={disabled} onChange={(e) => set(e.target.checked ? { class: "ab", law: "three_halves", idle: 0.5, feedback_db: 0, loop_hz: 10000 } : null)} />
          <span>Crossover</span>
        </label>
      </div>
      {x && on && (
        <>
          <div className="row">
            <span className="k" title="Class AB keeps both halves on near zero (the idle current); class B lets each switch off at zero.">Class</span>
            <Seg<BiasClass>
              label="Bias class"
              value={x.class}
              disabled={disabled}
              onChange={(v) => set({ ...x, class: v })}
              options={[
                ["ab", "AB", "Both halves conduct around zero."],
                ["b", "B", "Each half switches off at zero."],
              ]}
            />
          </div>
          <div className="row">
            <label className="k" htmlFor={`${id}-law`} title="The devices' law.">
              Devices
            </label>
            <select id={`${id}-law`} className="plain" disabled={disabled} value={x.law} onChange={(e) => set({ ...x, law: e.target.value as CrossoverLaw })}>
              {CROSSOVER_LAWS.map(([k, label, title]) => (
                <option key={k} value={k} title={title}>
                  {label}
                </option>
              ))}
            </select>
          </div>
          {x.class === "ab" && (
            <div className="row">
              <label className="k" htmlFor={`${id}-idle`} title="The idle (standing) current. Tubes and MOSFETs: the overlap where both halves conduct, fraction of the full-scale swing (1 = class A's edge). Bipolar: the quiescent drop across each emitter resistor over the thermal voltage (1 = the textbook optimum; above it the gain peaks at the crossing).">
                Idle
              </label>
              <ValueSlider id={`${id}-idle`} label="Idle" value={x.idle} min={0.01} max={CROSSOVER_IDLE.max} step={0.01} log disabled={disabled} format={(v) => v.toFixed(2)} onChange={(v, mode) => set({ ...x, idle: v }, mode)} onEnd={end} />
            </div>
          )}
          <div className="row">
            <label className="k" htmlFor={`${id}-fb`} title="Global feedback around the stage: how far it lowers the gain and the crossover error at low frequencies. 0 = none.">
              Feedback
            </label>
            <ValueSlider id={`${id}-fb`} label="Feedback" value={x.feedback_db} min={CROSSOVER_FEEDBACK_DB.min} max={CROSSOVER_FEEDBACK_DB.max} step={0.5} disabled={disabled} format={(v) => (v === 0 ? "none" : `${v.toFixed(1)} dB`)} onChange={(v, mode) => set({ ...x, feedback_db: v }, mode)} onEnd={end} />
          </div>
          <div className="row">
            <label className="k" htmlFor={`${id}-loop`} title="Where the loop gain starts to fall (6 dB/oct): above it the feedback corrects less and the crossover error rises.">
              Loop corner
            </label>
            <ValueSlider id={`${id}-loop`} label="Loop corner" value={x.loop_hz} min={CROSSOVER_LOOP_HZ.min} max={CROSSOVER_LOOP_HZ.max} step={1} log disabled={disabled || x.feedback_db === 0} format={fmtFreq} onChange={(v, mode) => set({ ...x, loop_hz: v }, mode)} onEnd={end} />
          </div>
        </>
      )}
    </div>
  );
}

const fmtExponent = (x: number) => (x === 0 ? "off" : `${x > 0 ? "+" : minus("-")}${Math.abs(x).toFixed(2)}`);

/** The power stage's distortion following the output stage's load (shown with an output stage on). */
export function LoadLawEditor({ index, layer, disabled, edit, end }: { index: number; layer: ChebyshevLayer; disabled: boolean; edit: Edit; end: () => void }) {
  const law = layer.load_law;
  const id = `harm-${index}-load`;
  const hasLow = law?.low_exponent !== undefined;
  const profileId = law ? matchLoadLawProfile(law) : "";
  const profile = LOAD_LAW_PROFILES.find((p) => p.id === profileId);
  return (
    <div className="harm-tilt">
      <div className="row">
        <span className="k" />
        <label className="check" title="Use this on the model that drives the speaker or headphone. A power stage's distortion depends on the load it drives: a triode or class-A follower distorts less at impedance peaks (bass resonance, treble rise) and more in dips. The curve is driven harder or softer with the output stage's load at each frequency; the frequency response stays the output stage's.">
          <input type="checkbox" checked={!!law} disabled={disabled} onChange={(e) => edit((c) => withLoadLaw(c, index, e.target.checked ? { exponent: DEFAULT_LOAD_EXPONENT } : null))} />
          <span>Distortion follows the load</span>
        </label>
      </div>
      {law && (
        <>
          <div className="row">
            <label className="k" htmlFor={`${id}-profile`} title="Typical load-law settings by output stage topology and global feedback amount.">
              Stage character
            </label>
            <select
              id={`${id}-profile`}
              className="plain"
              value={profileId}
              title={profile?.note ?? "Custom load-law exponents."}
              disabled={disabled}
              onChange={(e) => {
                const picked = LOAD_LAW_PROFILES.find((p) => p.id === e.target.value);
                if (picked) edit((c) => withLoadLaw(c, index, { ...picked.law }));
              }}
            >
              {!profile && <option value="">Custom</option>}
              {LOAD_LAW_PROFILES.map((p) => (
                <option key={p.id} value={p.id} title={p.note}>
                  {p.label}
                </option>
              ))}
            </select>
          </div>
          <div className="row">
            <label className="k" htmlFor={id} title="How strongly the distortion follows the load (above nominal impedance when 'Below nominal' is set). Each order moves by about this many dB per dB of load, times its order, on quiet passages. About +0.45 to +0.50 for a power triode, +0.60 for an OTL cathode follower, +1.00 for a zero-feedback class-A MOSFET, +0.35 for a push-pull pentode with moderate feedback. 0 = off.">
              {hasLow ? "Above nominal" : "Load exponent"}
            </label>
            <ValueSlider
              id={id}
              label={hasLow ? "Load exponent above nominal" : "Load exponent"}
              value={law.exponent}
              min={LOAD_EXPONENT.min}
              max={LOAD_EXPONENT.max}
              step={0.05}
              disabled={disabled}
              format={fmtExponent}
              onChange={(x, mode) => edit((c) => withLoadLaw(c, index, hasLow ? { exponent: x, low_exponent: law.low_exponent } : { exponent: x }), mode)}
              onEnd={end}
            />
          </div>
          <div className="row">
            <span className="k" />
            <label className="check" title="Use a steeper exponent below the nominal load (|Z| < 1), blended smoothly across nominal: a power triode's load line steepens into speaker dips and its transformer's primary inductance more strongly than it flattens into peaks.">
              <input
                type="checkbox"
                checked={hasLow}
                disabled={disabled}
                onChange={(e) => edit((c) => withLoadLaw(c, index, e.target.checked ? { exponent: law.exponent, low_exponent: loadLawEffectiveLow(law) } : { exponent: law.exponent }))}
              />
              <span>Different below nominal</span>
            </label>
          </div>
          {hasLow && (
            <div className="row">
              <label className="k" htmlFor={`${id}-low`} title="Exponent applied below nominal impedance (|Z| < 1), e.g. +0.70 for a single-ended triode into its transformer primary inductance and speaker dips.">
                Below nominal
              </label>
              <ValueSlider
                id={`${id}-low`}
                label="Load exponent below nominal"
                value={loadLawEffectiveLow(law)}
                min={LOAD_EXPONENT.min}
                max={LOAD_EXPONENT.max}
                step={0.05}
                disabled={disabled}
                format={fmtExponent}
                onChange={(x, mode) => edit((c) => withLoadLaw(c, index, { exponent: law.exponent, low_exponent: x }), mode)}
                onEnd={end}
              />
            </div>
          )}
          <LoadLawAdvanced id={id} law={law} disabled={disabled} set={(fn, mode) => edit((c) => editLoadLaw(c, index, fn), mode)} end={end} />
        </>
      )}
    </div>
  );
}

/** The load law's coupling to the transformer and the supply: closed, its summary on the line. */
function LoadLawAdvanced({ id, law, disabled, set, end }: { id: string; law: HarmonicsLoadLaw; disabled: boolean; set: (fn: (l: HarmonicsLoadLaw) => HarmonicsLoadLaw, mode?: "drag" | "commit") => void; end: () => void }) {
  const on = [
    law.primary_cutoff !== undefined && law.primary_cutoff > 0 ? `primary cutoff ${law.primary_cutoff.toFixed(2)}` : null,
    law.supply_gain !== undefined && law.supply_gain > 0 ? `rail gain ${law.supply_gain.toFixed(2)}` : null,
    law.oversample ? "4× antialias" : null,
  ].filter(Boolean);
  return (
    <details className="harm-advanced">
      <summary>
        Advanced: transformer and supply coupling{on.length > 0 && <span className="hint"> / {on.join(", ")}</span>}
      </summary>
      <div className="row">
        <label className="k" htmlFor={`${id}-cutoff`} title="A single-ended tube's cutoff knee moves with the transformer primary's magnetizing current, so low bass into a small primary inductance pushes the tube toward cutoff. 0: off.">
          Primary cutoff
        </label>
        <ValueSlider id={`${id}-cutoff`} label="Primary cutoff coupling" value={law.primary_cutoff ?? 0} min={0} max={1} step={0.05} disabled={disabled} format={(x) => (x === 0 ? "off" : x.toFixed(2))} onChange={(x, mode) => set((l) => ({ ...l, primary_cutoff: x > 0 ? x : undefined }), mode)} onEnd={end} />
      </div>
      <div className="row">
        <label className="k" htmlFor={`${id}-rail`} title="Gain lost per fraction of rail (and screen) voltage lost to sag: the curve's quiet gain falls as the supply sags. Needs sag or a screen supply on the layer. 0: the gain stays fixed.">
          Rail gain
        </label>
        <ValueSlider id={`${id}-rail`} label="Rail gain" value={law.supply_gain ?? 0} min={0} max={1} step={0.01} disabled={disabled} format={(x) => (x === 0 ? "off" : x.toFixed(2))} onChange={(x, mode) => set((l) => ({ ...l, supply_gain: x > 0 ? x : undefined }), mode)} onEnd={end} />
      </div>
      <div className="row">
        <span className="k" />
        <label className="check" title="Run the load-following distortion at 4× when the rate is below 240 kHz, so its harmonics of treble do not alias.">
          <input type="checkbox" checked={!!law.oversample} disabled={disabled} onChange={(e) => set((l) => ({ ...l, oversample: e.target.checked }))} />
          <span>4× antialias</span>
        </label>
      </div>
    </details>
  );
}
