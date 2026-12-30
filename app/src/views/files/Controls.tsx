// Files view controls: a seekable waveform with a draggable passage, and a
// compact one-or-two-stage codec chain per side. Theme tokens only (tokens.css)
// and a scoped stylesheet, so this file drops into any panel in the app.

import { memo, useMemo, useId, useRef, useState } from "react";
import type { PointerEvent as ReactPointerEvent } from "react";
import type { Stage } from "./api";
import "./controls.css";

/* ------------------------------------------------------------------ times */

const MIN_REGION = 0.5;
const MAX_REGION = 30;

const clamp = (v: number, lo: number, hi: number) => Math.max(lo, Math.min(hi, v));
const round3 = (v: number) => Number(v.toFixed(3));
const finite = (v: number, fallback: number) => (Number.isFinite(v) ? v : fallback);

/** m:ss (h:mm:ss past an hour), the readout style used across the app. */
export function fmtTime(seconds: number): string {
  if (!Number.isFinite(seconds) || seconds <= 0) return "0:00";
  const t = Math.round(seconds);
  const h = Math.floor(t / 3600),
    m = Math.floor((t % 3600) / 60),
    s = t % 60;
  const ss = String(s).padStart(2, "0");
  return h > 0 ? `${h}:${String(m).padStart(2, "0")}:${ss}` : `${m}:${ss}`;
}

function regionLimits(duration: number) {
  const d = Math.max(0, finite(duration, 0));
  return { min: Math.min(MIN_REGION, d), max: Math.min(MAX_REGION, d) };
}

/**
 * Clamp a passage into the track and the region limits: at least 0.5 s (or
 * the whole track when shorter) and at most 30 s (or the whole track).
 */
export function normalizeRange(start: number, end: number, duration: number): [number, number] {
  const d = Math.max(0, finite(duration, 0));
  if (d <= 0) return [0, 0];
  const { min, max } = regionLimits(d);
  let s = clamp(finite(start, 0), 0, d);
  let e = clamp(finite(end, d), 0, d);
  if (e < s) e = s;
  if (e - s > max) e = s + max;
  if (e > d) {
    e = d;
    s = e - max;
  }
  if (e - s < min) {
    e = s + min;
    if (e > d) {
      e = d;
      s = Math.max(0, e - min);
    }
  }
  return [round3(s), round3(e)];
}

/** Move one bound to `time`, honouring the minimum and maximum region. */
export function resizeRange(
  range: readonly [number, number],
  edge: "start" | "end",
  time: number,
  duration: number,
): [number, number] {
  const d = Math.max(0, finite(duration, 0));
  if (d <= 0) return [0, 0];
  const { min, max } = regionLimits(d);
  const [s, e] = normalizeRange(range[0], range[1], d);
  const t = clamp(finite(time, s), 0, d);
  if (edge === "start") return [round3(clamp(t, Math.max(0, e - max), e - min)), e];
  return [s, round3(clamp(t, s + min, Math.min(d, s + max)))];
}

/** Shift the whole passage by `delta`, keeping inside the track. */
export function moveRange(range: readonly [number, number], delta: number, duration: number): [number, number] {
  const d = Math.max(0, finite(duration, 0));
  if (d <= 0) return [0, 0];
  const [s, e] = normalizeRange(range[0], range[1], d);
  const len = e - s;
  const ns = clamp(s + finite(delta, 0), 0, Math.max(0, d - len));
  return [round3(ns), round3(ns + len)];
}

/* --------------------------------------------------------------- Waveform */

export interface WaveformProps {
  /** Mono overview peaks, each 0..1. */
  peaks: readonly number[];
  duration: number;
  start: number;
  end: number;
  position: number;
  disabled: boolean;
  onSeek: (seconds: number) => void;
  onRange: (start: number, end: number) => void;
}

const BAR_COUNT = 160;
const VB_W = 800,
  VB_H = 72;

function bucketPeaks(peaks: readonly number[], count: number): number[] {
  const clean = (v: number) => (Number.isFinite(v) ? clamp(v, 0, 1) : 0);
  if (peaks.length === 0) return Array.from({ length: 48 }, () => 0);
  if (peaks.length <= count) return peaks.map(clean);
  const out: number[] = [];
  for (let i = 0; i < count; i++) {
    const a = Math.floor((i * peaks.length) / count),
      b = Math.max(a + 1, Math.floor(((i + 1) * peaks.length) / count));
    let hi = 0;
    for (let j = a; j < b; j++) hi = Math.max(hi, clean(peaks[j] ?? 0));
    out.push(hi);
  }
  return out;
}

