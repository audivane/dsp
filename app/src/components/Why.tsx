// A control that is unavailable for a reason. A native `disabled` button
// leaves the tab order and screen readers never get its title, so these
// stay focusable, are marked `aria-disabled`, point `aria-describedby` at
// the reason and show it while focused (`.why-tip` in styles/base.css). Callers
// ignore the click themselves.

export interface WhyAttrs {
  "aria-disabled"?: true;
  "aria-describedby"?: string;
}

export function whyFor(id: string, off: boolean, reason: string | null | undefined): { attrs: WhyAttrs; tip: React.ReactNode } {
  if (!off) return { attrs: {}, tip: null };
  if (!reason) return { attrs: { "aria-disabled": true }, tip: null };
  return {
    attrs: { "aria-disabled": true, "aria-describedby": id },
    tip: (
      <span id={id} className="why-tip">
        {reason}
      </span>
    ),
  };
}

/**
 * The same bubble, shown on demand (a tapped `Hint`) instead of on keyboard
 * focus. `style` places it; it stays in the page's flow otherwise.
 */
export function TipBubble({ id, open, style, children }: { id: string; open: boolean; style?: React.CSSProperties; children: React.ReactNode }) {
  return (
    <span id={id} role="tooltip" className={open ? "why-tip open" : "why-tip"} style={open ? style : undefined}>
      {children}
    </span>
  );
}
