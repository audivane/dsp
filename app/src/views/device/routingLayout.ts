// Routing's "Playing now": a table, or one card per stream where the table
// would scroll sideways. Wide always keeps the table and compact always uses
// cards; medium keeps the table while the panel is at least as wide as the
// table needs, so it never scrolls inside its box. What it needs is learnt
// when it overflows (and starts from a guess), so a medium window switches
// once and does not flicker between the two.

import { useLayoutEffect, useRef, useState, type RefObject } from "react";
import { useLayoutClass, type LayoutClass } from "../../lib/layoutClass";

/** What the table needs before it has been measured, CSS px (five columns with a 110 px volume slider). */
const STREAM_TABLE_GUESS_PX = 660;

/** Cards or the table, for a layout class, the panel's content width and the width the table last needed. */
function streamCards(cls: LayoutClass, width: number | null, need: number): boolean {
  if (cls === "wide") return false;
  if (cls === "compact") return true;
  return width === null || width < need;
}

/** Whether "Playing now" shows cards, from the width of `box` (the panel). `wrap` is the table's sideways scroller. */
export function useStreamCards(box: RefObject<HTMLElement | null>, wrap: RefObject<HTMLElement | null>): boolean {
  const cls = useLayoutClass();
  const [width, setWidth] = useState<number | null>(null);
  const need = useRef(STREAM_TABLE_GUESS_PX);
  const [, remeasured] = useState(0);
  const cards = streamCards(cls, width, need.current);

  useLayoutEffect(() => {
    if (cls !== "medium") return;
    const el = box.current;
    if (!el) return;
    const read = () => {
      const cs = getComputedStyle(el);
      setWidth(el.clientWidth - parseFloat(cs.paddingLeft) - parseFloat(cs.paddingRight));
    };
    read();
    const ro = new ResizeObserver(read);
    ro.observe(el);
    return () => ro.disconnect();
  }, [cls, box]);

  // With the table showing: when it scrolls inside its box, it needs more
  // than the guess, so cards until the panel is that wide.
  useLayoutEffect(() => {
    if (cls !== "medium" || cards) return;
    const w = wrap.current;
    if (!w || w.scrollWidth <= w.clientWidth + 1) return;
    need.current = w.scrollWidth;
    remeasured((n) => n + 1);
  });
  return cards;
}