const WaveBars = memo(function WaveBars({
  peaks,
  duration: d,
  start: selStart,
  end: selEnd,
}: Pick<WaveformProps, "peaks" | "duration" | "start" | "end">) {
  const bars = useMemo(() => bucketPeaks(peaks, BAR_COUNT), [peaks]);
  const slot = VB_W / bars.length;
  return (
    <svg
      className="files-waveform__svg"
      viewBox={`0 0 ${VB_W} ${VB_H}`}
      preserveAspectRatio="none"
      aria-hidden="true"
      focusable="false"
    >
      <line
        x1={0}
        x2={VB_W}
        y1={VB_H / 2}
        y2={VB_H / 2}
        className="files-waveform__centre"
        vectorEffect="non-scaling-stroke"
      />
      {bars.map((p, i) => {
        const frac = (i + 0.5) / bars.length;
        const t = frac * d;
        const h = Math.max(3, p * (VB_H - 10));
        return (
          <rect
            key={i}
            className={t >= selStart && t <= selEnd ? "files-waveform__bar in" : "files-waveform__bar"}
            x={i * slot + slot * 0.19}
            y={(VB_H - h) / 2}
            width={Math.max(1, slot * 0.62)}
            height={h}
            rx={slot * 0.31}
          />
        );
      })}
    </svg>
  );
});

interface Drag {
  mode: "seek" | "start" | "end" | "move";
  pointerId: number;
  originX: number;
  range: [number, number];
  moved: boolean;
}

// Preserve the grab offset even when the handle is wider than the passage.
export function passageGesture(drag: Drag, x: number, width: number, duration: number) {
  const dx = x - drag.originX;
  if (width <= 0 || (!drag.moved && Math.abs(dx) < 4)) return null;
  const delta = (dx * duration) / width;
  const { range, mode } = drag;
  if (mode === "move") return moveRange(range, delta, duration);
  if (mode === "seek") return null;
  return resizeRange(range, mode, range[mode === "start" ? 0 : 1] + delta, duration);
}

