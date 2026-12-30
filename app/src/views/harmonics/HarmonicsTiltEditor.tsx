/** A Chebyshev layer's frequency tilt and per-order overrides. */

import { Hint } from "../../components/Hint";
import type { ChebyshevLayer, HarmonicsTilt, OrderTilt, TiltShelf } from "../../api/types";
import { Seg } from "../../components/Seg";
import { ValueSlider } from "../../components/ValueSlider";
import { TILT_DB, TILT_HIGH_DEFAULT_SLOPE, TILT_HIGH_HZ, TILT_LOW_DEFAULT_SLOPE, TILT_LOW_HZ, TILT_SLOPES, defaultTilt, orderShelves, withLayer, withOrderTilt, withShelfSlope, withTilt } from "../../lib/effects";
import { fmtDb } from "../../lib/format";
import type { LayerEdit as Edit } from "./HarmonicsEdit";
import { fmtHz } from "./HarmonicsFormat";

const fmtRise = (db: number) => (db === 0 ? "off" : `${fmtDb(db, 1)} dB`);

const SLOPE_TITLE =
  "How steep the rise can get, in dB per octave (the shelf's filter order × 6). It is the limit the slope approaches: a rise of a few dB never gets that steep; a higher setting then makes the same rise over fewer octaves, closer to the corner. A 24 dB rise reaches about 88% of it.";

/** A shelf's rise, corner and slope: two slider rows and a slope picker. */
function ShelfRows({
  id,
  name,
  shelf,
  range,
  defaultSlope,
  cornerTitle,
  riseTitle,
  disabled,
  onChange,
  end,
}: {
  id: string;
  name: string;
  shelf: TiltShelf;
  range: { min: number; max: number };
  defaultSlope: number;
  cornerTitle: string;
  riseTitle: string;
  disabled: boolean;
  onChange: (s: TiltShelf, mode: "drag" | "commit") => void;
  end: () => void;
}) {
  const slope = shelf.slope ?? defaultSlope;
  return (
    <>
      <div className="row">
        <label className="k" htmlFor={`${id}-db`} title={riseTitle}>
          {name} rise
        </label>
        <ValueSlider id={`${id}-db`} label={`${name} rise`} value={shelf.db} min={TILT_DB.min} max={TILT_DB.max} step={0.5} disabled={disabled} format={fmtRise} onChange={(x, mode) => onChange({ ...shelf, db: x }, mode)} onEnd={end} />
      </div>
      <div className="row">
        <label className="k" htmlFor={`${id}-hz`} title={cornerTitle}>
          {name} corner
        </label>
        <ValueSlider id={`${id}-hz`} label={`${name} corner`} value={shelf.hz} min={range.min} max={range.max} step={1} log disabled={disabled || shelf.db === 0} format={fmtHz} onChange={(x, mode) => onChange({ ...shelf, hz: x }, mode)} onEnd={end} />
      </div>
      <div className="row">
        <span className="k" title={SLOPE_TITLE}>
          {name} slope
        </span>
        <Seg<number>
          label={`${name} slope`}
          value={slope}
          disabled={disabled || shelf.db === 0}
          onChange={(v) => onChange(withShelfSlope(shelf, v, defaultSlope), "commit")}
          options={TILT_SLOPES.map((v) => [v, `${v}`, `Up to ${v} dB per octave${v === defaultSlope ? " (default)" : ""}`] as [number, string, string])}
        />
        <span className="hint">dB/oct</span>
      </div>
    </>
  );
}

const LOW_RISE_TITLE = "How far the harmonics rise toward the bass (below the corner, at up to the slope, until they reach this), as a transformer core nearing saturation does. Negative falls instead. Levels hold at 1 kHz.";
const LOW_CORNER_TITLE = "Below this fundamental frequency the harmonics start to rise.";
const HIGH_RISE_TITLE = "How far the harmonics rise toward the treble (above the corner, at up to the slope, until they reach this), as in an amplifier whose feedback falls with frequency. Negative falls instead. Levels hold at 1 kHz.";
const HIGH_CORNER_TITLE = "Above this fundamental frequency the harmonics start to rise.";

