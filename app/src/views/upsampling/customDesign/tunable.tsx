// The tunable cascade editor: one ×2 stage per doubling, input side first.
// Row edits stay a draft (checked and previewed, not played) until Apply;
// Revert drops the draft. The row count follows the target's ratio at the
// previewed rate: a new ratio drops or adds rows at the output end, with a
// note. The engine's refusals show at the row and field they name.

import { useEffect, useId, useRef, useState } from "react";
import type { CascadeStage, FieldError, TunablePhase, TunableStage, TunableStageReport } from "../../../api/types";
import { ChevronDown } from "../../../components/Icons";
import { NumField } from "../../../components/NumField";
import { Seg } from "../../../components/Seg";
import { whyFor } from "../../../components/Why";
import { fmtInt, fmtRate } from "../../../lib/format";
import { CASCADE_LABEL } from "../../../lib/upsampling/filterDesign";
import {
  FIXED_RECIPES,
  KAISER_MAX_TAPS,
  ROW_TYPE_LABEL,
  draftDiffers,
  fixedRows,
  kaiserRows,
  kaiserTaps,
  moveRow,
  passEdge,
  recipePreset,
  refusalsByRow,
  resizeRows,
  rowPhase,
  setRow,
  setRowType,
  stageCountFor,
  stageInputRate,
  stageName,
  withRows,
  type PlainRefusal,
  type RowType,
  type TunableDesign,
} from "../../../lib/upsampling/tunableCascade";
import { resolveRateRatio } from "../../../lib/upsampling/upsamplerRate";
import { store, useApp } from "../../../store/store";
import type { CustomProps } from "./types";
import { Hint } from "../../../components/Hint";

const TYPE_TIPS: Record<RowType, string> = {
  fixed: "A fixed ×2 stage of a cascade preset, unchanged",
  kaiser: "A Kaiser windowed-sinc FIR you tune: passband end, depth and phase (at most 1,023 taps)",
  elliptic: "A recursive elliptic stage: the steepest for its order, rippled passband, minimum phase",
  inverse_chebyshev: "A recursive inverse-Chebyshev stage: flat passband, rippled stopband, minimum phase",
};

const RECIPE_TIPS: Record<CascadeStage, string> = {
  fir: "The 255-tap linear-phase FIR stage",
  fir_minimum: "The same FIR in minimum phase",
  fir_asymmetric: "The asymmetric FIR stage: between linear and minimum phase",
  frequency_sampled: "The 512-tap frequency-sampled FIR stage",
  elliptic: "The fixed recursive elliptic stage",
  inverse_chebyshev: "The fixed recursive inverse-Chebyshev stage",
};

const IIR_PHASE = "IIR phase is fixed: elliptic and inverse Chebyshev rows are minimum phase.";

/** A pass end as typed: 0.9, or a percentage (90 %). */
const fraction = (v: number) => (v > 1.5 ? v / 100 : v);

