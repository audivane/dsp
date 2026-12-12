// Optimal low-pass designs (equiripple or least squares): the method, the
// length and the band edges they are designed for.

import { Seg } from "../../../components/Seg";
import { NumField } from "../../../components/NumField";
import { clamp, fmtInt } from "../../../lib/format";
import type { FieldError, Length, OptimalMethod } from "../../../api/types";
import {
  type ErrorGroup,
  type OptimalDesign,
  type OptimalLengthRule,
  OPTIMAL_LABEL,
  OPTIMAL_MAX_DB,
  OPTIMAL_MAX_TAPS,
  parseTaps,
  setOptimalLengthRule,
  setOptimalMethod,
} from "../../../lib/upsampling/filterDesign";
import { FieldErrors, Row, RowPair } from "./parts";
import { PhaseRow } from "./phase";
import type { Edit } from "./types";

const OPTIMAL_TIPS: Record<OptimalMethod, string> = {
  equiripple: `Parks-McClellan: every error ripple at one level, the smallest largest error for the length. Up to ${fmtInt(OPTIMAL_MAX_TAPS.equiripple)} taps on the grid and ${OPTIMAL_MAX_DB.equiripple} dB`,
  least_squares: `The smallest summed squared error: the error is largest at the band edges and falls away from them. Up to ${fmtInt(OPTIMAL_MAX_TAPS.least_squares)} taps and ${OPTIMAL_MAX_DB.least_squares} dB`,
};

export function OptimalControls({ design: d, onEdit, off, groups }: { design: OptimalDesign; onEdit: Edit; off: boolean; groups: Partial<Record<ErrorGroup, FieldError[]>> }) {
  const l = d.length;
  const max = OPTIMAL_MAX_TAPS[d.method];
  const maxDb = OPTIMAL_MAX_DB[d.method];
  const put = (length: Length) => onEdit({ ...d, length });
  return (
    <>
      <Row label="Method" title="How the filter is designed for its band">
        <Seg<OptimalMethod> label="Design method" value={d.method} disabled={off} onChange={(m) => onEdit(setOptimalMethod(d, m))} options={(Object.keys(OPTIMAL_LABEL) as OptimalMethod[]).map((m) => [m, OPTIMAL_LABEL[m], OPTIMAL_TIPS[m]])} />
      </Row>
      <Row label="Length" title="How long the kernel is: longer is steeper, costs more CPU and (linear phase) more delay. An even length is designed one tap shorter">
        <Seg<OptimalLengthRule>
          label="Length rule"
          value={l.rule === "fixed" || l.rule === "per_input" || l.rule === "auto" ? l.rule : null}
          disabled={off}
          onChange={(rule) => onEdit(setOptimalLengthRule(d, rule))}
          options={[
            ["fixed", "Taps", `A number of taps on the grid (output rate at an integer ratio), up to ${fmtInt(max)}`],
            ["per_input", "Per input sample", "Taps per input sample (× the ratio on the grid): the filter lasts the same time at every ratio"],
            ["auto", "Automatic", "The engine finds the shortest filter whose passband error and images stay under a level between the band edges"],
          ]}
        />
        {l.rule === "fixed" && (
          <NumField className="ups-num" label="Taps" value={l.taps} disabled={off} format={(v) => fmtInt(v)} parse={parseTaps} title={`Kernel taps on the grid, 3 to ${fmtInt(max)} (${OPTIMAL_LABEL[d.method]})`} onCommit={(v) => put({ ...l, taps: Math.round(clamp(v, 3, max)) })} />
        )}
        {l.rule === "per_input" && typeof l.taps === "number" && (
          <NumField className="ups-num" label="Taps" unit="per input" value={l.taps} disabled={off} format={(v) => fmtInt(v)} title={`Taps per input sample (the kernel is this times the ratio, at most ${fmtInt(max)} on the grid)`} onCommit={(v) => put({ ...l, taps: Math.round(clamp(v, 1, 65535)) })} />
        )}
        {l.rule === "auto" && (
          <>
            <Seg<"match" | "db">
              label="Accuracy target"
              value={l.budget === "match_output" ? "match" : "db"}
              disabled={off}
              onChange={(m) => put({ ...l, budget: m === "match" ? "match_output" : { db: Math.min(120, maxDb) } })}
              options={[
                ["match", "Match output", `Aim at the output's own resolution (about 141 dB for 24-bit with dither), at most ${maxDb} dB: as deep as ${OPTIMAL_LABEL[d.method].toLowerCase()} goes`],
                ["db", "Set level", `How far below full scale the passband error and the images must stay (55 to ${maxDb} dB)`],
              ]}
            />
            {l.budget !== "match_output" && (
              <NumField className="ups-num" label="Level" unit="dB" value={l.budget.db} disabled={off} format={(v) => v.toFixed(0)} title={`Passband error and image level, dB below full scale (55 to ${maxDb})`} onCommit={(v) => put({ ...l, budget: { db: Math.round(clamp(v, 55, maxDb)) } })} />
            )}
          </>
        )}
      </Row>
      <FieldErrors errors={groups.length} />
      <RowPair>
        <Row label="Band edges" title="Fractions of the Nyquist (1.0 = 22.05 kHz at 44.1 kHz); the transition between them is not constrained">
          <NumField className="ups-num" label="Pass to" unit="× Nyq" value={d.passband_end} disabled={off} format={(v) => v.toFixed(3)} title="End of the passband (0.5 to 1)" onCommit={(v) => onEdit({ ...d, passband_end: clamp(v, 0.5, 1) })} />
          <NumField className="ups-num" label="Stop from" unit="× Nyq" value={d.stopband_start} disabled={off} format={(v) => v.toFixed(3)} title="Start of the stopband (above the passband end, up to 1.5). 1.0 puts it at the Nyquist (no imaging)" onCommit={(v) => onEdit({ ...d, stopband_start: clamp(v, 0.5, 1.5) })} />
        </Row>
        <PhaseRow design={d} onEdit={onEdit} off={off} />
      </RowPair>
      <FieldErrors errors={groups.cutoff} />
      <FieldErrors errors={groups.phase} />
    </>
  );
}
