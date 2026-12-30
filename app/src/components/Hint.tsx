// A label whose explanation lives in a hover tooltip (`title`, shown with
// `cursor: help`). In the wide layout it renders just that: the element with
// its title. In the compact and medium layouts, where there may be no
// hover, it adds a small (i) after the label that opens the same text in
// the bubble from `Why.tsx` on a tap or keyboard focus; Escape, a tap
// elsewhere or moving focus away closes it.

import { useEffect, useId, useLayoutEffect, useRef, useState, type CSSProperties, type HTMLAttributes, type ReactNode } from "react";
import { useLayoutClass } from "../lib/layoutClass";
import { TipBubble } from "./Why";
import "../styles/touch.css";

type HintTag = "span" | "label" | "div" | "h2" | "h3" | "li" | "strong";

export interface HintProps extends Omit<HTMLAttributes<HTMLElement>, "title" | "children"> {
  /** The explanation: the hover title, and the tapped bubble's text. */
  text: string;
  /** The element the label is today (default `span`). */
  as?: HintTag;
  /** For a `label`. */
  htmlFor?: string;
  /** The (i) button's accessible name (default "More about this"). */
  name?: string;
  children: ReactNode;
}

export function Hint({ text, as = "span", name, children, ...rest }: HintProps) {
  const narrow = useLayoutClass() !== "wide";
  const Tag = as as "span";
  return (
    <Tag title={text} {...rest}>
      {children}
      {narrow && <HintButton text={text} name={name ?? "More about this"} />}
    </Tag>
  );
}

/** The gap between the (i) and its bubble, and the bubble and the window's edge, px. */
const GAP_PX = 6;
const EDGE_PX = 8;

/** Where the bubble goes for a button at `btn`: under it, or over it when it would run off the bottom, kept inside the window. */
function placeBubble(
  btn: { left: number; top: number; bottom: number; width: number },
  bubble: { width: number; height: number },
  view: { width: number; height: number },
): { left: number; top: number } {
  const centre = btn.left + btn.width / 2;
  const left = Math.max(EDGE_PX, Math.min(view.width - bubble.width - EDGE_PX, centre - bubble.width / 2));
  const below = btn.bottom + GAP_PX;
  const above = btn.top - GAP_PX - bubble.height;
  const top = below + bubble.height > view.height - EDGE_PX && above >= EDGE_PX ? above : below;
  return { left, top };
}

function HintButton({ text, name }: { text: string; name: string }) {
  const id = useId();
  const [open, setOpen] = useState(false);
  const [pos, setPos] = useState<CSSProperties>({ visibility: "hidden" });
  const btn = useRef<HTMLButtonElement>(null);
  // A press focuses the button before its click: the click, not the focus,
  // opens the bubble then, or the click would close it again.
  const pressing = useRef(false);

  useLayoutEffect(() => {
    if (!open) {
      setPos({ visibility: "hidden" });
      return;
    }
    const place = () => {
      const b = btn.current;
      const tip = document.getElementById(id);
      if (!b || !tip) return;
      const r = tip.getBoundingClientRect();
      const at = placeBubble(b.getBoundingClientRect(), r, { width: window.innerWidth, height: window.innerHeight });
      setPos({ left: at.left, top: at.top });
    };
    place();
    window.addEventListener("resize", place);
    window.addEventListener("scroll", place, true);
    return () => {
      window.removeEventListener("resize", place);
      window.removeEventListener("scroll", place, true);
    };
  }, [open, id]);

  useEffect(() => {
    if (!open) return;
    const onDown = (e: PointerEvent) => {
      if (btn.current && e.target instanceof Node && btn.current.contains(e.target)) return;
      setOpen(false);
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.preventDefault();
        setOpen(false);
      }
    };
    document.addEventListener("pointerdown", onDown, true);
    document.addEventListener("keydown", onKey, true);
    return () => {
      document.removeEventListener("pointerdown", onDown, true);
      document.removeEventListener("keydown", onKey, true);
    };
  }, [open]);

  return (
    <>
      <button
        ref={btn}
        type="button"
        className="hint-i"
        aria-label={name}
        aria-expanded={open}
        aria-describedby={open ? id : undefined}
        onPointerDown={() => {
          pressing.current = true;
        }}
        onFocus={() => {
          if (!pressing.current) setOpen(true);
          pressing.current = false;
        }}
        onBlur={() => setOpen(false)}
        onClick={(e) => {
          // The label may be a `<label>` or sit in a clickable row.
          e.preventDefault();
          e.stopPropagation();
          pressing.current = false;
          setOpen((o) => !o);
        }}
      >
        i
      </button>
      <TipBubble id={id} open={open} style={{ position: "fixed", ...pos }}>
        {text}
      </TipBubble>
    </>
  );
}