/** The layer's frequency tilt: bass and treble shelves, and per-order overrides under "Advanced". */
export function TiltEditor({ index, layer, disabled: off, edit, end }: { index: number; layer: ChebyshevLayer; disabled: boolean; edit: Edit; end: () => void }) {
  const t: HarmonicsTilt = layer.tilt ?? defaultTilt();
  const setTilt = (fn: (t: HarmonicsTilt) => HarmonicsTilt, mode: "drag" | "commit" = "commit") => edit((c) => withTilt(c, index, fn), mode);
  const id = (n: string) => `harm-${index}-tilt-${n}`;
  const overrides = (t.orders ?? []).filter((o) => o).length;
  const disabled = off;
  return (
    <div className="harm-tilt">
      <div className="row">
        <Hint as="div" className="side-label" text="Harmonic levels that change with the fundamental's frequency. Small signals keep a flat response.">
          Against frequency
        </Hint>
        {layer.tilt && <button type="button" className="btn small" disabled={disabled} onClick={() => edit((config) => withLayer(config, index, (current) => {
          if (current.kind !== "chebyshev") return current;
          const { tilt: _tilt, ...rest } = current;
          return rest;
        }))}>Clear frequency tilt</button>}
      </div>
      <ShelfRows id={id("low")} name="Bass" shelf={t.low} range={TILT_LOW_HZ} defaultSlope={TILT_LOW_DEFAULT_SLOPE} cornerTitle={LOW_CORNER_TITLE} riseTitle={LOW_RISE_TITLE} disabled={disabled} onChange={(low, mode) => setTilt((x) => ({ ...x, low }), mode)} end={end} />
      <div className="row">
        <span className="k" />
        <label className="check" title="By default the bass rise applies to the odd orders only, as core saturation (symmetrical) adds mostly odd harmonics.">
          <input type="checkbox" checked={!!t.low_even} disabled={disabled || t.low.db === 0} onChange={(e) => setTilt((x) => ({ ...x, low_even: e.target.checked }))} />
          <span>Even orders too</span>
        </label>
      </div>
      <ShelfRows id={id("high")} name="Treble" shelf={t.high} range={TILT_HIGH_HZ} defaultSlope={TILT_HIGH_DEFAULT_SLOPE} cornerTitle={HIGH_CORNER_TITLE} riseTitle={HIGH_RISE_TITLE} disabled={disabled} onChange={(high, mode) => setTilt((x) => ({ ...x, high }), mode)} end={end} />
      <details className="harm-advanced">
        <summary>
          Advanced: per-order tilt{overrides > 0 && <span className="hint"> / {overrides} overridden</span>}
        </summary>
        <p className="stage-note">An order with its own tilt ignores the model’s (its bass rise applies whatever its order).</p>
        {layer.levels_db.map((v, i) => {
          const k = i + 2;
          const own = t.orders?.[i] ?? null;
          const setOwn = (o: OrderTilt | null, mode: "drag" | "commit" = "commit") => setTilt((x) => withOrderTilt(x, k, o), mode);
          return (
            <div className="harm-order-tilt" key={k}>
              <label className="check" title={own ? `H${k} back to the model’s tilt` : `Give H${k} its own tilt, starting from what it gets now`}>
                <input type="checkbox" checked={own !== null} disabled={disabled} onChange={(e) => setOwn(e.target.checked ? orderShelves(t, k) : null)} />
                <span>
                  H{k} own tilt{v === null || v === undefined ? <span className="hint"> (order off)</span> : null}
                </span>
              </label>
              {own && (
                <>
                  <ShelfRows id={id(`h${k}-low`)} name={`H${k} bass`} shelf={own.low} range={TILT_LOW_HZ} defaultSlope={TILT_LOW_DEFAULT_SLOPE} cornerTitle={LOW_CORNER_TITLE} riseTitle={LOW_RISE_TITLE} disabled={disabled} onChange={(low, mode) => setOwn({ ...own, low }, mode)} end={end} />
                  <ShelfRows id={id(`h${k}-high`)} name={`H${k} treble`} shelf={own.high} range={TILT_HIGH_HZ} defaultSlope={TILT_HIGH_DEFAULT_SLOPE} cornerTitle={HIGH_CORNER_TITLE} riseTitle={HIGH_RISE_TITLE} disabled={disabled} onChange={(high, mode) => setOwn({ ...own, high }, mode)} end={end} />
                </>
              )}
            </div>
          );
        })}
      </details>
    </div>
  );
}
