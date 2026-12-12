// The window's own value: β, α, the flat-top set, the sidelobe level, NW or
// the taper, or where the engine derives it from the band.

import type { UpsamplerResponse, Window } from "../../../api/types";
import { NumField } from "../../../components/NumField";
import { clamp } from "../../../lib/format";
import {
  DEFAULT_BETA,
  DEFAULT_GAUSSIAN_DB,
  DEFAULT_NW,
  NW_RANGE,
  FLATTOP_LABEL,
  setWindow,
  sidelobeDb,
  sidelobeRatio,
  windowValueGiven,
  type SincDesign,
} from "../../../lib/upsampling/filterDesign";
import { kaiserAttenuationDb } from "../../../lib/upsampling/upsamplerLimits";
import type { Edit } from "./types";

export function WindowParams({ design: d, onEdit, off, measured }: { design: SincDesign; onEdit: Edit; off: boolean; measured: UpsamplerResponse | null }) {
  const w = d.window;
  const put = (nw: Window) => onEdit(setWindow(d, nw));
  // A band cutoff derives the window's value from the depth (or the
  // accuracy target); a fraction or stop-at-Nyquist cutoff needs it given.
  const given = windowValueGiven(d);
  const from = d.length.rule === "auto" ? "the accuracy target" : "the band depth";
  const used = measured && measured.effective_kaiser_beta > 0 ? measured.effective_kaiser_beta : null;
  switch (w.type) {
    case "kaiser":
      if (!given) {
        return (
          <span className="ups-derived" title={`With the Band cutoff the engine derives β from ${from}. Pick Fraction or Stop at Nyquist to set β yourself.`}>
            β {used !== null ? `${Number(used.toFixed(2))} ` : ""}from {from}
          </span>
        );
      }
      return (
        <>
          <NumField
            className="ups-num ups-num-short"
            label="Beta"
            value={w.beta ?? DEFAULT_BETA}
            disabled={off}
            format={(v) => String(Number(v.toFixed(4)))}
            title={`Kaiser β, 0 to 40 (minimum and intermediate phase by zero reflection: 2 to 20); now about a ${kaiserAttenuationDb(w.beta ?? DEFAULT_BETA).toFixed(0)} dB stopband. Higher: a deeper stopband and a wider transition. With the Band cutoff the engine derives it instead`}
            onCommit={(v) => put({ ...w, beta: clamp(v, 0, 40) })}
          />
        </>
      );
    case "gaussian":
      if ("alpha" in w) {
        return (
          <NumField
            className="ups-num ups-num-short"
            label="Alpha"
            value={w.alpha}
            disabled={off}
            format={(v) => v.toFixed(3)}
            title="Gaussian α: the width as a fraction of the half length, 0.05 to 0.5. Smaller: a narrower window, a wider transition and a deeper stopband"
            onCommit={(v) => put({ ...w, alpha: clamp(Math.round(v * 1e4) / 1e4, 0.05, 0.5) })}
          />
        );
      }
      if (!given) {
        return (
          <span className="ups-derived" title={`With the Band cutoff the engine sets the window's stopband from ${from}. Pick Fraction or Stop at Nyquist to set it yourself.`}>
            Stopband {used !== null ? `${kaiserAttenuationDb(used).toFixed(0)} dB ` : ""}from {from}
          </span>
        );
      }
      return (
        <NumField
          className="ups-num ups-num-short"
          label="Stopband"
          unit="dB"
          value={w.stopband_db ?? DEFAULT_GAUSSIAN_DB}
          disabled={off}
          format={(v) => v.toFixed(0)}
          title="Where the window is cut: the stopband it aims at, 55 to 225 dB. Deeper: a longer window for the same transition. With the Band cutoff the engine sets it from the depth instead"
          onCommit={(v) => put({ ...w, stopband_db: Math.round(clamp(v, 55, 225)) })}
        />
      );
    case "flattop":
      return (
        <select className="plain" aria-label="Flat-top coefficient set" title="The published flat-top coefficient set: HFT196D, HFT223D, HFT248D (deeper, wider)" disabled={off} value={w.set} onChange={(e) => put({ ...w, set: e.target.value as typeof w.set })}>
          {(Object.keys(FLATTOP_LABEL) as (keyof typeof FLATTOP_LABEL)[]).map((s) => (
            <option key={s} value={s}>
              {FLATTOP_LABEL[s]}
            </option>
          ))}
        </select>
      );
    case "chebyshev":
      return (
        <NumField
          className="ups-num ups-num-short"
          label="Sidelobes"
          unit="dB"
          value={sidelobeDb(w.sidelobe_ratio)}
          disabled={off}
          format={(v) => `−${v.toFixed(1)}`}
          title="The level of every sidelobe below the main lobe, 40 to 220 dB (zero-reflection phase: up to 190). Deeper: a wider main lobe"
          onCommit={(v) => put({ ...w, sidelobe_ratio: sidelobeRatio(clamp(Math.abs(v), 40, 220)) })}
        />
      );
    case "dpss":
      if (!given) {
        return (
          <span className="ups-derived" title={`With the Band cutoff the engine derives NW from ${from}. Pick Fraction or Stop at Nyquist to set NW yourself.`}>
            NW from {from}
          </span>
        );
      }
      return (
        <NumField
          className="ups-num ups-num-short"
          label="NW"
          value={w.nw ?? DEFAULT_NW}
          disabled={off}
          format={(v) => String(Number(v.toFixed(3)))}
          title={`Time-bandwidth product, ${NW_RANGE[0]} to ${NW_RANGE[1]}: the main lobe is about NW bins wide; now about a ${Math.round(kaiserAttenuationDb(Math.PI * (w.nw ?? DEFAULT_NW)) - 12)} dB stopband (Kaiser β ≈ π·NW). Higher: deeper and wider. With the Band cutoff the engine derives it instead`}
          onCommit={(v) => put({ ...w, nw: clamp(Math.round(v * 1000) / 1000, NW_RANGE[0], NW_RANGE[1]) })}
        />
      );
    case "tukey":
      return (
        <NumField
          className="ups-num ups-num-short"
          label="Taper"
          value={w.taper}
          disabled={off}
          format={(v) => v.toFixed(2)}
          title="Fraction of each half of the kernel that tapers (above 0, up to 1; 1 is a Hann window)"
          onCommit={(v) => put({ ...w, taper: clamp(Math.round(v * 1000) / 1000, 0.001, 1) })}
        />
      );
    default:
      return null;
  }
}
