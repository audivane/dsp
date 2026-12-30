// The app's width classes. One place decides them, from the viewport in CSS
// px (after the app's zoom), so the shell, the pages and non-React code
// agree:
//
//   compact  below 600 px wide, or a short landscape phone (under 480 px
//            tall and under 1000 px wide)
//   medium   600 to 900 px wide: a portrait desktop window, a tablet
//   wide     901 px and up: the desktop layout, which nothing here changes
//
// `App.tsx` puts `.app.compact` or `.app.medium` on the root; styles for the
// narrow layouts are scoped under those classes (or under the matching media
// queries below), never applied at wide.

import { useEffect, useState } from "react";

export type LayoutClass = "compact" | "medium" | "wide";

/** Widest viewport that is compact, in CSS px. */
export const COMPACT_MAX_PX = 599;
/** Widest viewport that is medium, in CSS px. Wide starts one above. */
export const MEDIUM_MAX_PX = 900;
/** A landscape phone: shorter than this and narrower than `SHORT_MAX_WIDTH_PX` is compact too. */
export const SHORT_MAX_HEIGHT_PX = 479;
export const SHORT_MAX_WIDTH_PX = 999;

export const COMPACT_QUERY =
  `(max-width: ${COMPACT_MAX_PX}.98px), ` +
  `(max-height: ${SHORT_MAX_HEIGHT_PX}.98px) and (max-width: ${SHORT_MAX_WIDTH_PX}.98px)`;
/** Compact or medium: everything below wide. */
export const NARROW_QUERY = `(max-width: ${MEDIUM_MAX_PX}.98px), ${COMPACT_QUERY}`;

/** The class right now. Wide where there is no window (tests, the server). */
export function layoutClassNow(): LayoutClass {
  if (typeof window === "undefined" || !window.matchMedia) return "wide";
  if (window.matchMedia(COMPACT_QUERY).matches) return "compact";
  if (window.matchMedia(NARROW_QUERY).matches) return "medium";
  return "wide";
}

/** The class, following the viewport. */
export function useLayoutClass(): LayoutClass {
  const [cls, setCls] = useState<LayoutClass>(layoutClassNow);
  useEffect(() => {
    if (!window.matchMedia) return;
    const queries = [window.matchMedia(COMPACT_QUERY), window.matchMedia(NARROW_QUERY)];
    const on = () => setCls(layoutClassNow());
    on();
    for (const q of queries) q.addEventListener("change", on);
    return () => {
      for (const q of queries) q.removeEventListener("change", on);
    };
  }, []);
  return cls;
}