export function Waveform({ peaks, duration, start, end, position, disabled, onSeek, onRange }: WaveformProps) {
  const dragRef = useRef<Drag | null>(null);
  const [preview, setPreview] = useState<[number, number] | null>(null);
  const keysId = useId();

  const d = Math.max(0, finite(duration, 0));
  const range = preview ?? normalizeRange(start, end, d);
  const [selStart, selEnd] = range;
  const pos = clamp(finite(position, 0), 0, d);
  const { min: minLen, max: maxLen } = regionLimits(d);
  const interactive = !disabled && d > 0;

  const timeAt = (e: ReactPointerEvent<HTMLDivElement>) => {
    const { left, width } = e.currentTarget.getBoundingClientRect();
    return width > 0 ? round3(clamp(((e.clientX - left) / width) * d, 0, d)) : 0;
  };

  const onPointerDown = (e: ReactPointerEvent<HTMLDivElement>) => {
    if (!interactive || dragRef.current || e.button !== 0 || !e.isPrimary) return;
    const t = timeAt(e);
    const handle = (e.target as Element).closest("[data-handle]")?.getAttribute("data-handle");
    const mode = handle === "start" || handle === "end" ? handle : t >= selStart && t <= selEnd ? "move" : "seek";
    e.currentTarget.setPointerCapture(e.pointerId);
    dragRef.current = { mode, pointerId: e.pointerId, originX: e.clientX, range, moved: false };
    if (mode === "seek") onSeek(t);
  };

  const updateDrag = (e: ReactPointerEvent<HTMLDivElement>) => {
    const drag = dragRef.current;
    if (!drag || drag.pointerId !== e.pointerId || !interactive) return;
    const release = e.type === "pointerup";
    if (drag.mode === "seek") {
      if (!release) onSeek(timeAt(e));
      return;
    }
    const next = passageGesture(drag, e.clientX, e.currentTarget.getBoundingClientRect().width, d);
    if (!next) {
      if (release && drag.mode === "move") onSeek(timeAt(e));
      return;
    }
    drag.moved = true;
    if (!release) setPreview(next);
    else if (next[0] !== drag.range[0] || next[1] !== drag.range[1]) onRange(...next);
  };

  const endDrag = (e: ReactPointerEvent<HTMLDivElement>) => {
    if (dragRef.current?.pointerId !== e.pointerId) return;
    if (e.type === "pointerup") updateDrag(e);
    dragRef.current = null;
    setPreview(null);
  };

  const keyStep = (shift: boolean) => (shift ? 1 : 0.1);

  // The surface itself is the playback-position slider.
  const onTrackKey = (e: React.KeyboardEvent) => {
    if (!interactive) return;
    const step = keyStep(e.shiftKey);
    if (e.key === "ArrowLeft") {
      onSeek(clamp(pos - step, 0, d));
    } else if (e.key === "ArrowRight") {
      onSeek(clamp(pos + step, 0, d));
    } else if (e.key === "Home") onSeek(0);
    else if (e.key === "End") onSeek(d);
    else if (e.key === "PageDown") onSeek(clamp(pos - 5, 0, d));
    else if (e.key === "PageUp") onSeek(clamp(pos + 5, 0, d));
    else return;
    e.preventDefault();
  };

  const onHandleKey = (edge: "start" | "end") => (e: React.KeyboardEvent) => {
    if (!interactive) return;
    const step = keyStep(e.shiftKey);
    const t = edge === "start" ? selStart : selEnd;
    let next: [number, number] | null = null;
    if (e.key === "ArrowLeft" || e.key === "ArrowRight") {
      const delta = e.key === "ArrowRight" ? step : -step;
      next = e.altKey ? moveRange(range, delta, d) : resizeRange(range, edge, t + delta, d);
    } else if (e.key === "Home")
      next = resizeRange(range, edge, edge === "start" ? Math.max(0, selEnd - maxLen) : selStart + minLen, d);
    else if (e.key === "End")
      next = resizeRange(range, edge, edge === "end" ? Math.min(d, selStart + maxLen) : selEnd - minLen, d);
    else return;
    e.preventDefault();
    onRange(next[0], next[1]);
  };

  const pct = (v: number) => (d > 0 ? `${(clamp(v, 0, d) / d) * 100}%` : "0%");
  const tab = interactive ? 0 : -1;

  return (
    <div className={`files-waveform${disabled ? " is-disabled" : ""}`}>
      <p className="sr-only" id={keysId}>
        Arrow keys move playback by a tenth of a second, Shift by a second. The selection handles move with the arrow keys,
        and Alt plus arrows moves the whole selection.
      </p>
      <div
        className="files-waveform__wrap"
        role="group"
        aria-label="Waveform and passage selection"
        aria-describedby={keysId}
        onPointerDown={onPointerDown}
        onPointerMove={updateDrag}
        onPointerUp={endDrag}
        onPointerCancel={endDrag}
        onLostPointerCapture={endDrag}
      >
        <div
          className="files-waveform__track"
          role="slider"
          tabIndex={tab}
          aria-label="Playback position"
          aria-valuemin={0}
          aria-valuemax={round3(d)}
          aria-valuenow={round3(pos)}
          aria-valuetext={`${fmtTime(pos)} of ${fmtTime(d)}`}
          aria-disabled={disabled || undefined}
          onKeyDown={onTrackKey}
        >
          <WaveBars peaks={peaks} duration={d} start={selStart} end={selEnd} />
        </div>

        {d > 0 && (
          <div
            className="files-waveform__selection"
            style={{ left: pct(selStart), width: pct(Math.max(0, selEnd - selStart)) }}
          >
            <div
              className="files-waveform__handle files-waveform__handle--start"
              data-handle="start"
              role="slider"
              tabIndex={tab}
              aria-label="Passage start"
              aria-valuemin={round3(Math.max(0, selEnd - maxLen))}
              aria-valuemax={round3(selEnd - minLen)}
              aria-valuenow={round3(selStart)}
              aria-valuetext={fmtTime(selStart)}
              aria-disabled={disabled || undefined}
              onKeyDown={onHandleKey("start")}
            />
            <div
              className="files-waveform__handle files-waveform__handle--end"
              data-handle="end"
              role="slider"
              tabIndex={tab}
              aria-label="Passage end"
              aria-valuemin={round3(selStart + minLen)}
              aria-valuemax={round3(Math.min(d, selStart + maxLen))}
              aria-valuenow={round3(selEnd)}
              aria-valuetext={fmtTime(selEnd)}
              aria-disabled={disabled || undefined}
              onKeyDown={onHandleKey("end")}
            />
          </div>
        )}

        {d > 0 && (
          <div className="files-waveform__playhead" style={{ left: pct(pos) }} aria-hidden="true">
            <i />
          </div>
        )}
      </div>

      <div className="files-waveform__meta mono" aria-hidden="true">
        <span>{fmtTime(pos)}</span>
        <span className="files-waveform__range">
          {fmtTime(selStart)}–{fmtTime(selEnd)} · {(selEnd - selStart).toFixed(1)}s
        </span>
        <span>{fmtTime(d)}</span>
      </div>
    </div>
  );
}

