// The kernel length: taps, taps per input sample, a constant-time span or
// the accuracy target of an automatic length.

import type { Length } from "../../../api/types";
import { NumField } from "../../../components/NumField";
import { Seg } from "../../../components/Seg";
import { clamp, fmtInt, fmtTaps } from "../../../lib/format";
import { engineLimits } from "../../../lib/engineLimits";
import { isStepped, parseTaps, steppedAt, steppedText, tapPresets, type SincDesign } from "../../../lib/upsampling/filterDesign";
import { useApp } from "../../../store/store";
import type { Edit } from "./types";

const SPAN_CHOICES = Array.from({ length: 11 }, (_, i) => 2 ** (12 + i));

export function LengthParams({ design: d, onEdit, off, readoutRate }: { design: SincDesign; onEdit: Edit; off: boolean; readoutRate: number }) {
  const maxTaps = engineLimits(useApp((s) => s.status?.limits)).max_kernel_taps;
  const l = d.length;
  const put = (length: Length) => onEdit({ ...d, length });
  switch (l.rule) {
    case "fixed":
      return (
        <>
          <NumField
            className="ups-num"
            label="Taps"
            value={l.taps}
            disabled={off}
            format={(v) => fmtInt(v)}
            parse={parseTaps}
            title={`Kernel taps at the output rate (on the intermediate grid at a fractional ratio), 1 to ${fmtInt(maxTaps)}. Type a number, a power of two (2^20) or a size: 64k = 65,536 and 1M = 1,048,576 taps (k = 1024, M = 1024 × 1024). Longer: steeper, more CPU, more delay (linear phase)`}
            onCommit={(v) => put({ ...l, taps: Math.round(clamp(v, 1, maxTaps)) })}
          />
          <select
            className="plain ups-taps-menu"
            aria-label="Common tap counts"
            title="Pick a common power-of-two length"
            disabled={off}
            value=""
            onChange={(e) => e.target.value && put({ ...l, taps: Number(e.target.value) })}
          >
            <option value="">Common…</option>
            {tapPresets(maxTaps).map((n) => (
              <option key={n} value={String(n)}>
                {fmtTaps(n)} ({fmtInt(n)})
              </option>
            ))}
          </select>
        </>
      );
    case "per_input":
      return isStepped(l.taps) ? (
        <>
          <span className="hint">{steppedText(l.taps, (t) => fmtInt(t))} per input sample</span>
          <button type="button" className="btn small" disabled={off} title="Use one length at every source rate (the one for the rate shown)" onClick={() => put({ ...l, taps: steppedAt(l.taps, readoutRate) })}>
            Use one value
          </button>
        </>
      ) : (
        <NumField
          className="ups-num"
          label="Taps"
          unit="per input"
          value={l.taps}
          disabled={off}
          format={(v) => fmtInt(v)}
          title="Taps per input sample, 1 to 65,535 (the kernel is this times the ratio). Longer: steeper, more CPU, more delay (linear phase)"
          onCommit={(v) => put({ ...l, taps: Math.round(clamp(v, 1, 65535)) })}
        />
      );
    case "output_span":
      return (
        <select
          className="plain"
          aria-label="Constant-time span"
          title="Ladder: the engine's power-of-two length for each output rate, about 1.5 s. Or one span of output taps at every rate"
          disabled={off}
          value={l.taps === "ladder" ? "ladder" : String(l.taps)}
          onChange={(e) => put({ ...l, taps: e.target.value === "ladder" ? "ladder" : Number(e.target.value) })}
        >
          <option value="ladder">Ladder (by output rate)</option>
          {SPAN_CHOICES.map((n) => (
            <option key={n} value={String(n)}>
              {fmtInt(n)} output taps
            </option>
          ))}
        </select>
      );
    case "auto":
      return (
        <>
          <Seg<"match" | "db">
            label="Accuracy target"
            value={l.budget === "match_output" ? "match" : "db"}
            disabled={off}
            onChange={(m) => put({ ...l, budget: m === "match" ? "match_output" : { db: 140 } })}
            options={[
              ["match", "Match output", "Aim at the output's own resolution: the bit depth and dither set on the Output page (about 141 dB for 24-bit with dither)"],
              ["db", "Set level", "Aim at a level you set: how far below full scale the passband error and the images must stay (55 to 200 dB)"],
            ]}
          />
          {l.budget !== "match_output" && (
            <NumField
              className="ups-num"
              label="Level"
              unit="dB"
              value={l.budget.db}
              disabled={off}
              format={(v) => v.toFixed(0)}
              title="Passband error and image level, in dB below full scale (55 to 200). Higher: a longer filter"
              onCommit={(v) => put({ ...l, budget: { db: Math.round(clamp(v, 55, 200)) } })}
            />
          )}
        </>
      );
    case "band":
      return <span className="hint">Set by the band edges below</span>;
  }
}
