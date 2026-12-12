// Windowed sinc: the window choice, length, cutoff and phase of a kernel
// shaped by a window, in the order the engine reads them.

import { Seg } from "../../../components/Seg";
import type { FieldError, Length } from "../../../api/types";
import { fmtInt, fmtRate } from "../../../lib/format";
import {
  bandRate,
  setCutoffMode,
  setLengthRule,
  setWindowType,
  WINDOW_LABEL,
  type ErrorGroup,
  type LengthRule,
  type SincDesign,
  type WindowType,
} from "../../../lib/upsampling/filterDesign";
import { resolveRateRatio } from "../../../lib/upsampling/upsamplerRate";
import { BandRow, CutoffParams } from "./cutoff";
import { LengthParams } from "./length";
import { FieldErrors, Row, RowPair } from "./parts";
import { PhaseRow } from "./phase";
import type { CustomProps } from "./types";
import { WindowParams } from "./window";

const WINDOW_TIPS: Record<WindowType, string> = {
  kaiser: "Kaiser: equal sidelobes; β trades transition width against stopband depth",
  gaussian: "Gaussian: the impulse fades out smoothly instead of ringing; a wider transition for the same length",
  flattop: "Flat-top: very deep stopband from a published coefficient set; a wide transition",
  chebyshev: "Dolph-Chebyshev: every sidelobe at the level you set, the narrowest main lobe for it",
  nuttall: "Nuttall: a four-term cosine window, about −98 dB sidelobes",
  hann: "Hann: a raised cosine, gentle and short; about −31 dB sidelobes",
  tukey: "Tukey: flat in the middle, tapered at the ends. Linear phase and a manual length and cutoff only",
  dpss: "DPSS (Slepian): the most energy near DC of any window of its length; close to Kaiser, about 1 to 2 dB deeper at the same length. Set by NW, the time-bandwidth product",
};

export function SincControls({ design: d, onEdit, off, lengths, groups, check, readoutRate, measured, target }: CustomProps & { design: SincDesign; lengths: Partial<Record<LengthRule, Length>>; groups: Partial<Record<ErrorGroup, FieldError[]>> }) {
  const tukey = d.window.type === "tukey";
  const searched = d.length.rule === "band" || d.length.rule === "auto";
  const tukeyWhy = tukey ? "The Tukey window has no calibrated stopband: use a manual length." : null;
  const plan = check.check?.plans.find((p) => p.source_rate === readoutRate) ?? null;
  return (
    <>
      <Row label="Window" title="The window shaping the sinc kernel">
        <Seg<WindowType>
          label="Window"
          value={d.window.type}
          disabled={off}
          onChange={(t) => onEdit(setWindowType(d, t))}
          options={(Object.keys(WINDOW_LABEL) as WindowType[]).map((t) => [t, WINDOW_LABEL[t], WINDOW_TIPS[t]])}
        />
        <WindowParams design={d} onEdit={onEdit} off={off} measured={measured} />
      </Row>
      <FieldErrors errors={groups.window} />
      <Row label="Length" title="How long the kernel is: longer is steeper, costs more CPU and (linear phase) more delay">
        <Seg<LengthRule>
          label="Length rule"
          value={d.length.rule === "band" ? null : d.length.rule}
          disabled={off}
          onChange={(rule) => onEdit(setLengthRule(d, rule, lengths))}
          options={[
            ["fixed", "Taps", "A number of taps at the output rate (on the intermediate grid at a fractional ratio): lasts a shorter time at a higher ratio"],
            ["per_input", "Per input sample", "Taps per input sample (× the ratio at the output): the filter lasts the same time at every ratio. Fractional ratios need this for long filters"],
            ["output_span", "Constant time", "About the same length in time at every output rate (a power of two of output taps): integer ratios only"],
            ["auto", "Automatic", tukeyWhy ?? "The engine finds the shortest filter that meets an accuracy target between the band edges (Cutoff: Band)", tukeyWhy !== null && d.length.rule !== "auto"],
          ]}
        />
        <LengthParams design={d} onEdit={onEdit} off={off} readoutRate={readoutRate} />
      </Row>
      <FieldErrors errors={groups.length} />
      {plan && plan.plan.grid_taps > 0 && !(d.length.rule === "fixed" && plan.ratio.down === 1 && plan.plan.grid_taps === d.length.taps) && (
        <div className="ups-adv-readout">
          {plan.plan.grid_taps_exact ? "" : "≤ "}
          {fmtInt(plan.plan.grid_taps)} taps at {fmtRate(readoutRate)} ({plan.ratio.down === 1 ? `×${plan.ratio.up}` : `${plan.ratio.up}/${plan.ratio.down}`})
          {measured && measured.taps !== plan.plan.grid_taps && measured.source_rate === readoutRate ? ` · the engine picked ${fmtInt(measured.taps)}` : ""}
        </div>
      )}
      <RowPair>
        <Row label="Cutoff" title="Where the filter rolls off, as a fraction of the lower Nyquist (the source's when upsampling)">
          <Seg
            label="Cutoff mode"
            value={d.cutoff.mode}
            disabled={off}
            onChange={(m) => onEdit(setCutoffMode(d, m))}
            options={[
              ["fraction", "Fraction", "Put the −6 dB point at a fraction of the Nyquist you choose: 1 is full band, about 0.95 apodizing"],
              ["nyquist_stop", "Stop at Nyquist", tukeyWhy ?? "Put the end of the transition at the Nyquist (no imaging): the engine places the cutoff from the window and length", tukeyWhy !== null && d.cutoff.mode !== "nyquist_stop"],
              ["band", "Band", tukeyWhy ?? "Give where the passband ends, where the stopband starts and how deep: the engine picks the length (and β)", tukeyWhy !== null && d.cutoff.mode !== "band"],
            ]}
          />
          <CutoffParams design={d} onEdit={onEdit} off={off} readoutRate={readoutRate} />
        </Row>
        <PhaseRow design={d} onEdit={onEdit} off={off} />
      </RowPair>
      <FieldErrors errors={groups.phase} />
      {d.cutoff.mode === "band" && <BandRow design={d} onEdit={onEdit} off={off} readoutRate={readoutRate} bandAt={bandRate(readoutRate, plan?.ratio ?? resolveRateRatio(target, readoutRate))} />}
      {searched && d.cutoff.mode !== "band" && <span className="hint">A band or automatic length needs the Band cutoff.</span>}
      <FieldErrors errors={groups.cutoff} />
    </>
  );
}