/* -------------------------------------------------------------- CodecChain */

/** ABX contract ladders at 48 kHz, where aptX runs at 384 kbps. */
export const BITRATES = {
  opus: [16, 24, 32, 48, 64, 96, 128, 160, 192, 256, 320],
  mp3: [64, 96, 128, 160, 192, 256, 320],
  aac: [48, 64, 80, 96, 128, 160, 192, 256, 320],
  ogg_vorbis: [64, 96, 128, 160, 192, 256, 320],
  mp2: [64, 96, 128, 160, 192, 224, 256, 320, 384],
  lc3: [32, 48, 64, 96, 128, 160, 192, 256, 320],
  sbc: [96, 128, 160, 192, 256, 320],
  aptx: [384],
  aptx_hd: [576],
  ldac: [330, 660, 990],
  noop_passthrough: [0],
};
export type CodecId = keyof typeof BITRATES;
export const CODEC_LABELS: Record<CodecId, string> = {
  opus: "Opus", mp3: "MP3", aac: "AAC", ogg_vorbis: "Ogg Vorbis", mp2: "MP2",
  lc3: "LC3", sbc: "SBC", aptx: "aptX", aptx_hd: "aptX HD", ldac: "LDAC", noop_passthrough: "PCM16",
};
const CODEC_ORDER = Object.keys(BITRATES) as CodecId[];

export function stageLabel({ codec, kbps }: Stage) {
  const id = codecIdOf(codec);
  const name = id ? CODEC_LABELS[id] : codec;
  return id === "noop_passthrough" ? name : `${name} ${kbps} kbps`;
}

const codecIdOf = (raw: string): CodecId | null => {
  const id = String(raw ?? "")
    .trim()
    .toLowerCase()
    .replace(/-/g, "_") as CodecId;
  return (CODEC_ORDER as readonly string[]).includes(id) ? id : null;
};

/** The offered codecs: available in this build, in display order. */
export function availableCodecIds(codecs: readonly string[] | undefined): CodecId[] {
  const have = new Set((codecs ?? []).map((c) => codecIdOf(c)).filter((c): c is CodecId => c !== null));
  return CODEC_ORDER.filter((id) => have.has(id));
}

export function nearestBitrate(list: readonly number[], kbps: number): number {
  const target = finite(kbps, 128);
  let best = list[0] ?? 128;
  for (const b of list) if (Math.abs(b - target) < Math.abs(best - target)) best = b;
  return best;
}

/** A first stage for a side: the first available codec at the closest rate to 128 kbps. */
export function defaultStage(codecs: readonly string[] | undefined): Stage | null {
  const [first] = availableCodecIds(codecs);
  return first ? { codec: first, kbps: nearestBitrate(BITRATES[first], 128) } : null;
}

export interface CodecChainProps {
  side?: "A" | "B";
  /** Zero stages is bypass; one or two stages play in array order. */
  stages: readonly Stage[];
  /** Codec IDs this build can actually encode. */
  codecs: readonly string[];
  onChange: (stages: Stage[]) => void;
}

