import { useId } from "react";
import { type PresetPreview, SHORT_PART, followerLines, partLabel } from "../lib/presetPreview";

type Props = {
  /** The name picked in the list. */
  name: string;
  /** The preview as shown when picked (or last refreshed). */
  preview: PresetPreview;
  /** The preset has left the list (deleted or renamed elsewhere). */
  missing: boolean;
  /** The live preview differs from the one shown: refresh before applying. */
  stale: boolean;
  onApply: () => void;
  onCancel: () => void;
  onRefresh: () => void;
};

/**
 * The confirmation pane of the global preset menu: what loading `name` will
 * replace and which page selections it clears, before anything is written.
 */
export function PresetPreviewPane({ name, preview, missing, stale, onApply, onCancel, onRefresh }: Props) {
  const id = useId();
  const clears = preview.parts.filter((p) => p.clears !== null);
  return (
    <div className="preset-preview" role="group" aria-labelledby={id} tabIndex={-1} data-autofocus>
      <div className="label">Load preset</div>
      <div className="pv-name" id={id}>
        {name}
      </div>
      {missing ? (
        <p className="pv-warn" role="status">
          This preset is no longer in the list. Nothing was changed.
        </p>
      ) : (
        <>
          <p className="pv-target">Into chain A on the main output.</p>
          <div className="pv-head">{preview.legacy ? "Replaces every part" : `Replaces ${preview.parts.length === 1 ? "1 part" : `${preview.parts.length} parts`}`}</div>
          <ul className="pv-parts">
            {preview.parts.map((p) => (
              <li key={p.part}>
                <span className="pv-part">{partLabel(p.part)}</span>
                {p.clears !== null && (
                  <span className="pv-clears">
                    Clears page selection “{p.clears}”
                    {p.modified && (
                      <>
                        {" "}
                        <span className="dirty" aria-hidden="true" />
                        <span className="pv-lost">unsaved changes replaced</span>
                      </>
                    )}
                  </span>
                )}
              </li>
            ))}
          </ul>
          {clears.length > 0 && <p className="note">Page selections clear even where the settings already match.</p>}
          {preview.globalAtRisk !== null && <p className="pv-warn">“{preview.globalAtRisk}” has unsaved changes. This may replace some of them.</p>}
          {preview.followers && followerLines(preview.followers).map((line) => (
            <p key={line} className="note pv-followers">
              {line}
            </p>
          ))}
          <p className="note">
            {preview.kept.length > 0 && <>Stays as it is: {preview.kept.map((x) => SHORT_PART[x]).join(", ")}. </>}
            Room calibration, device and routing stay.
          </p>
          {stale && (
            <p className="pv-warn" role="status">
              The preset or the page selections changed while this was open. Refresh to see what Apply would do now.
            </p>
          )}
        </>
      )}
      <div className="row pv-actions">
        {stale ? (
          <button type="button" className="btn primary small" onClick={onRefresh}>
            Refresh
          </button>
        ) : (
          <button type="button" className="btn primary small" disabled={missing} aria-label={`Apply “${name}”`} onClick={onApply}>
            Apply
          </button>
        )}
        <button type="button" className="btn small" onClick={onCancel}>
          Cancel
        </button>
      </div>
    </div>
  );
}
