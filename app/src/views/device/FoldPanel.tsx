// A Device panel that folds in the compact layout: its heading becomes a
// toggle and the panel starts closed. In the medium and wide layouts it is
// the plain panel it always was (heading, then the rows).

import { useId, useState, type ReactNode } from "react";
import { Chevron } from "../../components/Icons";
import { useLayoutClass } from "../../lib/layoutClass";

export function FoldPanel({ titleId, title, className, open: forceOpen = false, children }: { titleId: string; title: string; className?: string; open?: boolean; children: ReactNode }) {
  const compact = useLayoutClass() === "compact";
  const [open, setOpen] = useState(false);
  const bodyId = useId();
  const cls = "panel" + (className ? ` ${className}` : "");
  if (!compact) {
    return (
      <div className={cls} aria-labelledby={titleId}>
        <h2 id={titleId}>{title}</h2>
        {children}
      </div>
    );
  }
  const shown = open || forceOpen;
  return (
    <div className={cls + " dev-fold"} aria-labelledby={titleId}>
      <h2 id={titleId}>
        <button type="button" className="dev-fold-toggle" aria-expanded={shown} aria-controls={bodyId} onClick={() => setOpen(!shown)}>
          <Chevron className={"chev" + (shown ? " open" : "")} />
          <span>{title}</span>
        </button>
      </h2>
      {shown && (
        <div id={bodyId} className="dev-fold-body">
          {children}
        </div>
      )}
    </div>
  );
}
