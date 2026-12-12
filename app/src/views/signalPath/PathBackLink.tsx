// The way back to the Signal path from an editor it opened, shown while that
// editor stays open (any other view ends the visit). Hidden during a blind
// test: going back would end it.

import { useEffect } from "react";
import { store, useApp } from "../../store/store";
import { enterPath, noteView, showBack } from "../../lib/signalPath/navigation";

export function PathBackLink() {
  const view = useApp((s) => s.view);
  const back = useApp((s) => showBack(s));
  useEffect(() => noteView(view), [view]);
  if (!back) return null;
  return (
    <nav className="spv-back" aria-label="Back">
      <button type="button" className="link-btn" onClick={() => enterPath(store())}>
        ‹ Back to Signal path
      </button>
    </nav>
  );
}
