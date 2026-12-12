// The cutoff: a fraction of the Nyquist, or the band edges (passband end,
// stopband start, depth) the engine designs to.

import type { SincDesign } from "../../../lib/upsampling/filterDesign";
import { NumField } from "../../../components/NumField";
import { Seg } from "../../../components/Seg";
import { clamp, fmtInt, fmtRate } from "../../../lib/format";
import { bandPassbandEnd, bandPinMisfit, isStepped, steppedAt, steppedText } from "../../../lib/upsampling/filterDesign";
import { Row } from "./parts";
import type { Edit } from "./types";

export function CutoffParams({ design: d, onEdit, off, readoutRate }: { design: SincDesign; onEdit: Edit; off: boolean; readoutRate: number }) {
  const c = d.cutoff;
  if (c.mode !== "fraction") return null;
  const v = c.value;
  if (isStepped(v)) {
    return (
      <>
        <span className="hint">{steppedText(v, (x) => x.toFixed(3))} × Nyquist</span>
        <button type="button" className="btn small" disabled={off} title="Use one cutoff at every source rate (the one for the rate shown)" onClick={() => onEdit({ ...d, cutoff: { ...c, value: steppedAt(v, readoutRate) } })}>
          Use one value
        </button>
      </>
    );
  }
  const keep = d.preserve_samples;
  return (
    <>
      <NumField
        className="ups-num"
        label="Cutoff"
        unit="× Nyquist"
        value={v}
        disabled={off || keep}
        format={(x) => x.toFixed(4)}
        title={keep ? "Keeping the input samples needs the cutoff at 1.0" : "The −6 dB point as a fraction of the Nyquist (above 0, up to 1): 1 is full band, lower rolls off earlier"}
        onCommit={(x) => onEdit({ ...d, cutoff: { ...c, value: clamp(Math.round(x * 1e6) / 1e6, 0.01, 1) } })}
      />
      <span className="hint" title={`The cutoff at the ${fmtRate(readoutRate)} source rate the page previews`}>
        = {fmtInt((v * readoutRate) / 2)} Hz
      </span>
    </>
  );
}

/** "20000", "20k", "20 kHz", "20000 Hz" as Hz. */
function parseHz(text: string): number | null {
  const m = /^\s*([0-9]*\.?[0-9]+)\s*(k|khz|hz)?\s*$/i.exec(text);
  if (!m) return null;
  const v = Number(m[1]) * (m[2] && m[2].toLowerCase().startsWith("k") ? 1000 : 1);
  return Number.isFinite(v) && v > 0 ? v : null;
}

/**
 * `bandAt`: the rate whose Nyquist the band's fractions are of at the
 * previewed source rate (the output rate when decimating).
 */
export function BandRow({ design: d, onEdit, off, readoutRate, bandAt }: { design: SincDesign; onEdit: Edit; off: boolean; readoutRate: number; bandAt: number }) {
  const c = d.cutoff;
  if (c.mode !== "band") return null;
  const put = (p: Partial<typeof c>) => onEdit({ ...d, cutoff: { ...c, ...p } });
  const auto = d.length.rule === "auto";
  // The passband end is a fraction of the Nyquist (it scales with the
  // source rate) or a frequency (`passband_end_hz`: the same at every rate;
  // the fraction stays as the fallback where the frequency does not fit).
  const hz = c.passband_end_hz ?? null;
  const nyq = bandAt / 2;
  const misfit = bandPinMisfit(c, bandAt) !== null;
  const fallback = `${c.passband_end.toFixed(3)} × Nyquist`;
  const setUnit = (u: "nyq" | "hz") => {
    if (u === "hz") put({ passband_end_hz: Math.round(c.passband_end * nyq) });
    else put({ passband_end_hz: undefined, passband_end: clamp(Math.round(bandPassbandEnd(c, bandAt) * 1e4) / 1e4, 0.5, 1) });
  };
  return (
    <Row
      label="Band edges"
      title={
        hz === null
          ? "Fractions of the Nyquist (1.0 = 22.05 kHz at 44.1 kHz)"
          : `The passband ends at ${fmtInt(hz)} Hz at every source rate; the stopband start is a fraction of the Nyquist. Where ${fmtInt(hz)} Hz does not fit below the stopband (a low source rate), the passband ends at ${fallback} instead`
      }
    >
      {hz === null ? (
        <NumField
          className="ups-num"
          label="Pass to"
          unit="× Nyq"
          value={c.passband_end}
          disabled={off}
          format={(v) => v.toFixed(3)}
          title="End of the passband (0.5 to 1): up to here the response stays flat within the accuracy target"
          onCommit={(v) => put({ passband_end: clamp(v, 0.5, 1) })}
        />
      ) : (
        <NumField
          className="ups-num"
          label="Pass to"
          unit="Hz"
          value={hz}
          disabled={off}
          format={(v) => fmtInt(v)}
          parse={parseHz}
          title={`End of the passband in Hz, the same at every source rate (type 20000 or 20k). Where it does not fit below the stopband, ${fallback} stands in`}
          onCommit={(v) => put({ passband_end_hz: Math.round(clamp(v, 1000, 384000)) })}
        />
      )}
      <Seg<"nyq" | "hz">
        label="Passband end unit"
        value={hz === null ? "nyq" : "hz"}
        disabled={off}
        onChange={setUnit}
        options={[
          ["nyq", "× Nyq", "A fraction of the source Nyquist: the band scales with the source rate"],
          ["hz", "Hz", "A frequency: the passband ends there at every source rate, so higher rates get a wider transition and a shorter filter"],
        ]}
      />
      <span className="hint" title={`At the ${fmtRate(readoutRate)} source rate the page previews`}>
        {hz === null
          ? `= ${fmtInt(c.passband_end * nyq)} Hz`
          : misfit
            ? `does not fit at ${fmtRate(readoutRate)}: ${fallback} (${fmtInt(c.passband_end * nyq)} Hz)`
            : `= ${(hz / nyq).toFixed(3)} × Nyq`}
      </span>
      <NumField
        className="ups-num"
        label="Stop from"
        unit="× Nyq"
        value={c.stopband_start}
        disabled={off}
        format={(v) => v.toFixed(3)}
        title="Start of the stopband (above the passband end, up to 1.5). 1.0 puts it at the Nyquist (no imaging); above 1 lets images of the top of the band through for a shorter filter"
        onCommit={(v) => put({ stopband_start: clamp(v, 0.5, 1.5) })}
      />
      {!auto && (
        <NumField
          className="ups-num"
          label="Depth"
          unit="dB"
          value={c.attenuation_db}
          disabled={off}
          format={(v) => v.toFixed(0)}
          title="Stopband attenuation, 55 to 225 dB (minimum and intermediate phase by zero reflection: up to 190). Deeper: a longer filter"
          onCommit={(v) => put({ attenuation_db: Math.round(clamp(v, 55, 225) * 10) / 10 })}
        />
      )}
      {auto && <span className="hint">Depth: the accuracy target</span>}
    </Row>
  );
}
