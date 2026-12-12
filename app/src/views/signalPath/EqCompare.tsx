// A and B's calculated EQ on one channel, with a frequency cursor that reads
// both and their difference. Pointer: hover or drag. Keyboard: the cursor is
// a slider (arrows a twelfth of an octave, Page Up/Down an octave, Home/End).

import { useEffect, useMemo, useRef, useState, type KeyboardEvent, type PointerEvent } from "react";
import type { EqProfile } from "../../api/types";
import { fmtDb, fmtFreq, fmtRate, minus } from "../../lib/format";
import { channelsMatch, COMPARE_F_MIN, compareFMax, compareFreqs, dbRange, eqCurve, freqAt, readoutAt, roundHz, stepFreq, type EqChannel } from "../../lib/signalPath/eqCompare";

const PL = 38;
const PR = 10;
const PT = 8;
const PB = 20;
const DECADES = [20, 50, 100, 200, 500, 1000, 2000, 5000, 10000, 20000];

export interface EqCompareProps {
  a: EqProfile | null;
  /** B's EQ; `false` without a side B to compare. */
  b: EqProfile | null | false;
  /** The processing rate the engine reports (null: not known on this connection). */
  fs: number | null;
  /** The side drawn in front. */
  inspect: "a" | "b";
  channel: EqChannel;
  cursorHz: number | null;
  onChannel(ch: EqChannel): void;
  onCursor(hz: number): void;
}

function hzText(hz: number): string {
  const r = roundHz(hz);
  return r >= 1000 ? `${fmtFreq(r).replace(/k$/, "")} kHz` : `${Math.round(r)} Hz`;
}

