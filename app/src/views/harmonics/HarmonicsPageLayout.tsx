/** The page's graph slot and stored graph settings. */

import { useEffect, useRef, useState, type ReactNode } from "react";
import { ResizeHandle } from "../../components/ResizeHandle";
import { Seg } from "../../components/Seg";
import { HARM_PLOT_MAX_HEIGHT, type HarmUnit } from "../../lib/harmonics/harmonicsPlot";
import { usePersistentHeight } from "../../lib/plot/plotHeight";

export type GraphId = "live" | "history" | "spectrum" | "level" | "freq";
const GRAPHS: [GraphId, string, string][] = [
  ["live", "Live spectrum", "The music and the nonlinear residual"],
  ["history", "History", "The nonlinear residual over time"],
  ["spectrum", "Distortion spectrum", "An FFT of a test sine through the stage"],
  ["level", "Against level", "Each harmonic against the test sine's level"],
  ["freq", "Against frequency", "Harmonics or gain against the test sine's frequency"],
];
const graphName = (id: GraphId) => GRAPHS.find((g) => g[0] === id)![1];
const PRIMARY_KEY = "avdsp-harm-primary";
/** The graph shown in the compact and medium layouts: its own key, so a narrow session never changes the desktop's slot. */
const NARROW_GRAPH_KEY = "avdsp-harm-graph-narrow";
const PRIMARY_FILL_KEY = "avdsp-harm-primary-fill";
const PRIMARY_HEIGHT_KEY = "avdsp-height-harm-primary";
const PRIMARY_DEFAULT_HEIGHT = 560;
export const LIVE_HEIGHT_KEY = "avdsp-height-harm-live";
export const LIVE_DEFAULT_HEIGHT = 380;
export const HISTORY_HEIGHT_KEY = "avdsp-height-harm-history";
/** The whole history chart: the main plot, the music and sag strips, the time axis. */
export const HISTORY_DEFAULT_HEIGHT = 380;
export const HISTORY_MIN_HEIGHT = 220;
export const SPECTRUM_HEIGHT_KEY = "avdsp-height-harm-spectrum";
export const SPECTRUM_DEFAULT_HEIGHT = 420;

/** The height a graph can fill: the scroll area's, or the window's when the page itself scrolls. */
const viewportHeight = (scroller: Element | null) => Math.min(scroller?.clientHeight ?? Infinity, window.innerHeight);
const PRIMARY_MIN_HEIGHT = 180;

export function loadPrimary(): GraphId | null {
  try {
    const v = localStorage.getItem(PRIMARY_KEY);
    return GRAPHS.some((g) => g[0] === v) ? (v as GraphId) : null;
  } catch {
    return null;
  }
}

export function savePrimary(id: GraphId | null): void {
  try {
    if (id) localStorage.setItem(PRIMARY_KEY, id);
    else localStorage.removeItem(PRIMARY_KEY);
  } catch {
    /* storage unavailable */
  }
}

/** The one graph of the narrow layouts: the last one picked there, else the live spectrum. */
export function loadNarrowGraph(): GraphId {
  try {
    const v = localStorage.getItem(NARROW_GRAPH_KEY);
    return GRAPHS.some((g) => g[0] === v) ? (v as GraphId) : "live";
  } catch {
    return "live";
  }
}

export function saveNarrowGraph(id: GraphId): void {
  try {
    localStorage.setItem(NARROW_GRAPH_KEY, id);
  } catch {
    /* storage unavailable */
  }
}

/** A graph's plot height in the narrow layouts: fixed (no resize grip), and short enough to leave room for its controls on a short screen. */
export function narrowGraphHeight(id: GraphId, viewHeight: number): number {
  const base = id === "history" ? HISTORY_DEFAULT_HEIGHT : id === "level" || id === "freq" ? 280 : 300;
  const min = id === "history" ? HISTORY_MIN_HEIGHT : PRIMARY_MIN_HEIGHT;
  return Math.max(min, Math.min(base, viewHeight - 150));
}

function loadFill(): boolean {
  try {
    return localStorage.getItem(PRIMARY_FILL_KEY) === "1";
  } catch {
    return false;
  }
}

function saveFill(v: boolean): void {
  try {
    localStorage.setItem(PRIMARY_FILL_KEY, v ? "1" : "0");
  } catch {
    /* storage unavailable */
  }
}

export function UnitSeg({ unit, setUnit }: { unit: HarmUnit; setUnit: (u: HarmUnit) => void }) {
  return (
    <Seg<HarmUnit>
      label="Harmonic level unit"
      className="harm-unit"
      value={unit}
      onChange={setUnit}
      options={[
        ["db", "dB", "Levels in dB relative to the fundamental"],
        ["pct", "%", "Levels in percent of the fundamental (log axis, as distortion analysers plot them)"],
      ]}
    />
  );
}

