// The Main signal path, read-only: every stage in processing order, who owns
// each setting with A/B on, and what the engine reports now. Selecting a row
// opens its details (beside the path, or under the row in a narrow pane).
// Nothing here plays, switches sides or edits: links open the editors.

import { useEffect, useLayoutEffect, useMemo, useRef, useState, type KeyboardEvent } from "react";
import "../../styles/signal-path.css";
import { store, useApp } from "../../store/store";
import { buildRoute, buildRows, OWNER_TEXT, resolvedB, routeHeadline, stageDetail, stepSelection, type Owner, type PathInputs, type PathRow, type PathStageId, type Route } from "../../lib/signalPath/route";
import { followLink, pathMemory, rememberPath } from "../../lib/signalPath/navigation";
import type { EqChannel } from "../../lib/signalPath/eqCompare";
import { EqCompare } from "./EqCompare";

/** Side by side from this pane width; below it the details open under the row. */
const WIDE_PX = 600;

function usePathInputs(): PathInputs | null {
  const config = useApp((s) => s.config);
  const status = useApp((s) => s.status);
  const conn = useApp((s) => s.conn);
  const connEpoch = useApp((s) => s.connEpoch);
  const configEpoch = useApp((s) => s.configEpoch);
  const statusEpoch = useApp((s) => s.statusEpoch);
  const volumeFresh = useApp((s) => s.volumeFresh);
  const localBlind = useApp((s) => s.blindRun?.phase === "running");
  const harmonicsPresets = useApp((s) => s.harmonicsPresets);
  const circuitPresets = useApp((s) => s.harmonicsCircuitPresets);
  return useMemo(() => {
    if (!config) return null;
    const statusCurrent = statusEpoch === connEpoch;
    return {
      config,
      status,
      conn,
      configCurrent: configEpoch === connEpoch,
      statusCurrent,
      volumeFresh,
      // A held status from before a reconnect may still carry the mask: keep it hidden then too.
      blind: localBlind || !!status?.ab?.blind,
      harmonicsPresets: harmonicsPresets ?? undefined,
      circuitPresets: circuitPresets ?? undefined,
    };
  }, [config, status, conn, connEpoch, configEpoch, statusEpoch, volumeFresh, localBlind, harmonicsPresets, circuitPresets]);
}

function usePaneWidth(ref: React.RefObject<HTMLElement | null>): number {
  const [w, setW] = useState(900);
  useLayoutEffect(() => {
    const el = ref.current;
    if (!el) return;
    setW(el.getBoundingClientRect().width);
    const ro = new ResizeObserver(() => setW(el.getBoundingClientRect().width));
    ro.observe(el);
    return () => ro.disconnect();
  }, [ref]);
  return w;
}

