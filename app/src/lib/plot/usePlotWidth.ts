import { useEffect, useRef, useState, type RefObject } from "react";

/** Width of a plot's container, followed as it resizes. */
export function usePlotWidth(minWidth: number, initialWidth = 480): [RefObject<HTMLDivElement | null>, number] {
  const wrap = useRef<HTMLDivElement>(null);
  const [width, setWidth] = useState(initialWidth);
  useEffect(() => {
    const el = wrap.current;
    if (!el) return;
    const observer = new ResizeObserver(() => setWidth(Math.max(minWidth, Math.round(el.getBoundingClientRect().width))));
    observer.observe(el);
    return () => observer.disconnect();
  }, [minWidth]);
  return [wrap, width];
}