export function EqCompare({ a, b, fs, inspect, channel, cursorHz, onChannel, onCursor }: EqCompareProps) {
  // A callback ref: the plot unmounts while the rate is unknown, and the
  // observer must follow the element that comes back.
  const [wrap, setWrap] = useState<HTMLDivElement | null>(null);
  const [w, setW] = useState(360);
  const dragging = useRef(false);
  useEffect(() => {
    const el = wrap;
    if (!el) return;
    const ro = new ResizeObserver(() => setW(Math.max(220, Math.round(el.getBoundingClientRect().width))));
    ro.observe(el);
    return () => ro.disconnect();
  }, [wrap]);

  const data = useMemo(() => {
    if (!fs) return null;
    const freqs = compareFreqs(fs);
    const ca = eqCurve(a, channel, fs, freqs);
    const cb = b === false ? null : eqCurve(b, channel, fs, freqs);
    return { freqs, ca, cb, fMax: compareFMax(fs), range: dbRange(cb ? [ca, cb] : [ca]) };
  }, [a, b, fs, channel]);

  const same = channelsMatch(a) && (b === false || channelsMatch(b));
  const sideB = b !== false;
  const channelSeg = (
    <div className="seg quiet spv-ch" role="group" aria-label="Channel">
      {([0, 1] as const).map((ch) => (
        <button key={ch} type="button" aria-pressed={channel === ch} onClick={() => onChannel(ch)} title={same ? "Left and right play the same EQ" : undefined}>
          {ch === 0 ? "Left" : "Right"}
        </button>
      ))}
    </div>
  );

  if (!data) {
    return (
      <div className="spv-eq">
        <div className="spv-eq-head">
          <span className="spv-eq-title">Calculated EQ</span>
          {channelSeg}
        </div>
        <p className="spv-muted">The curves show once the engine reports its processing rate on this connection.</p>
      </div>
    );
  }

  const { freqs, ca, cb, fMax, range } = data;
  const { yMin, yMax, yStep } = range;
  const h = 150;
  const x = (f: number) => PL + (Math.log(f / COMPARE_F_MIN) / Math.log(fMax / COMPARE_F_MIN)) * (w - PL - PR);
  const y = (db: number) => PT + ((yMax - Math.max(yMin, Math.min(yMax, db))) / (yMax - yMin)) * (h - PT - PB);
  const path = (db: readonly number[]) => db.map((v, i) => `${i ? "L" : "M"}${x(freqs[i]).toFixed(1)},${y(v).toFixed(1)}`).join("");
  const ticks: number[] = [];
  for (let v = yMin; v <= yMax + 1e-9; v += yStep) ticks.push(v);
  const hz = Math.min(fMax, Math.max(COMPARE_F_MIN, cursorHz ?? 1000));
  const read = readoutAt(a, b, channel, fs!, hz);
  const cx = x(hz);
  const valueText = `${hzText(hz)}: A ${fmtDb(read.a)} dB${read.b !== null ? `, B ${fmtDb(read.b)} dB, B minus A ${fmtDb(read.diff!)} dB` : ""}`;

  const fromPointer = (e: PointerEvent<SVGSVGElement>) => {
    const r = e.currentTarget.getBoundingClientRect();
    const frac = (e.clientX - r.left - PL) / Math.max(1, r.width - PL - PR);
    onCursor(freqAt(frac, fMax));
  };
  const onKey = (e: KeyboardEvent<HTMLDivElement>) => {
    const next = stepFreq(hz, e.key, fMax);
    if (next === null) return;
    e.preventDefault();
    onCursor(next);
  };
  const front = inspect === "b" && cb ? "b" : "a";
  const curve = (side: "a" | "b") => {
    const db = side === "a" ? ca : cb!;
    const isFront = side === front;
    return (
      <path
        key={side}
        d={path(db)}
        className={"spv-curve " + side + (isFront ? " front" : "")}
        strokeDasharray={isFront || !sideB ? undefined : "5 4"}
      />
    );
  };

  return (
    <div className="spv-eq">
      <div className="spv-eq-head">
        <span className="spv-eq-title">Calculated EQ at {fmtRate(fs!)}</span>
        {channelSeg}
      </div>
      <div className="spv-readout mono" aria-hidden="true">
        <span className="spv-readout-hz">{hzText(hz)}</span>
        <span className="spv-key a">A {fmtDb(read.a)} dB</span>
        {read.b !== null && <span className="spv-key b">B {fmtDb(read.b)} dB</span>}
        {read.diff !== null && <span className="spv-diff">B − A {fmtDb(read.diff)} dB</span>}
      </div>
      <div
        className="miniplot spv-plot"
        ref={setWrap}
        role="slider"
        tabIndex={0}
        aria-label={`Frequency cursor, ${channel === 0 ? "left" : "right"} channel`}
        aria-valuemin={COMPARE_F_MIN}
        aria-valuemax={Math.round(fMax)}
        aria-valuenow={Math.round(hz)}
        aria-valuetext={valueText}
        aria-orientation="horizontal"
        onKeyDown={onKey}
      >
        <svg
          width={w}
          height={h}
          aria-hidden="true"
          onPointerDown={(e) => {
            dragging.current = true;
            e.currentTarget.setPointerCapture(e.pointerId);
            wrap?.focus({ preventScroll: true });
            fromPointer(e);
          }}
          onPointerMove={(e) => {
            if (dragging.current || e.pointerType === "mouse") fromPointer(e);
          }}
          onPointerUp={() => (dragging.current = false)}
          onPointerCancel={() => (dragging.current = false)}
        >
          <rect x={PL} y={PT} width={Math.max(0, w - PL - PR)} height={h - PT - PB} className="mp-bg" />
          {ticks.map((t) => (
            <g key={"y" + t}>
              <line x1={PL} x2={w - PR} y1={y(t)} y2={y(t)} className={t === 0 ? "mp-grid strong" : "mp-grid"} />
              <text x={PL - 6} y={y(t)} className="mp-text" textAnchor="end" dominantBaseline="middle">
                {(t > 0 ? "+" : "") + minus(String(t))}
              </text>
            </g>
          ))}
          {DECADES.filter((f) => f >= COMPARE_F_MIN && f <= fMax).map((f) => (
            <g key={"x" + f}>
              <line x1={x(f)} x2={x(f)} y1={PT} y2={h - PB} className="mp-grid" />
              {[20, 100, 1000, 10000].includes(f) || w > 420 ? (
                <text x={x(f)} y={h - 6} className="mp-text" textAnchor="middle">
                  {fmtFreq(f)}
                </text>
              ) : null}
            </g>
          ))}
          {front === "a" ? [cb && curve("b"), curve("a")] : [curve("a"), curve("b")]}
          <line x1={cx} x2={cx} y1={PT} y2={h - PB} className="spv-cursor" />
          <circle cx={cx} cy={y(read.a)} r={3.5} className="spv-dot a" />
          {read.b !== null && <circle cx={cx} cy={y(read.b)} r={3.5} className="spv-dot b" />}
        </svg>
      </div>
      <div className="legend spv-legend">
        <span>
          <i className="spv-swatch a" />A{front === "a" && sideB ? ", inspecting" : ""}
        </span>
        {sideB && (
          <span>
            <i className="spv-swatch b" />B{front === "b" ? ", inspecting" : ""}
          </span>
        )}
        <span className="spv-muted">{same ? "Left and right match" : `${channel === 0 ? "Left" : "Right"} channel`}. Bands, preamp, tone and tilt only.</span>
      </div>
    </div>
  );
}
