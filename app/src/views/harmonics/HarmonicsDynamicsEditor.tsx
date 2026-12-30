/** Supply sag and bias shift: the operating point moving with the music. */

import { Hint } from "../../components/Hint";
import type { ChebyshevLayer, HarmonicsBiasKind, HarmonicsBiasLimit, HarmonicsLayer, HarmonicsPreset, HarmonicsSupply, HarmonicsTopology } from "../../api/types";
import { ValueSlider } from "../../components/ValueSlider";
import { BIAS_DEPTH, ENVELOPE_MS, SAG_DB, SUPPLY_TYPICAL, defaultBias, defaultSag, defaultScreen, layerName, withBias, withLayer, withSag } from "../../lib/effects";
import { minus } from "../../lib/format";
import type { LayerEdit as Edit } from "./HarmonicsEdit";

/** 0.5 → "0.5 ms", 250 → "250 ms", 2000 → "2.0 s". */
const fmtMs = (ms: number) => (ms >= 1000 ? `${(ms / 1000).toFixed(ms >= 10000 ? 0 : 1)} s` : ms >= 10 ? `${Math.round(ms)} ms` : `${ms.toFixed(1)} ms`);
/** A bias depth (fraction of full scale) as a signed percentage. */
export const fmtBias = (d: number) => (d === 0 ? "off" : `${d > 0 ? "+" : minus("-")}${Math.abs(100 * d).toFixed(1)} %`);

/** An envelope's attack and release: two log slider rows. */
export function EnvelopeRows({ id, name, attack, release, disabled, onChange, end }: { id: string; name: string; attack: number; release: number; disabled: boolean; onChange: (attack: number, release: number, mode: "drag" | "commit") => void; end: () => void }) {
  return (
    <>
      <div className="row">
        <label className="k" htmlFor={`${id}-att`} title={`How fast the ${name.toLowerCase()} follows a rise in level (time constant).`}>
          {name} attack
        </label>
        <ValueSlider id={`${id}-att`} label={`${name} attack`} value={attack} min={ENVELOPE_MS.min} max={ENVELOPE_MS.max} step={0.1} log disabled={disabled} format={fmtMs} onChange={(x, mode) => onChange(x, release, mode)} onEnd={end} />
      </div>
      <div className="row">
        <label className="k" htmlFor={`${id}-rel`} title={`How fast the ${name.toLowerCase()} recovers when the level falls (time constant).`}>
          {name} release
        </label>
        <ValueSlider id={`${id}-rel`} label={`${name} release`} value={release} min={ENVELOPE_MS.min} max={ENVELOPE_MS.max} step={0.1} log disabled={disabled} format={fmtMs} onChange={(x, mode) => onChange(attack, x, mode)} onEnd={end} />
      </div>
    </>
  );
}