export function SignalPathView() {
  const inputs = usePathInputs();
  const body = useRef<HTMLDivElement>(null);
  const width = usePaneWidth(body);
  const wide = width >= WIDE_PX;
  const [selected, setSelected] = useState<PathStageId>(() => pathMemory().selected);
  const [inspect, setInspect] = useState<"a" | "b">(() => pathMemory().inspect);
  const [channel, setChannel] = useState<EqChannel>(() => pathMemory().channel);
  const [cursorHz, setCursorHz] = useState<number | null>(() => pathMemory().cursorHz);
  const rowRefs = useRef(new Map<PathStageId, HTMLButtonElement>());

  // Back from an editor or the sidebar: the same row, focused.
  useEffect(() => {
    if (!pathMemory().refocus) return;
    rememberPath({ refocus: false });
    const el = rowRefs.current.get(selected);
    el?.focus({ preventScroll: true });
    el?.scrollIntoView?.({ block: "nearest" });
    // Once per visit.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  if (!inputs) return null;
  const route = buildRoute(inputs);
  const rows = buildRows(inputs, route);
  const hasB = !!inputs.config.ab && !!resolvedB(inputs.config);
  const side = hasB ? inspect : "a";

  const select = (id: PathStageId, focus = false) => {
    setSelected(id);
    rememberPath({ selected: id });
    if (focus) {
      const el = rowRefs.current.get(id);
      el?.focus();
      el?.scrollIntoView?.({ block: "nearest" });
    }
  };
  const onRowKey = (e: KeyboardEvent<HTMLButtonElement>, id: PathStageId) => {
    const next = stepSelection(id, e.key);
    if (!next) return;
    e.preventDefault();
    select(next, true);
  };
  const toRow = () => rowRefs.current.get(selected)?.focus();
  const setSide = (s: "a" | "b") => {
    setInspect(s);
    rememberPath({ inspect: s });
  };

  const inspector = (
    <Inspector
      key={selected}
      id={selected}
      inputs={inputs}
      route={route}
      side={side}
      hasB={hasB}
      channel={channel}
      cursorHz={cursorHz}
      onSide={setSide}
      onChannel={(ch) => {
        setChannel(ch);
        rememberPath({ channel: ch });
      }}
      onCursor={(hz) => {
        setCursorHz(hz);
        rememberPath({ cursorHz: hz });
      }}
      onEscape={toRow}
      wide={wide}
    />
  );

  return (
    <section className="view spv" aria-labelledby="spv-title">
      <div className="view-head">
        <h1 id="spv-title">Signal path</h1>
        <span className="tag">Main output</span>
        <div className="spacer" />
        <MonitorBadge route={route} config={inputs.config} />
      </div>
      <RouteLine route={route} />
      <div className={"spv-body" + (wide ? " wide" : "")} ref={body}>
        <div className="spv-path">
          <Lanes route={route} hasB={hasB} />
          <ol className="spv-rail" aria-label="Main signal path, source to output">
            {rows.map((row) => (
              <li key={row.id} className={"spv-li" + (row.id === selected ? " selected" : "")}>
                <StageRow
                  row={row}
                  route={route}
                  hasB={hasB}
                  selected={row.id === selected}
                  ref={(el) => {
                    if (el) rowRefs.current.set(row.id, el);
                    else rowRefs.current.delete(row.id);
                  }}
                  onSelect={() => select(row.id)}
                  onKeyDown={(e) => onRowKey(e, row.id)}
                />
                {!wide && row.id === selected && inspector}
              </li>
            ))}
          </ol>
        </div>
        {wide && inspector}
      </div>
    </section>
  );
}

// ------------------------------------------------------------------ header

function MonitorBadge({ route, config }: { route: Route; config: PathInputs["config"] }) {
  if (route.blind) return <span className="spv-pill neutral" title="The playing side stays hidden until the blind test ends">Blind test running</span>;
  if (!config.ab) return null;
  if (route.pair === "fallback" || route.pair === "fallback_pending") {
    return (
      <span className="spv-pill warn" title={route.overload?.message}>
        {route.pair === "fallback" ? "A/B off: overload" : "A/B turning off: overload"}
      </span>
    );
  }
  if (route.pair === "running" && route.monitor) {
    const s = route.monitor;
    return (
      <span className={"spv-pill monitor " + s} title="The side playing now. Switch sides in the top bar.">
        <i aria-hidden="true" />
        Hearing {s.toUpperCase()}
      </span>
    );
  }
  const text = route.pair === "skipped" ? "A/B not in this route" : route.pair === "starting" ? "B starting" : "A/B set up";
  return <span className="spv-pill neutral">{text}</span>;
}

function RouteLine({ route }: { route: Route }) {
  const tone = route.mode !== "dsp" ? "skip" : route.live ? "live" : "idle";
  return (
    <div className="spv-route">
      <p className={"spv-route-line " + tone} role="status">
        <i aria-hidden="true" />
        <span className="spv-route-head">{routeHeadline(route)}</span>
        {!route.live && route.why && <span className="spv-route-why">{route.why} Showing the settings, not what plays.</span>}
      </p>
      {route.overload && route.overload.action !== "none" && (
        <p className="notice warn spv-notice">
          {route.overload.applied ? "Overload fallback running: " : "Overload fallback accepted, still landing: "}
          {route.overload.message}
        </p>
      )}
      {route.bUnavailable && <p className="notice warn spv-notice">Side B is set up, but the engine has not reported its resolved settings. B is shown as unavailable.</p>}
    </div>
  );
}

// ------------------------------------------------------------------ rail

/** The legend for the lanes. */
function Lanes({ route, hasB }: { route: Route; hasB: boolean }) {
  return (
    <div className="spv-lanes legend" aria-hidden="true">
      {hasB && route.mode === "dsp" ? (
        <>
          <span>
            <i className="spv-swatch a" />A
          </span>
          <span>
            <i className="spv-swatch b" />B
          </span>
          <span className="spv-muted">Thick: the side you hear</span>
        </>
      ) : (
        <span>
          <i className="spv-swatch a" />
          {route.mode === "direct" ? "Direct" : route.mode === "bypass" ? "Bypass" : "Main"}
        </span>
      )}
      <span className="spv-muted">
        <i className="spv-node on" />
        on
      </span>
      <span className="spv-muted">
        <i className="spv-node" />
        off
      </span>
    </div>
  );
}

const PAIRED = new Set<PathStageId>(["dc_block", "pitch", "crossfeed", "eq", "convolution", "upsampling", "harmonics"]);

/** The lane drawing for one row: one lane, or A and B from DC block to Harmonics. */
function Glyph({ row, route, hasB }: { row: PathRow; route: Route; hasB: boolean }) {
  const paired = hasB && route.mode === "dsp" && route.pair !== "fallback";
  const split = paired && PAIRED.has(row.id);
  const thick = (s: "a" | "b") => (route.monitor ? route.monitor === s : true);
  const lane = (s: "a" | "b", x: number, on: boolean, d: string) => (
    <g key={s} className={"spv-lane " + s + (thick(s) ? " thick" : "") + (row.inPath ? "" : " skipped")}>
      <path d={d} />
      <circle cx={x} cy={20} r={on ? 4.2 : 3.4} className={on && row.inPath ? "on" : "off"} />
    </g>
  );
  const top = row.id === "source" ? 20 : 0;
  const bottom = row.id === "output" ? 20 : 40;
  if (!split) {
    const mix = row.id === "ab" && paired;
    return (
      <svg className="spv-glyph" viewBox="0 0 40 40" aria-hidden="true">
        {mix && (
          <>
            <path className="spv-join a" d="M12 0 C12 10 20 8 20 18" />
            <path className="spv-join b" d="M28 0 C28 10 20 8 20 18" />
          </>
        )}
        <g className={"spv-lane a thick" + (row.inPath ? "" : " skipped")}>
          <path d={`M20 ${mix ? 20 : top} V${bottom}`} />
          <circle cx={20} cy={20} r={row.a.on ? 4.2 : 3.4} className={row.a.on && row.inPath ? "on" : "off"} />
        </g>
      </svg>
    );
  }
  const first = row.id === "dc_block";
  // The pair splits at DC block; Harmonics hands both lanes on to the mix.
  const d = (x: number) => `${first ? `M20 0 C20 8 ${x} 6 ${x} 14` : `M${x} 0`} V40`;
  const bOn = row.b ? row.b.on : false;
  return (
    <svg className="spv-glyph" viewBox="0 0 40 40" aria-hidden="true">
      {lane("a", 12, row.a.on, d(12))}
      {lane("b", 28, bOn, d(28))}
    </svg>
  );
}

/** Side B in a row, in a few characters: following A, switched the other way, or its own. */
function bCellText(row: PathRow): string {
  const b = row.b!;
  if (b.owner === "inherits") return "B ↳ A";
  if (b.on !== row.a.on) return b.on ? "B on" : "B off";
  return b.owner === "preset" ? "B preset" : "B own";
}

interface RowProps {
  row: PathRow;
  route: Route;
  hasB: boolean;
  selected: boolean;
  ref: (el: HTMLButtonElement | null) => void;
  onSelect(): void;
  onKeyDown(e: KeyboardEvent<HTMLButtonElement>): void;
}

function rowLabel(row: PathRow, hasB: boolean, blind: boolean): string {
  const parts = [row.name, row.a.summary];
  if (row.b && hasB && !blind) parts.push(`B: ${row.b.owner === "inherits" ? "follows A" : row.b.summary}`);
  for (const m of row.marks) parts.push(m.text);
  return parts.filter(Boolean).join(", ");
}

function StageRow({ row, route, hasB, selected, ref, onSelect, onKeyDown }: RowProps) {
  const off = !row.a.on && (!row.b || !row.b.on);
  return (
    <button
      ref={ref}
      type="button"
      className={"spv-row" + (selected ? " selected" : "") + (off ? " off" : "") + (row.inPath ? "" : " skipped")}
      aria-current={selected ? "true" : undefined}
      aria-controls="spv-inspector"
      aria-label={rowLabel(row, hasB, route.blind)}
      tabIndex={selected ? 0 : -1}
      onClick={onSelect}
      onKeyDown={onKeyDown}
    >
      <Glyph row={row} route={route} hasB={hasB} />
      <span className="spv-row-text">
        <span className="spv-row-name">{row.name}</span>
        <span className="spv-row-sub">{row.a.summary}</span>
      </span>
      <span className="spv-row-side">
        {row.b && (
          <span className={"spv-bcell " + row.b.owner} title={`B: ${row.b.owner === "inherits" ? "follows A" : row.b.summary}`}>
            {bCellText(row)}
          </span>
        )}
        {row.marks.map((m) => (
          <span key={m.text} className={"spv-mark " + m.tone}>
            {m.text}
          </span>
        ))}
      </span>
    </button>
  );
}

// ------------------------------------------------------------------ inspector

interface InspectorProps {
  id: PathStageId;
  inputs: PathInputs;
  route: Route;
  side: "a" | "b";
  hasB: boolean;
  channel: EqChannel;
  cursorHz: number | null;
  wide: boolean;
  onSide(s: "a" | "b"): void;
  onChannel(ch: EqChannel): void;
  onCursor(hz: number): void;
  onEscape(): void;
}

function OwnerChip({ owner }: { owner: Owner }) {
  return <span className={"spv-owner " + owner}>{OWNER_TEXT[owner]}</span>;
}

function Inspector({ id, inputs, route, side, hasB, channel, cursorHz, wide, onSide, onChannel, onCursor, onEscape }: InspectorProps) {
  const d = stageDetail(id, inputs, route);
  const onKey = (e: KeyboardEvent<HTMLElement>) => {
    if (e.key !== "Escape") return;
    e.preventDefault();
    e.stopPropagation();
    onEscape();
  };
  const cls = "spv-inspector" + (wide ? " wide" : " inline");
  if (route.blind) {
    return (
      <section id="spv-inspector" className={cls} aria-labelledby="spv-insp-title" onKeyDown={onKey}>
        <div className="spv-insp-head">
          <h2 id="spv-insp-title">{d.name}</h2>
        </div>
        <p className="notice spv-notice">A blind test is running. Stage details stay hidden until it ends, so nothing here gives the sides away.</p>
      </section>
    );
  }
  const st = store();
  const a = inputs.config.chain;
  const b = resolvedB(inputs.config);
  const fs = inputs.statusCurrent && inputs.conn === "up" && inputs.status ? inputs.status.graph_rate : null;
  const showSide = hasB && (id === "eq" || d.settings.some((l) => l.b !== undefined));
  const hearing = route.monitor;
  return (
    <section id="spv-inspector" className={cls} aria-labelledby="spv-insp-title" onKeyDown={onKey}>
      <div className="spv-insp-head">
        <div className="spv-insp-title">
          <span className="spv-cap">{d.scope}</span>
          <h2 id="spv-insp-title">{d.name}</h2>
        </div>
        {showSide && (
          <div className="spv-inspect">
            <span className="spv-cap" id="spv-inspect-label">
              Inspect
            </span>
            <span className="spv-sr" id="spv-inspect-desc">
              {hearing ? `Changes what this panel shows. Playback stays on ${hearing.toUpperCase()}.` : "Changes what this panel shows. Playback does not change."}
            </span>
            <div className="seg quiet" role="group" aria-labelledby="spv-inspect-label" aria-describedby="spv-inspect-desc">
              {(["a", "b"] as const).map((s) => (
                <button key={s} type="button" aria-pressed={side === s} onClick={() => onSide(s)} title={`Show side ${s.toUpperCase()} in front. Playback does not change.`}>
                  {s.toUpperCase()}
                </button>
              ))}
            </div>
          </div>
        )}
      </div>

      {id === "eq" && (
        <EqCompare a={a.eq} b={hasB ? (b?.eq ?? null) : false} fs={fs} inspect={side} channel={channel} cursorHz={cursorHz} onChannel={onChannel} onCursor={onCursor} />
      )}

      <h3 className="spv-sub">Requested</h3>
      {d.settings.length > 0 ? (
        <dl className={"spv-settings" + (hasB ? " two" : "")}>
          {hasB && d.settings.some((l) => l.b !== undefined) && (
            <div className="spv-set-head" aria-hidden="true">
              <span />
              <span className={side === "a" ? "front" : undefined}>A</span>
              <span className={side === "b" ? "front" : undefined}>B</span>
            </div>
          )}
          {d.settings.map((l) => (
            <div key={l.label} className="spv-set">
              <dt>{l.label}</dt>
              {l.b === undefined ? (
                <dd className="span">{l.a}</dd>
              ) : (
                <>
                  <dd className={side === "a" ? "front" : undefined}>
                    <span className="spv-sr">A: </span>
                    {l.a}
                  </dd>
                  <dd className={side === "b" ? "front" : undefined}>
                    <span className="spv-sr">B: </span>
                    {l.b}
                    {l.bOwner && <OwnerChip owner={l.bOwner} />}
                  </dd>
                </>
              )}
            </div>
          ))}
        </dl>
      ) : (
        <p className="spv-muted">This stage has no settings of its own.</p>
      )}
      {d.parts && (
        <div className="spv-parts" role="list" aria-label="Side B's EQ, part by part">
          {d.parts.map((p) => (
            <span key={p.label} role="listitem" className={"spv-part " + p.owner}>
              {p.label}: {OWNER_TEXT[p.owner]}
            </span>
          ))}
        </div>
      )}
      {d.origin && <p className="spv-origin">A: {d.origin}</p>}

      <h3 className="spv-sub">Playing now</h3>
      {d.evidence && d.evidence.length > 0 ? (
        <div className="facts spv-facts">
          {d.evidence.map((f) => (
            <div key={f.label} className="fact">
              <div className="k">{f.label}</div>
              <div className="v">{f.value}</div>
            </div>
          ))}
        </div>
      ) : (
        <p className="spv-muted">{d.evidence ? "The engine reports nothing more for this stage." : (route.why ?? "No live reading.")}</p>
      )}

      {d.notes.length > 0 && (
        <ul className="spv-notes">
          {d.notes.map((n) => (
            <li key={n}>{n}</li>
          ))}
        </ul>
      )}

      {d.links.length > 0 && (
        <div className="btn-row spv-links">
          {d.links.map((l) => (
            <button key={l.label} type="button" className="btn small" title={l.title} onClick={() => followLink(st, l.target)}>
              {l.label}
            </button>
          ))}
        </div>
      )}
    </section>
  );
}