export function TunableControls(props: CustomProps & { design: TunableDesign }) {
  const { design: d, off, target, readoutRate, check } = props;
  const st = store();
  const rows = d.stages;
  const ratio = resolveRateRatio(target, readoutRate);
  const n = stageCountFor(ratio);
  // Rows dropped at the output end, restored first when the ratio grows again.
  const spare = useRef<TunableStage[]>([]);
  const [note, setNote] = useState<string | null>(null);
  const draft = useApp((s) => s.upsDraft);
  const dirty = draft !== null && draftDiffers(d, props.applied ?? null);
  const draftEdit = (stages: TunableStage[]) => st.setDesignDraft(withRows(d, stages));

  // The row count follows the target's ratio at the previewed rate.
  useEffect(() => {
    if (n === null || n === rows.length || off) return;
    const r = resizeRows(rows, n, spare.current);
    spare.current = r.spare;
    setNote(r.note && `At ${fmtRate(readoutRate)}, ${r.note.charAt(0).toLowerCase()}${r.note.slice(1)} Apply to play it.`);
    st.setDesignDraft(withRows(d, r.rows));
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [n, rows.length, off]);

  // A note about a resize goes once the list is applied or reverted.
  useEffect(() => {
    if (!dirty) setNote(null);
  }, [dirty]);

  const refusals = refusalsByRow(tunableErrors(props.errors, props.previewError), rows);
  const pins = (check.check?.notes ?? []).filter((x) => !x.plays && /stage/i.test(x.path + x.message));
  const pending = check.pending;
  // The engine's report of the designed list at the previewed rate (its
  // gates designed it for the check), once the check is for these rows.
  const report = pending ? null : (check.check?.plans.find((p) => p.source_rate === readoutRate)?.plan.tunable ?? null);
  const checkErrors = !pending && (check.check?.errors.length ?? 0) > 0;
  const applyBlock = n === null ? `The target gives ${ratio.down === 1 ? `×${ratio.up}` : `${ratio.up}/${ratio.down}`} at ${fmtRate(readoutRate)}: a tunable cascade runs at ×2 to ×64 only.` : pending ? "Checking the draft…" : checkErrors ? "Fix the marked rows first." : null;
  const id = useId();
  const applyWhy = whyFor(`${id}-apply`, dirty && applyBlock !== null, applyBlock);
  const revert = () => {
    spare.current = [];
    setNote(null);
    st.discardUpsDraft();
  };

  return (
    <div className="tc">
      <div className="tc-head">
        <span className="tc-ratio" title="One ×2 stage per doubling, input side first: the target's ratio at the previewed rate fixes the count">
          {n === null ? `${ratio.down === 1 ? `×${ratio.up}` : `${ratio.up}/${ratio.down}`} at ${fmtRate(readoutRate)}: not a tunable ratio` : `×${2 ** n} at ${fmtRate(readoutRate)} / ${n} stage${n === 1 ? "" : "s"}, input side first`}
        </span>
        <span className="tc-starts">
          <button type="button" className="btn small" disabled={off || n === null} title="Replace the rows with linear-phase Kaiser rows: the input stage keeps 0.9 of its band, later stages take the widest transition" onClick={() => n !== null && draftEdit(kaiserRows(n))}>
            Kaiser rows
          </button>
          <select
            className="plain ups-from-preset"
            aria-label="Expand a cascade preset into rows"
            title="Fill every row with one cascade preset's fixed stage: the preset itself, bit for bit, until you change a row"
            disabled={off || n === null}
            value=""
            onChange={(e) => {
              const stage = e.target.value as CascadeStage;
              if (!stage || n === null) return;
              st.setDesignDraft({ based_on: recipePreset(stage), kind: "tunable_cascade", stages: fixedRows(stage, n) });
            }}
          >
            <option value="">Expand a preset…</option>
            {FIXED_RECIPES.map(([stage]) => (
              <option key={stage} value={stage}>
                Cascade {CASCADE_LABEL[stage]}
              </option>
            ))}
          </select>
        </span>
      </div>
      {note && (
        <div className="notice tc-note" role="status">
          <span>{note}</span>
        </div>
      )}
      <RefusalList items={refusals.list} />
      <ol className="tc-rows" aria-label="Stages, input side first">
        {rows.map((row, i) => (
          <StageRow
            key={i}
            i={i}
            count={rows.length}
            row={row}
            rate={stageInputRate(readoutRate, i)}
            off={off}
            refusals={refusals.rows.get(i) ?? []}
            engine={report?.stages[i] ?? null}
            onRow={(r) => draftEdit(setRow(rows, i, r))}
            onType={(t) => draftEdit(setRowType(rows, i, t))}
            onMove={(to) => draftEdit(moveRow(rows, i, to))}
          />
        ))}
      </ol>
      {pins.length > 0 && (
        <div className="tc-notes" role="status">
          {pins.map((p) => (
            <span key={p.source_rate + p.message} className="hint" title={p.message}>
              {pinNote(p.message, p.source_rate)}
            </span>
          ))}
        </div>
      )}
      <div className={"tc-bar" + (dirty ? " is-draft" : "")} role="status" aria-live="polite">
        <span>{dirty ? "Draft: what plays stays until you apply it." : "This list plays as shown."}</span>
        <span className="tc-bar-btns">
          <span className="why-wrap">
            <button
              type="button"
              className="btn small primary"
              disabled={off || !dirty}
              {...applyWhy.attrs}
              title={applyBlock ?? "Send the rows to the engine: it designs and checks them, then plays them. If it refuses, what plays now keeps playing"}
              onClick={() => !applyBlock && void st.editCustomDesign(d, "Tunable cascade applied")}
            >
              Apply
            </button>
            {applyWhy.tip}
          </span>
          <button type="button" className="btn small" disabled={off || draft === null} title="Drop the draft and go back to what plays now" onClick={revert}>
            Revert
          </button>
        </span>
      </div>
    </div>
  );
}

/**
 * The errors that belong to the list: the check's and the engine's
 * refusal (in `errors`), and a preview's refusal of the draft.
 */
function tunableErrors(errors: readonly FieldError[], previewError: string | null | undefined): FieldError[] {
  const out = [...errors];
  if (previewError) {
    const m = /^(?:chain\.)?(?:upsampler\.)?(design(?:\.[a-z_]+(?:\[\d+\])?)*): (.*)$/is.exec(previewError.trim());
    if (m) out.push({ path: m[1].charAt(0).toLowerCase() + m[1].slice(1), message: m[2].replace(/\.$/, "") });
  }
  return out.filter((e) => /^design(\.stages|\.rates)?(\[|$)/.test(e.path) || /^design$/.test(e.path));
}

/** "At 44.1 kHz, stage 3's pinned passband end ..." shortened. */
function pinNote(message: string, rate: number): string {
  const m = /stage (\d+)'s pinned passband end comes to ([\d.]+) of its input Nyquist.*it ends at ([\d.]+)/.exec(message);
  if (!m) return message;
  return `At ${fmtRate(rate)}, stage ${m[1]}'s pin comes to ${Number(m[2]).toFixed(3)} of its Nyquist, outside 0.02 to 0.98: it ends at ${Number(m[3]).toFixed(3)} there.`;
}

function RefusalList({ items }: { items: readonly PlainRefusal[] }) {
  if (items.length === 0) return null;
  return (
    <div className="tc-err" role="alert">
      {items.map((r) => (
        <span key={r.text + (r.detail ?? "")} title={r.detail}>
          {r.text}
        </span>
      ))}
    </div>
  );
}

interface RowProps {
  i: number;
  count: number;
  row: TunableStage;
  /** The stage's input rate at the previewed source rate. */
  rate: number;
  off: boolean;
  refusals: readonly PlainRefusal[];
  /** The engine's report of this stage as it designed it, when the check has one. */
  engine: TunableStageReport | null;
  onRow: (r: TunableStage) => void;
  onType: (t: RowType) => void;
  onMove: (to: number) => void;
}

function StageRow({ i, count, row, rate, off, refusals, engine, onRow, onType, onMove }: RowProps) {
  const bad = (field: string) => refusals.some((r) => r.field === field);
  const name = stageName(i);
  return (
    <li className={"tc-row" + (refusals.length > 0 ? " refused" : "")} aria-label={name}>
      <div className="tc-row-head">
        <span className="tc-stage">{name}</span>
        <span className="tc-rates" title={`This stage runs from ${fmtRate(rate)} to ${fmtRate(2 * rate)} at the previewed source rate`}>
          {fmtRate(rate)} → {fmtRate(2 * rate)}
        </span>
        <select className="plain tc-type" aria-label={`${name} type`} disabled={off} value={row.type} title={TYPE_TIPS[row.type]} onChange={(e) => onType(e.target.value as RowType)}>
          {(Object.keys(ROW_TYPE_LABEL) as RowType[]).map((t) => (
            <option key={t} value={t} title={TYPE_TIPS[t]}>
              {ROW_TYPE_LABEL[t]}
            </option>
          ))}
        </select>
        <span className="tc-move">
          <button type="button" className="icon-btn up" aria-label={`Move ${name.toLowerCase()} toward the input`} title="Move toward the input" disabled={off || i === 0} onClick={() => onMove(i - 1)}>
            <ChevronDown />
          </button>
          <button type="button" className="icon-btn" aria-label={`Move ${name.toLowerCase()} toward the output`} title="Move toward the output" disabled={off || i === count - 1} onClick={() => onMove(i + 1)}>
            <ChevronDown />
          </button>
        </span>
      </div>
      <div className="tc-fields">
        {row.type === "fixed" ? (
          <>
            <select className="plain" aria-label={`${name} recipe`} disabled={off} value={row.stage} title={RECIPE_TIPS[row.stage]} onChange={(e) => onRow({ type: "fixed", stage: e.target.value as CascadeStage })}>
              {FIXED_RECIPES.map(([s]) => (
                <option key={s} value={s}>
                  {CASCADE_LABEL[s]}
                </option>
              ))}
            </select>
            <span className="hint">{rowPhase(row)} phase, passband to 0.8 of its Nyquist</span>
          </>
        ) : (
          <AdjustableFields row={row} name={name} rate={rate} off={off} bad={bad} engine={engine} onRow={onRow} />
        )}
      </div>
      {refusals.length > 0 && (
        <div className="tc-err" role="alert">
          {refusals.map((r) => (
            <span key={r.text + (r.detail ?? "")} title={r.detail}>
              {r.text}
              {r.detail && <span className="tc-err-detail"> {r.detail}</span>}
            </span>
          ))}
        </div>
      )}
    </li>
  );
}

function AdjustableFields({ row, name, rate, off, bad, engine, onRow }: { row: Exclude<TunableStage, { type: "fixed" }>; name: string; rate: number; off: boolean; bad: (f: string) => boolean; engine: TunableStageReport | null; onRow: (r: TunableStage) => void }) {
  const nyq = rate / 2;
  const { edge, misfit } = passEdge(row, rate);
  const cls = (f: string) => "ups-num ups-num-short" + (bad(f) ? " invalid" : "");
  const pinned = row.passband_end_hz != null;
  // The engine's designed length, else an estimate until the check has it.
  const designed = engine?.taps ?? null;
  const taps = row.type === "kaiser" ? (designed ?? kaiserTaps(edge, row.stop_db)) : 0;
  return (
    <>
      {row.type === "kaiser" ? (
        <Seg<TunablePhase>
          label={`${name} phase`}
          value={row.phase}
          disabled={off}
          onChange={(phase) => onRow({ ...row, phase })}
          options={[
            ["linear", "Linear", "Symmetric: no phase shift, rings before and after"],
            ["minimum", "Minimum", "No pre-ringing, least delay"],
          ]}
        />
      ) : (
        <>
          <NumField className={cls("order")} label="Order" value={row.order} disabled={off} format={(v) => String(Math.round(v))} title="Filter order, 2 to 32: higher is steeper, more CPU and longer ringing" onCommit={(v) => onRow({ ...row, order: Math.round(v) })} />
          <Hint className="hint tc-phase" text={IIR_PHASE}>
            Minimum phase (fixed)
          </Hint>
        </>
      )}
      <NumField
        className={cls("passband_end")}
        label="Pass end"
        value={row.passband_end}
        disabled={off}
        format={(v) => v.toFixed(3)}
        parse={(t) => {
          const v = Number(t.replace(/[%\s]/g, "").replace(",", "."));
          return Number.isFinite(v) ? fraction(v) : null;
        }}
        title={`The passband end as a fraction of this stage's input Nyquist, 0.5 to 0.98 (${fmtInt(row.passband_end * nyq)} Hz here)${pinned ? "; the pin in Hz applies where it fits" : ""}`}
        onCommit={(v) => onRow({ ...row, passband_end: v })}
      />
      <label className="ups-check" title="Pin the passband end in Hz (1,000 to 750,000): it applies where it comes to 0.02 to 0.98 of this stage's Nyquist; elsewhere the fraction does">
        <input
          type="checkbox"
          checked={pinned}
          disabled={off}
          onChange={(e) => {
            if (e.target.checked) onRow({ ...row, passband_end_hz: Math.round(row.passband_end * nyq) });
            else {
              const { passband_end_hz: _h, ...rest } = row;
              onRow(rest as TunableStage);
            }
          }}
        />
        <span>Pin Hz</span>
      </label>
      {pinned && (
        <NumField className={cls("passband_end_hz")} label="Hz" value={row.passband_end_hz!} disabled={off} format={(v) => fmtInt(v)} title="The passband end in Hz, 1,000 to 750,000" onCommit={(v) => onRow({ ...row, passband_end_hz: Math.round(v) })} />
      )}
      {row.type !== "kaiser" && (
        <NumField
          className={cls("ripple_db")}
          label="Ripple"
          unit="dB"
          value={row.ripple_db}
          disabled={off}
          format={(v) => String(Number(v.toFixed(4)))}
          title={row.type === "elliptic" ? "Peak-to-peak passband ripple, 0.001 to 0.1 dB" : "Loss at the passband end, 0.001 to 0.1 dB"}
          onCommit={(v) => onRow({ ...row, ripple_db: v })}
        />
      )}
      <NumField className={cls("stop_db")} label="Depth" unit="dB" value={row.stop_db} disabled={off} format={(v) => String(Number(v.toFixed(1)))} title="Image attenuation from this stage's input Nyquist to its output Nyquist, 60 to 140 dB" onCommit={(v) => onRow({ ...row, stop_db: v })} />
      <span className="hint tc-edge" title={misfit !== null ? `The pin comes to ${misfit.toFixed(3)} of the Nyquist here, outside 0.02 to 0.98: the fraction applies` : undefined}>
        {misfit !== null ? "pin not applied here, " : ""}to {fmtInt(edge * nyq)} Hz
        {row.type === "kaiser" && <>, {designed === null ? "about " : ""}{taps > KAISER_MAX_TAPS ? `${fmtInt(taps)} taps (over ${fmtInt(KAISER_MAX_TAPS)})` : `${fmtInt(taps)} taps`}</>}
      </span>
    </>
  );
}
