// A design that does not build at some of the rates it plays: applied where
// it builds, or refused when it builds nowhere, with one-click fixes.

import { fallbackNote } from "../../../lib/upsampling/filterDesign";
import { fmtRate } from "../../../lib/format";
import type { CheckState } from "./check";
import type { Edit } from "./types";

/**
 * A design that does not build at some of the rates it plays: applied
 * where it builds (the others play Recommended), or refused when it builds
 * nowhere. The plain words, one-click fixes, and the engine's own words per
 * rate behind "Details".
 */
export function DesignAdvice({ check, onEdit, off }: { check: CheckState; onEdit: Edit; off: boolean }) {
  const advice = check.pending ? null : check.check?.advice;
  if (!advice || off) return null;
  const note = fallbackNote(check.check);
  return (
    <div className={"notice ups-advice" + (advice.applied ? "" : " warn")} role="status">
      {note && <strong className="ups-advice-head">{note}</strong>}
      {/* Refused: the message is the marked field's error already. */}
      {advice.applied && <span>{advice.message}</span>}
      {advice.fixes.length > 0 && (
        <span className="ups-advice-fixes">
          {advice.fixes.map((f) => (
            <button key={f.label} type="button" className="btn small" title="Make this change: the design then builds at every rate it plays" onClick={() => onEdit(f.design, `${f.label}: done`)}>
              {f.label}
            </button>
          ))}
        </span>
      )}
      {advice.details.length > 0 && (
        <details className="ups-advice-details">
          <summary>Details</summary>
          <ul>
            {advice.details.map((d) => (
              <li key={`${d.source_rate}-${d.ratio.up}-${d.ratio.down}`}>
                <span className="ups-advice-at">
                  {fmtRate(d.source_rate)} {d.ratio.down === 1 ? `×${d.ratio.up}` : `${d.ratio.up}/${d.ratio.down}`}
                </span>{" "}
                {d.message}
              </li>
            ))}
          </ul>
        </details>
      )}
    </div>
  );
}
