/** The approximation's curve: the harmonic levels and signs, polarity, drive and amount. */

import { Hint } from "../../components/Hint";
import type { ChebyshevLayer, HarmonicSign, HarmonicsLayer } from "../../api/types";
import { Seg } from "../../components/Seg";
import { ValueSlider } from "../../components/ValueSlider";
import { HARMONIC_DB, HARMONIC_DRIVE, withLayer, withOrderLevel, withOrderSign } from "../../lib/effects";
import { fmtDb, minus } from "../../lib/format";
import { stash } from "../../store/shared";
import type { LayerEdit as Edit } from "./HarmonicsEdit";
import { ORDINAL, ORDER_TITLE, SIGN_TITLE } from "./HarmonicsOrderText";

/** A harmonic's sign as one compact button: a + | − pill with the current
 *  sign lit. A click (or Space, Enter) flips it; the + and − keys set it. */
function SignToggle({ label, value, disabled, title, onChange }: { label: string; value: HarmonicSign; disabled: boolean; title: string; onChange: (s: HarmonicSign) => void }) {
  const other: HarmonicSign = value === "+" ? "-" : "+";
  const name = (s: HarmonicSign) => (s === "+" ? "positive" : "negative");
  return (
    <button
      type="button"
      className="sign-toggle"
      disabled={disabled}
      aria-label={`${label}: ${name(value)}`}
      title={`${name(value)[0].toUpperCase()}${name(value).slice(1)}. Click to make it ${name(other)}. ${title}`}
      onClick={() => onChange(other)}
      onKeyDown={(e) => {
        if (e.ctrlKey || e.metaKey || e.altKey) return;
        const want: HarmonicSign | null = e.key === "+" || e.key === "=" ? "+" : e.key === "-" || e.key === "_" ? "-" : null;
        if (!want) return;
        e.preventDefault();
        if (want !== value) onChange(want);
      }}
    >
      <span aria-hidden="true" className={value === "+" ? "on" : undefined}>+</span>
      <span aria-hidden="true" className={value === "-" ? "on" : undefined}>{minus("-")}</span>
    </button>
  );
}

export function CurveEditor({ index, layer, disabled, edit, end }: { index: number; layer: ChebyshevLayer; disabled: boolean; edit: Edit; end: () => void }) {
  const set = (patch: Partial<ChebyshevLayer>, mode: "drag" | "commit" = "commit") => edit((c) => withLayer(c, index, (l) => ({ ...l, ...patch }) as HarmonicsLayer), mode);
  const toggleOrder = (order: number, on: boolean) => edit((c) => {
    const item = c.layers[index];
    if (item?.kind !== "chebyshev") return c;
    const key = `harmonics-${index}-${order}`;
    const level = item.levels_db[order];
    if (!on && level != null) stash(key, level);
    return withOrderLevel(c, index, order, on ? level ?? stash<number>(key) ?? -70 : null);
  });
  return (
    <>
      {layer.levels_db.map((v, k) => {
        const present = v !== null && v !== undefined;
        const id = `harm-${index}-h${k + 2}`;
        return (
          <div className="row harm-order" key={k}>
            <div className="k harm-k">
              <Hint as="label" htmlFor={id} text={`${ORDER_TITLE[k]} Level relative to the fundamental for a full-scale sine at drive 0 dB, −120 to −20 dB.`} name={`About H${k + 2}`}>
                H{k + 2} <span className="hint">{ORDINAL[k]}</span>
              </Hint>
              <label className="check" title={present ? `Turn H${k + 2} off` : `Turn H${k + 2} on`}>
                <input type="checkbox" checked={present} disabled={disabled} onChange={(e) => toggleOrder(k, e.target.checked)} />
                <span className="sr-only">H{k + 2} on</span>
              </label>
            </div>
            <ValueSlider
              id={id}
              label={`H${k + 2} level`}
              value={v ?? -70}
              min={HARMONIC_DB.min}
              max={HARMONIC_DB.max}
              step={0.5}
              disabled={disabled || !present}
              format={(x) => (present ? `${fmtDb(x, 1)} dB` : "off")}
              title="−120 to −20 dB below the fundamental"
              onChange={(x, mode) => edit((c) => withOrderLevel(c, index, k, x), mode)}
              onEnd={end}
            />
            <SignToggle
              label={`H${k + 2} sign`}
              value={layer.signs[k] ?? "+"}
              disabled={disabled || !present}
              title={SIGN_TITLE(k)}
              onChange={(s) => edit((c) => withOrderSign(c, index, k, s))}
            />
          </div>
        );
      })}
      <div className="row">
        <span className="k" title="Flips every even order's sign at once: which half-wave is flattened.">
          Polarity
        </span>
        <Seg<"normal" | "inverted">
          label="Even-order polarity"
          value={layer.invert_even ? "inverted" : "normal"}
          disabled={disabled}
          onChange={(m) => set({ invert_even: m === "inverted" })}
          options={[
            ["normal", "Normal", "Even orders as signed above."],
            ["inverted", "Even inverted", "Every even order's sign flipped."],
          ]}
        />
      </div>
      <div className="row">
        <label className="k" htmlFor={`harm-${index}-drive`} title="Where a full-scale sine sits on the curve, below the preset's reference. Lower drive moves down the curve: each harmonic H_k falls by about k − 1 dB per dB.">
          Drive
        </label>
        <ValueSlider id={`harm-${index}-drive`} label="Drive" value={layer.drive_db} min={HARMONIC_DRIVE.min} max={HARMONIC_DRIVE.max} step={0.5} disabled={disabled} format={(x) => `${fmtDb(x, 1)} dB`} onChange={(x, mode) => set({ drive_db: x }, mode)} onEnd={end} />
      </div>
      <div className="row">
        <label className="k" htmlFor={`harm-${index}-amount`} title="Scales the model’s distortion terms: 100 % is the levels as set, 0 % none.">
          Amount
        </label>
        <ValueSlider id={`harm-${index}-amount`} label="Amount" value={Math.round(layer.amount * 100)} min={0} max={100} step={1} disabled={disabled}
          format={(x) => `${x.toFixed(0)} %`} onChange={(x, mode) => set({ amount: x / 100 }, mode)} onEnd={end} />
      </div>
    </>
  );
}
