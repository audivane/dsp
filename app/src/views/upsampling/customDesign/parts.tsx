// The design editor's small layout pieces: a labelled row, two rows on one
// line when they fit, and a group's field errors.

import { useEffect, useLayoutEffect, useRef, useState } from "react";
import type { FieldError } from "../../../api/types";
import { fieldLabel } from "../../../lib/upsampling/filterDesign";
import { useLayoutClass } from "../../../lib/layoutClass";
import { Hint } from "../../../components/Hint";

export function Row({ label, title, children }: { label: string; title?: string; children: React.ReactNode }) {
  return (
    <div className="row">
      {title ? (
        <Hint className="k" text={title}>
          {label}
        </Hint>
      ) : (
        <span className="k">{label}</span>
      )}
      <div className="row-ctl">{children}</div>
    </div>
  );
}

/**
 * Two short rows on one line when both fit at their natural width, stacked
 * (each with the usual label column) otherwise. Measured, since the rows'
 * widths change with what they show.
 */
export function RowPair({ children }: { children: React.ReactNode }) {
  const ref = useRef<HTMLDivElement>(null);
  const [fits, setPaired] = useState(false);
  // Compact puts each label above its control: the rows stack.
  const compact = useLayoutClass() === "compact";
  const paired = fits && !compact;
  const measure = useRef(() => {});
  measure.current = () => {
    const el = ref.current;
    if (!el) return;
    el.classList.add("measure");
    const rows = Array.from(el.children) as HTMLElement[];
    const gap = parseFloat(getComputedStyle(el).columnGap) || 0;
    const need = rows.reduce((sum, r) => sum + r.getBoundingClientRect().width, 0) + gap * Math.max(0, rows.length - 1);
    const fits = rows.length > 1 && need <= el.clientWidth + 0.5;
    el.classList.remove("measure");
    setPaired(fits);
  };
  useLayoutEffect(() => measure.current());
  useEffect(() => {
    const el = ref.current;
    if (!el || typeof ResizeObserver === "undefined") return;
    let last = el.clientWidth;
    const ro = new ResizeObserver(() => {
      if (el.clientWidth === last) return;
      last = el.clientWidth;
      measure.current();
    });
    ro.observe(el);
    return () => ro.disconnect();
  }, []);
  return (
    <div ref={ref} className={"row-pair" + (paired ? " paired" : "")}>
      {children}
    </div>
  );
}

/** The errors of one group, under its control. */
export function FieldErrors({ errors, labelled }: { errors: readonly FieldError[] | undefined; labelled?: boolean }) {
  if (!errors || errors.length === 0) return null;
  return (
    <div className="ups-field-err" role="alert">
      {errors.map((e) => (
        <span key={e.path + e.message}>
          {labelled ? `${fieldLabel(e.path)}: ` : ""}
          {e.message}
        </span>
      ))}
    </div>
  );
}
