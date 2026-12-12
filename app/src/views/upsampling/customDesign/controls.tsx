// The design rows: the filter type and the panel for it, with the cost
// table beside them, and the field errors that belong to no panel.

import { useRef } from "react";
import type { FieldError, Length } from "../../../api/types";
import { NumField } from "../../../components/NumField";
import { Seg } from "../../../components/Seg";
import { clamp, fmtInt } from "../../../lib/format";
import {
  groupErrors,
  isAdvancedGroup,
  setKind,
  CASCADE_LABEL,
  INTERP_LABEL,
  KIND_LABEL,
  type DesignKind,
  type ErrorGroup,
  type KindMemory,
  type LengthRule,
} from "../../../lib/upsampling/filterDesign";
import { DesignAdvice } from "./advice";
import { BlockRow } from "./blockFft";
import { StartFrom } from "./basis";
import { OptimalControls } from "./optimal";
import { FieldErrors, Row, RowPair } from "./parts";
import { PhaseRow } from "./phase";
import { PlanReadout } from "./plan";
import { SincControls } from "./sinc";
import type { CustomProps } from "./types";

export function CustomDesignControls(props: CustomProps) {
  const { design: d, onEdit, off, errors, advancedOpen } = props;
  const groups = groupErrors(errors);
  const memory = useRef<KindMemory>({});
  const lengths = useRef<Partial<Record<LengthRule, Length>>>({});
  if (d.kind === "windowed_sinc") lengths.current[d.length.rule] = d.length;
  const general: FieldError[] = [...(groups.general ?? []), ...(groups.kind ?? []), ...(groups.target ?? [])];
  if (!advancedOpen) for (const g of Object.keys(groups) as ErrorGroup[]) if (isAdvancedGroup(g)) general.push(...(groups[g] ?? []));
  const switchKind = (kind: DesignKind) => {
    memory.current[d.kind] = d;
    onEdit(setKind(d, kind, memory.current));
  };
  return (
    <>
      <StartFrom onEdit={onEdit} off={off} />
      <DesignAdvice check={props.check} onEdit={onEdit} off={off} />
      {/* The design rows, with the cost table beside them on a wide panel (below on a narrow one). */}
      <div className="ups-design">
        <div className="ups-design-grid">
          <div className="ups-design-rows">
            <Row label="Type" title="How the engine makes the filter: a kernel it designs (windowed sinc, Lanczos), or a runtime with fixed internal filters">
              <Seg<DesignKind>
                label="Filter type"
                value={d.kind}
                disabled={off}
                onChange={switchKind}
                options={[
                  ["windowed_sinc", KIND_LABEL.windowed_sinc, "A sinc kernel shaped by a window: you set the window, length, cutoff and phase"],
                  ["lanczos", KIND_LABEL.lanczos, "A sinc shaped by a wider sinc over a whole number of lobes: short and soft, set by the lobe count"],
                  ["optimal", KIND_LABEL.optimal, "A low-pass designed directly for its band, no window: equiripple (the smallest largest error) or least squares. For short filters"],
                  ["cascade", KIND_LABEL.cascade, "Fixed ×2 and ×3 stages in a row. Even integer ratios made of 2 and 3 only (×2, ×4, ×6, ×8…)"],
                  ["interpolator", KIND_LABEL.interpolator, "A short fixed interpolator: very light on CPU, soft top octave. Integer ratios only"],
                  ["block_fft", KIND_LABEL.block_fft, "Spectral zero-padding of overlapping blocks: a brick-wall response. Power-of-two ratios only"],
                ]}
              />
            </Row>
            {d.kind === "windowed_sinc" && <SincControls {...props} design={d} lengths={lengths.current} groups={groups} />}
            {d.kind === "optimal" && <OptimalControls design={d} onEdit={onEdit} off={off} groups={groups} />}
            {d.kind === "lanczos" && (
              <>
                <RowPair>
                  <Row label="Lobes" title="How many sinc lobes each side of the centre: more is steeper and longer">
                    <NumField
                      className="ups-num"
                      label="Lobes"
                      value={d.lobes}
                      disabled={off}
                      format={(v) => String(Math.round(v))}
                      title={`Sinc lobes each side (1 to 65,535): the kernel is ${fmtInt(2 * d.lobes + 1)} taps per input sample now. More lobes: steeper, more CPU and (linear phase) more delay`}
                      onCommit={(v) => onEdit({ ...d, lobes: Math.round(clamp(v, 1, 65535)) })}
                    />
                    <span className="hint">= {fmtInt(2 * d.lobes + 1)} taps per input sample</span>
                  </Row>
                  <PhaseRow design={d} onEdit={onEdit} off={off} />
                </RowPair>
                <FieldErrors errors={groups.length} />
                <FieldErrors errors={groups.phase} />
              </>
            )}
            {d.kind === "cascade" && (
              <Row label="Stage" title="The filter each ×2 or ×3 stage uses (fixed tables)">
                <Seg
                  label="Cascade stage"
                  value={d.stage}
                  disabled={off}
                  onChange={(stage) => onEdit({ ...d, stage })}
                  options={[
                    ["fir", CASCADE_LABEL.fir, "A 255-tap linear-phase FIR per stage"],
                    ["fir_minimum", CASCADE_LABEL.fir_minimum, "The same FIR in minimum phase: no pre-ringing, little delay"],
                    ["fir_asymmetric", CASCADE_LABEL.fir_asymmetric, "An asymmetric FIR: less pre-ringing than linear, less phase shift than minimum"],
                    ["frequency_sampled", CASCADE_LABEL.frequency_sampled, "A 512-tap frequency-sampled FIR per stage"],
                    ["elliptic", CASCADE_LABEL.elliptic, "A recursive elliptic stage: very light, steep, not linear phase"],
                    ["inverse_chebyshev", CASCADE_LABEL.inverse_chebyshev, "A recursive inverse-Chebyshev stage: flat passband, light, not linear phase"],
                  ]}
                />
              </Row>
            )}
            {d.kind === "interpolator" && (
              <Row label="Method">
                <Seg
                  label="Interpolator method"
                  value={d.method}
                  disabled={off}
                  onChange={(method) => onEdit({ ...d, method })}
                  options={[
                    ["nos", INTERP_LABEL.nos, "Zero-order sample hold with no reconstruction filter: half-sample delay, sinc roll-off and full imaging"],
                    ["cosine", INTERP_LABEL.cosine, "Cosine interpolation between samples: the lightest, rolls off the top octave"],
                    ["catmull_rom", INTERP_LABEL.catmull_rom, "A cubic Catmull-Rom spline: light, a little sharper than cosine"],
                    ["table_sinc", INTERP_LABEL.table_sinc, "A table-driven sinc: much sharper, 127 multiply-adds per output sample"],
                  ]}
                />
              </Row>
            )}
            {d.kind === "block_fft" && <BlockRow design={d} onEdit={onEdit} off={off} errors={groups.length} />}
          </div>
          <PlanReadout {...props} />
        </div>
      </div>
      <FieldErrors errors={general} labelled />
    </>
  );
}