/** A graph header's button: put this graph in the slot on top of the page. */
export function OnTopButton({ id, onClick }: { id: GraphId; onClick: () => void }) {
  return (
    <button type="button" className="btn small" onClick={onClick} title={`Put the ${graphName(id).toLowerCase()} on top of the page, full width, at a height you set`}>
      ⤒ On top
    </button>
  );
}

/** Where a graph was, while it is on top. */
export function MovedNote({ id, onBack }: { id: GraphId; onBack: () => void }) {
  return (
    <p className="stage-note harm-moved">
      <span>{graphName(id)}: on top of the page.</span>
      <button type="button" className="btn small" onClick={onBack}>
        Back here
      </button>
    </p>
  );
}

/**
 * The slot on top of the page: one graph, full width, with a picker to
 * switch graphs or empty the slot, a draggable height and a toggle that
 * fits the slot to the window.
 */
export function PrimarySlot({ id, onPick, unitSeg, children }: { id: GraphId; onPick: (id: GraphId | null) => void; unitSeg: ReactNode; children: (height: number, resize: ReactNode) => ReactNode }) {
  const size = usePersistentHeight({ storageKey: PRIMARY_HEIGHT_KEY, defaultHeight: PRIMARY_DEFAULT_HEIGHT, minHeight: PRIMARY_MIN_HEIGHT, maxHeight: HARM_PLOT_MAX_HEIGHT * 2 });
  const [fill, setFillState] = useState(loadFill);
  const setFill = (v: boolean) => {
    setFillState(v);
    saveFill(v);
  };
  const ref = useRef<HTMLDivElement>(null);
  // Everything in the slot but the plot (header, controls, legend), and the window's height.
  const [chrome, setChrome] = useState(0);
  const [viewH, setViewH] = useState(0);
  const base = size.height ?? PRIMARY_DEFAULT_HEIGHT;
  const h = fill && viewH > 0 && chrome > 0 ? Math.max(PRIMARY_MIN_HEIGHT, viewH - 32 - chrome) : base;
  const shownH = useRef(h);
  shownH.current = h;
  useEffect(() => {
    const el = ref.current;
    if (!el) return;
    const scroller = el.closest(".main");
    const ro = new ResizeObserver(() => {
      setChrome(Math.max(0, Math.round(el.getBoundingClientRect().height) - shownH.current));
      setViewH(viewportHeight(scroller));
    });
    ro.observe(el);
    if (scroller) ro.observe(scroller);
    const onWin = () => setViewH(viewportHeight(scroller));
    window.addEventListener("resize", onWin);
    return () => {
      ro.disconnect();
      window.removeEventListener("resize", onWin);
    };
  }, []);
  const resize = (
    <ResizeHandle
      label="Resize the graph on top"
      value={h}
      min={PRIMARY_MIN_HEIGHT}
      max={size.maxHeight}
      onChange={(v) => {
        if (fill) setFill(false);
        size.setHeight(v);
      }}
      onCommit={(v) => {
        if (fill) setFill(false);
        size.commitHeight(v);
      }}
      onStep={(d) => {
        if (fill) setFill(false);
        size.commitHeight(h + d);
      }}
      onReset={() => {
        if (fill) setFill(false);
        size.resetHeight();
      }}
    />
  );
  return (
    <div className="panel harm-primary" ref={ref}>
      <div className="harm-primary-head">
        <Seg<GraphId> label="Graph on top" value={id} onChange={onPick} options={GRAPHS} />
        <div className="spacer" />
        {unitSeg}
        <button
          type="button"
          className="btn small"
          aria-pressed={fill}
          title="Fit the graph to the window's height (dragging the handle under it sets a height of your own)"
          onClick={() => {
            setFill(!fill);
            if (!fill) ref.current?.scrollIntoView({ block: "start", behavior: "smooth" });
          }}
        >
          Fill window
        </button>
        <button type="button" className="btn small" title="Put the graph back in its panel and empty the slot" aria-label="Empty the slot on top" onClick={() => onPick(null)}>
          ✕
        </button>
      </div>
      {children(h, resize)}
    </div>
  );
}

/**
 * The compact and medium layouts' graph: one at a time, picked from the same
 * list as the slot on top. The plot comes first; the unit, its controls and
 * legend follow it (harmonics-analysis.css). The others are not mounted.
 */
export function NarrowGraph({ id, onPick, unitSeg, children }: { id: GraphId; onPick: (id: GraphId) => void; unitSeg: ReactNode; children: ReactNode }) {
  return (
    <section className="harm-card harm-narrow-graph" aria-label="Graph">
      <label className="harm-narrow-pick">
        <span className="k">Graph</span>
        <select className="plain" value={id} onChange={(e) => onPick(e.target.value as GraphId)} title={GRAPHS.find((g) => g[0] === id)![2]}>
          {GRAPHS.map(([g, name]) => (
            <option key={g} value={g}>{name}</option>
          ))}
        </select>
      </label>
      <div className="harm-narrow-body">{children}</div>
      {unitSeg && (
        <div className="row harm-narrow-unit">
          <span className="k">Harmonic levels in</span>
          {unitSeg}
        </div>
      )}
    </section>
  );
}