export function CodecChain({ side, stages, codecs, onChange }: CodecChainProps) {
  const scope = side ? `Side ${side}` : "Export";
  const available = availableCodecIds(codecs);
  const chain = stages.slice(0, 2);
  const canAdd = chain.length < 2 && available.length > 0;

  const patch = (index: number, stage: Stage) => onChange(chain.map((s, i) => (i === index ? stage : { ...s })));
  const setCodec = (index: number, raw: string) => {
    const id = codecIdOf(raw);
    if (!id || !available.includes(id)) return;
    patch(index, { codec: id, kbps: nearestBitrate(BITRATES[id], chain[index]?.kbps ?? 128) });
  };
  const setBitrate = (index: number, kbps: number) => {
    const stage = chain[index];
    const id = stage ? codecIdOf(stage.codec) : null;
    if (!stage || !id) return;
    patch(index, { codec: stage.codec, kbps: nearestBitrate(BITRATES[id], kbps) });
  };
  const addStage = () => {
    const stage = defaultStage(codecs);
    if (stage && canAdd) onChange([...chain.map((s) => ({ ...s })), stage]);
  };
  const removeStage = (index: number) => onChange(chain.filter((_, i) => i !== index).map((s) => ({ ...s })));
  const swapStages = () => {
    if (chain.length !== 2) return;
    onChange([{ ...chain[1]! }, { ...chain[0]! }]);
  };

  return (
    <section className="files-codec" aria-label={`${scope} codec chain`}>
      <div className="files-codec__head">
        {side && <span className="files-codec__side" aria-hidden="true">{side}</span>}
        <span className="files-codec__title">{side ? "Codec chain" : "Whole-track codec effect"}</span>
        {chain.length === 0 ? (
          <span className="files-codec__state">Bypass</span>
        ) : (
          <span className="files-codec__summary mono">
            {chain.map(stageLabel).join(" → ")}
          </span>
        )}
        <span className="spacer" />
        {chain.length > 0 && (
          <button type="button" className="btn small files-codec__btn" onClick={() => onChange([])}>
            Bypass
          </button>
        )}
        {chain.length === 0 && (
          <button type="button" className="btn small primary files-codec__btn" disabled={!canAdd} onClick={addStage}>
            Add codec
          </button>
        )}
      </div>

      {chain.map((stage, i) => {
        const id = codecIdOf(stage.codec);
        const ladder = id ? BITRATES[id] : [stage.kbps];
        const shownKbps = ladder.includes(stage.kbps) ? stage.kbps : nearestBitrate(ladder, stage.kbps);
        return (
          <div key={i}>
            {i > 0 && (
              <div className="files-codec__link">
                <button
                  type="button"
                  className="files-codec__swap"
                  aria-label={`${scope}: swap stage order`}
                  title="Swap stage order"
                  onClick={swapStages}
                >
                  ⇅
                </button>
              </div>
            )}
            <div className="files-codec__row">
              <span className="files-codec__step mono" aria-hidden="true">
                {i + 1}
              </span>
              <label className="files-codec__field">
                <span className="sr-only">
                  {scope} stage {i + 1} codec
                </span>
                <select
                  className="files-codec__select"
                  aria-label={`${scope} stage ${i + 1} codec`}
                  value={id ?? stage.codec}
                  onChange={(e) => setCodec(i, e.target.value)}
                >
                  {available.map((c) => (
                    <option key={c} value={c}>
                      {CODEC_LABELS[c]}
                    </option>
                  ))}
                  {id && !available.includes(id) && (
                    <option value={id} disabled>
                      {CODEC_LABELS[id]} (unavailable)
                    </option>
                  )}
                </select>
              </label>
              {id !== "noop_passthrough" && <label className="files-codec__field files-codec__field--rate">
                <span className="sr-only">
                  {scope} stage {i + 1} bitrate
                </span>
                <select
                  className="files-codec__select"
                  aria-label={`${scope} stage ${i + 1} bitrate`}
                  disabled={ladder.length === 1}
                  value={shownKbps}
                  onChange={(e) => setBitrate(i, Number(e.target.value))}
                >
                  {ladder.map((b) => (
                    <option key={b} value={b}>
                      {b} kbps{id === "sbc" ? " target" : ""}
                    </option>
                  ))}
                </select>
              </label>}
              <button
                type="button"
                className="btn small files-codec__btn files-codec__remove"
                aria-label={`${scope}: remove stage ${i + 1}`}
                title="Remove stage"
                onClick={() => removeStage(i)}
              >
                Remove
              </button>
            </div>
          </div>
        );
      })}

      {chain.length === 1 && (
        <button type="button" className="btn small files-codec__btn files-codec__add" disabled={!canAdd} onClick={addStage}>
          + Second stage
        </button>
      )}
    </section>
  );
}