/** Supply sag and bias shift: the curve's operating point moving with the music. */
export function DynamicsEditor({ index, layer, layers, presets, disabled, edit, end, biasLimit, canUseDonor }: { index: number; layer: ChebyshevLayer; layers: readonly HarmonicsLayer[]; presets: readonly HarmonicsPreset[]; disabled: boolean; edit: Edit; end: () => void; biasLimit?: HarmonicsBiasLimit; canUseDonor?: (index: number) => boolean }) {
  const sag = layer.sag ?? defaultSag();
  const screen = sag.screen ?? { ...defaultScreen(), depth_db: 0 };
  const regulated = sag.supply === "regulated";
  const link = layer.shared_supply;
  const donor = link && layers[link.donor_layer];
  const linked = donor?.kind === "chebyshev" && donor.enabled && donor.amount > 0;
  const suppliesOtherLayer = layers.some((l) => l.kind === "chebyshev" && l.shared_supply?.donor_layer === index);
  const donors = layers.flatMap((l, i) => i !== index && l.kind === "chebyshev" && !l.shared_supply && (canUseDonor?.(i) ?? true) ? [{ i, l }] : []);
  const bias = layer.bias ?? defaultBias();
  const id = (n: string) => `harm-${index}-${n}`;
  return (
    <div className="harm-tilt">
      <Hint as="div" className="side-label" text="The operating point on the curve moves with the music, as a tube stage's supply and bias do. Off at depth 0.">
        Under load
      </Hint>
      {(link || (!suppliesOtherLayer && donors.length > 0)) && (
        <div className="row">
          <label className="k" htmlFor={id("plate-feed")} title="Feed this stage's plate from another model's B+ through a decoupling RC. If that model is bypassed or at 0% amount, this stage uses its own supply.">
            Plate feed
          </label>
          <select id={id("plate-feed")} className="plain" disabled={disabled} value={link?.donor_layer ?? ""} onChange={(e) => {
            const value = e.target.value;
            edit((c) => withLayer(c, index, (l) => l.kind === "chebyshev" ? {
              ...l,
              shared_supply: value === "" ? undefined : { donor_layer: Number(value), rc_ms: l.shared_supply?.rc_ms ?? 100 },
            } : l), "commit");
          }}>
            <option value="">Own supply</option>
            {donors.map(({ i, l }) => (
              <option key={i} value={i}>
                {i + 1}. {layerName(l, presets)}{!l.enabled || l.amount === 0 ? " (inactive)" : ""}
              </option>
            ))}
          </select>
        </div>
      )}
      {link && (
        <div className="row">
          <label className="k" htmlFor={id("supply-rc")} title="Time constant of the decoupling resistor and capacitor. A longer time smooths the donor's sag and slows recovery.">
            Decoupling RC
          </label>
          <ValueSlider id={id("supply-rc")} label="Decoupling RC" value={link.rc_ms} min={ENVELOPE_MS.min} max={ENVELOPE_MS.max} step={0.1} log disabled={disabled} format={fmtMs} onChange={(rc_ms, mode) => edit((c) => withLayer(c, index, (l) => l.kind === "chebyshev" && l.shared_supply ? { ...l, shared_supply: { ...l.shared_supply, rc_ms } } : l), mode)} onEnd={end} />
        </div>
      )}
      <div className="row">
        <label className="k" htmlFor={id("supply")} title="The power supply behind the stage. Picking one fills in its typical sag and times (you can tune them after). Regulated: no sag.">
          Supply
        </label>
        <select
          id={id("supply")}
          className="plain"
          disabled={disabled || linked}
          value={sag.supply ?? ""}
          onChange={(e) => {
            const v = e.target.value as HarmonicsSupply | "";
            edit((c) => withSag(c, index, (s) => (v === "" ? { ...s, supply: undefined } : { ...s, supply: v, depth_db: SUPPLY_TYPICAL[v].depth_db, attack_ms: SUPPLY_TYPICAL[v].attack_ms, release_ms: SUPPLY_TYPICAL[v].release_ms })), "commit");
          }}
        >
          <option value="">Custom</option>
          {(Object.keys(SUPPLY_TYPICAL) as HarmonicsSupply[]).map((k) => (
            <option key={k} value={k} title={SUPPLY_TYPICAL[k].title}>
              {SUPPLY_TYPICAL[k].label}
            </option>
          ))}
        </select>
      </div>
      <div className="row">
        <label className="k" htmlFor={id("sag")} title="Plate sag on this model’s own supply, scaled by the model amount. The detector follows effective drive and, for a load-following stage, the output current. A shared plate feed uses its donor's sag instead.">
          Sag
        </label>
        <ValueSlider id={id("sag")} label="Sag depth" value={sag.depth_db} min={SAG_DB.min} max={SAG_DB.max} step={0.1} disabled={disabled || regulated || linked} format={(x) => (x === 0 || regulated ? "off" : `${minus("-")}${x.toFixed(1)} dB`)} onChange={(x, mode) => edit((c) => withSag(c, index, (s) => ({ ...s, depth_db: x })), mode)} onEnd={end} />
      </div>
      <EnvelopeRows id={id("sag")} name="Sag" attack={sag.attack_ms} release={sag.release_ms} disabled={disabled || regulated || linked || sag.depth_db === 0} onChange={(attack_ms, release_ms, mode) => edit((c) => withSag(c, index, (s) => ({ ...s, attack_ms, release_ms })), mode)} end={end} />
      <div className="row">
        <label className="k" htmlFor={id("screen")} title="A pentode's screen supply, fed from the rail through a dropping resistor: it sags further as screen current climbs toward full swing, and the pentode follows its screen voltage, so its curve compresses too. 0 = none (triodes, or a separately regulated screen).">
          Screen sag
        </label>
        <ValueSlider id={id("screen")} label="Screen sag depth" value={screen.depth_db} min={SAG_DB.min} max={SAG_DB.max} step={0.1} disabled={disabled || (regulated && !linked)} format={(x) => (x === 0 || (regulated && !linked) ? "off" : `${minus("-")}${x.toFixed(1)} dB`)} onChange={(x, mode) => edit((c) => withSag(c, index, (s) => ({ ...s, screen: { ...(s.screen ?? defaultScreen()), depth_db: x } })), mode)} onEnd={end} />
      </div>
      <EnvelopeRows id={id("screen")} name="Screen" attack={screen.attack_ms} release={screen.release_ms} disabled={disabled || (regulated && !linked) || screen.depth_db === 0} onChange={(attack_ms, release_ms, mode) => edit((c) => withSag(c, index, (s) => ({ ...s, screen: { ...(s.screen ?? defaultScreen()), attack_ms, release_ms } })), mode)} end={end} />
      <div className="row">
        <label className="k" htmlFor={id("bias-kind")} title="Cathode bias: the average current under drive raises the cathode voltage, so the operating point moves with an envelope of the drive (its time constants: the cathode resistor on its bypass capacitor), and it re-centres as the rail sags. Fixed bias: drive does not move it, but a sagging rail leaves the fixed grid voltage relatively further out, so the point moves with the sag, by the depth at the full sag.">
          Bias
        </label>
        <select id={id("bias-kind")} className="plain" disabled={disabled} value={bias.kind ?? "cathode"} onChange={(e) => edit((c) => withBias(c, index, (b) => ({ ...b, kind: e.target.value as HarmonicsBiasKind })), "commit")}>
          <option value="cathode">Cathode (self) bias</option>
          <option value="fixed">Fixed bias</option>
        </select>
      </div>
      <div className="row">
        <label className="k" htmlFor={id("bias-pair")} title="Single-ended: one tube, so a shifted operating point reads the curve off-centre and adds even harmonics. Push-pull: a balanced pair whose halves shift together; its output is their difference, so the shift moves only the odd harmonics (the curve's even ones, the pair's mismatch, are read unshifted; sag still moves them).">
          Tubes
        </label>
        <select id={id("bias-pair")} className="plain" disabled={disabled} value={bias.topology ?? "single_ended"} onChange={(e) => edit((c) => withBias(c, index, (b) => ({ ...b, topology: e.target.value as HarmonicsTopology })), "commit")}>
          <option value="single_ended">Single-ended</option>
          <option value="push_pull">Push-pull pair</option>
        </select>
      </div>
      <div className="row">
        <label className="k" htmlFor={id("bias")} title="Bias shift: how far the operating point moves at full shift, up (+) or down (−, toward cutoff) the curve, so odd orders turn partly into even ones (times the amount). The small-signal level never changes. 0 = off.">
          Bias shift
        </label>
        <ValueSlider id={id("bias")} label="Bias depth" value={Math.round(bias.depth * 1000) / 10} min={100 * BIAS_DEPTH.min} max={100 * BIAS_DEPTH.max} step={0.5} disabled={disabled} format={(x) => fmtBias(x / 100)} onChange={(x, mode) => edit((c) => withBias(c, index, (b) => ({ ...b, depth: x / 100 })), mode)} onEnd={end} />
      </div>
      {biasLimit && (
        <div className="notice warn" role="status">
          Bias limited to {fmtBias(biasLimit.reach)} of {fmtBias(biasLimit.depth)} (the depth times the amount): further out, this curve's harmonics would raise its worst-case peak by more than 1 dB.
        </div>
      )}
      <EnvelopeRows id={id("bias")} name="Bias" attack={bias.attack_ms} release={bias.release_ms} disabled={disabled || bias.depth === 0 || bias.kind === "fixed"} onChange={(attack_ms, release_ms, mode) => edit((c) => withBias(c, index, (b) => ({ ...b, attack_ms, release_ms })), mode)} end={end} />
    </div>
  );
}
