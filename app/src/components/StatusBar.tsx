import { useEffect, useLayoutEffect, useRef, useState } from "react";
import type { Status, StreamInfo } from "../api/types";
import { fmtMs, fmtRateShort, fmtSampleFormat } from "../lib/format";
import { verdict } from "../lib/passthrough";
import { isResampling, rateRatioText } from "../lib/summary";
import { useApp } from "../store/store";
import { Close } from "./Icons";
import { Meters } from "./Meters";
import { isEngineUi } from "../lib/engineUi";

const STATE_TEXT = { idle: "Device released", ready: "Ready", playing: "Playing", switching: "Switching rate", error: "Engine error" } as const;
const LED = { idle: "idle", ready: "ready", playing: "", switching: "warn", error: "bad" } as const;

function bitsOf(format: string | null | undefined): string | null {
  if (!format) return null;
  const m = format.match(/^([SUF])(\d+)/i);
  if (!m) return null;
  return m[1].toUpperCase() === "F" ? `${m[2]}-bit float` : `${m[2]}-bit`;
}

function sourceText(s: StreamInfo | undefined, bits: number | null | undefined, graphRate: number) {
  // The upsampling ratio applies to the live graph rate, after client resampling.
  const rate = fmtRateShort(graphRate);
  const b = bits ? `${bits}-bit` : bitsOf(s?.format);
  return (
    <>
      {["IN " + rate, b].filter(Boolean).join(" / ")}
      {s?.channels ? <span className="ch"> / {s.channels}ch</span> : null}
    </>
  );
}

export function fmtXruns(n: number): string {
  if (n > 99999) return "99999+ xruns";
  return `${n} ${n === 1 ? "xrun" : "xruns"}`;
}

function Badge() {
  const status = useApp((s) => s.status);
  const streams = useApp((s) => s.streams);
  const [open, setOpen] = useState(false);
  const wrap = useRef<HTMLSpanElement>(null);
  const pop = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (!open) return;
    const off = (e: MouseEvent) => !wrap.current?.contains(e.target as Node) && setOpen(false);
    const esc = (e: KeyboardEvent) => e.key === "Escape" && setOpen(false);
    document.addEventListener("mousedown", off);
    document.addEventListener("keydown", esc);
    return () => {
      document.removeEventListener("mousedown", off);
      document.removeEventListener("keydown", esc);
    };
  }, [open]);
  useLayoutEffect(() => {
    if (!open) return;
    const place = () => {
      const w = wrap.current;
      const p = pop.current;
      if (!w || !p) return;
      const pad = 8;
      const bx = w.getBoundingClientRect().left;
      const pw = p.offsetWidth;
      const vw = window.innerWidth;
      const x = Math.max(pad, Math.min(bx, vw - pad - pw));
      p.style.left = `${Math.round(x - bx)}px`;
    };
    place();
    window.addEventListener("resize", place);
    return () => window.removeEventListener("resize", place);
  }, [open]);
  const v = verdict(status?.passthrough, streams);
  const icon = v.kind === "ok" ? "✓" : v.kind === "proc" ? "◆" : v.kind === "warn" ? "!" : "–";
  const tip = [v.summary, ...v.reasons].join(" / ");
  return (
    <span className="badge-wrap" ref={wrap}>
      <button className={"badge " + v.kind} title={tip} aria-expanded={open} aria-haspopup="dialog" onClick={() => setOpen(!open)}>
        <span aria-hidden="true">{icon}</span> {v.label}
      </button>
      {open && (
        <div className="popover" ref={pop} role="dialog" aria-label="Output check">
          <p>
            <b>{v.label}.</b> {v.summary}
          </p>
          {v.reasons.length > 0 && (
            <ul>
              {v.reasons.map((r) => (
                <li key={r}>{r}</li>
              ))}
            </ul>
          )}
        </div>
      )}
    </span>
  );
}

export function latencyTip(status: Status): string {
  const { latency_ms: total, graph_rate: rate, quantum } = status;
  const filter = Math.max(0, status.filter_latency_ms ?? 0);
  const full = status.dsp_enabled && status.active_sink === "dsp";
  const speed = status.varispeed?.active ? status.varispeed.speed : 1;
  const scale = speed > 0 ? speed : 1;
  const stems = full ? (status.stems?.latency_ms ?? 0) / scale : 0;
  const alignment = full ? (status.outputs?.alignment_ms ?? 0) / scale : 0;
  const output = Math.max(0, total - filter - stems - alignment);
  const lines = [`Engine total · ${fmtMs(total)}`, `Output queue ≈ ${fmtMs(output)}`];
  if (status.alsa_buffer && status.output_rate > 0) {
    const { period_frames: period, buffer_frames: buffer } = status.alsa_buffer;
    lines.push(`Device period · ${period} frames / ${(period * 1000 / status.output_rate).toFixed(1)} ms`);
    lines.push(`Device buffer · ${buffer} frames capacity (${(buffer / period).toFixed(1)} periods)`);
  }
  if (stems > 0) lines.push(`Stems ≈ ${fmtMs(stems)}`);
  if (alignment > 0) lines.push(`Output alignment ≈ ${fmtMs(alignment)}`);
  lines.push(`Processing and filter buffers · ${fmtMs(filter)}`);
  if (rate > 0 && quantum > 0) lines.push(`One cycle · ${quantum} frames (${(1000 * quantum / rate).toFixed(1)} ms)`);
  return lines.join("\n");
}

function stateTextOf(status: Status): string {
  return status.pipewire_reconnecting ? "Waiting for PipeWire" : status.waiting_for_device ? "Waiting for device" : STATE_TEXT[status.state];
}

function ledOf(status: Status): string {
  return status.pipewire_reconnecting || status.waiting_for_device ? "warn" : LED[status.state];
}

const METERS_HIDDEN_TIP = "Different settings show different peaks, so the level meters are hidden while a blind test runs.";

/** Everything the status bar shows; the wide footer and the narrow layouts' sheet both use it. */
const BROWSER_OUTPUT_TIP = "The browser mixes audio before it reaches the output device, so the output is not bit-perfect.";

function StatusItems({ status }: { status: Status }) {
  const np = useApp((s) => s.nowPlaying);
  const streams = useApp((s) => s.streams);
  const browser = isEngineUi(useApp((s) => s.transport));
  const feeding = streams.filter((s) => status.active_sink && s.sink === status.active_sink);
  const src = feeding[0];
  const npText = np && (np.title || np.artist) ? [np.player.replace(/^org\.mpris\.MediaPlayer2\./, "").replace(/^\w/, (c) => c.toUpperCase()), [np.artist, np.title].filter(Boolean).join(" / ")].join(" / ") : null;
  const load = Math.round(status.dsp_load * 100);
  return (
    <>
      <span className="state">
        <span className={"led " + ledOf(status)} />
        <span>{stateTextOf(status)}</span>
      </span>
      {npText && (
        <span className="np" title={npText}>
          {npText}
        </span>
      )}
      <span className="path" aria-label="Rate path">
        <span className="pill">{sourceText(src, np?.native_bits ?? null, status.graph_rate)}</span>
        {isResampling(status.rate_ratio) && (
          <>
            <span aria-hidden="true">→</span>
            <span className="pill ratio">{rateRatioText(status.rate_ratio)}</span>
          </>
        )}
        <span aria-hidden="true">→</span>
        <span className="pill">
          OUT {fmtRateShort(status.output_rate || status.graph_rate)}
          {status.format ? " / " + fmtSampleFormat(status.format) : ""}
        </span>
      </span>
      {browser ? (
        <span className="badge warn" title={BROWSER_OUTPUT_TIP}>
          <span aria-hidden="true">!</span> Browser output, not bit-perfect
        </span>
      ) : (
        <Badge />
      )}
      <span className="stats">
        <span
          className="stat-load"
          title={`DSP load: the share of each audio period's time budget spent on processing (${load}%). Near 100% the engine cannot keep up and drops out.`}
        >
          DSP {load}%
        </span>
        <span className="stat-sep" aria-hidden="true"></span>
        <span
          className="stat-xruns"
          title="xruns: buffer underruns since the engine started. Each one is an audible dropout or click."
        >
          {fmtXruns(status.xruns)}
        </span>
        <span className="stat-sep stat-latency-sep" aria-hidden="true"></span>
        <span className="stat-latency" title={latencyTip(status)}>
          {fmtMs(status.latency_ms)}
        </span>
      </span>
      {status.error && !status.waiting_for_device && (
        <span className="stats status-err" role="status" title={status.error}>
          {status.error}
        </span>
      )}
      {status.ab?.blind ? (
        <span className="stats meters-hidden" title={METERS_HIDDEN_TIP}>
          Meters hidden: blind test
        </span>
      ) : (
        <Meters />
      )}
    </>
  );
}

/** While the limiter runs, the meter bars yield room to the gain-reduction readout. */
function useLimiting() {
  return useApp((s) => !!s.config?.dsp_enabled && (s.config?.chain.limiter?.mode ?? "off") !== "off");
}

/** The wide layout's status bar. */
export function StatusBar() {
  const status = useApp((s) => s.status);
  // While the limiter runs, the meter bars yield room to the gain-reduction
  // readout at narrow widths so the now-playing text stays visible.
  const limiting = useLimiting();
  if (!status) return <footer className="status" aria-label="Engine status" />;
  return (
    <footer className={"status" + (limiting ? " limiting" : "")} aria-label="Engine status">
      <StatusItems status={status} />
    </footer>
  );
}

/**
 * The compact and medium layouts' status: one row with the state, a short
 * rate path, DSP or Bypass, a small meter and any warning or clip. A tap
 * opens the full status as a sheet (`StatusSheet`). The medium row also
 * keeps the now playing text and the DSP load and xruns.
 */
export function StatusRow({ open, onOpen, buttonRef }: { open: boolean; onOpen: () => void; buttonRef: React.RefObject<HTMLButtonElement | null> }) {
  const status = useApp((s) => s.status);
  const np = useApp((s) => s.nowPlaying);
  const streams = useApp((s) => s.streams);
  const dsp = useApp((s) => (s.config ? s.config.dsp_enabled : true));
  const browser = isEngineUi(useApp((s) => s.transport));
  const limiting = useLimiting();
  if (!status) return <footer className="status status-row" aria-label="Engine status" />;
  const npText = np && (np.title || np.artist) ? [np.artist, np.title].filter(Boolean).join(" / ") : null;
  const proc = status.active_sink === "direct" ? "Direct" : dsp ? "DSP" : "Bypass";
  const v = browser ? null : verdict(status.passthrough, streams);
  const error = !!status.error && !status.waiting_for_device;
  const warn = error || v?.kind === "warn";
  const rate = fmtRateShort(status.graph_rate);
  const out = fmtRateShort(status.output_rate || status.graph_rate);
  const pathText = rate === out ? rate : `${rate} → ${out}`;
  const load = Math.round(status.dsp_load * 100);
  // A tap anywhere on the row opens the sheet, except on its own buttons
  // (the clip lights reset their count).
  const onRowClick = (e: React.MouseEvent<HTMLElement>) => {
    if (!(e.target as HTMLElement).closest("button")) onOpen();
  };
  return (
    <footer className={"status status-row" + (limiting ? " limiting" : "")} aria-label="Engine status" onClick={onRowClick}>
      <button
        ref={buttonRef}
        type="button"
        className="status-open"
        aria-haspopup="dialog"
        aria-expanded={open}
        aria-controls="status-sheet"
        title="Show the full status and meters"
        onClick={onOpen}
      >
        <span className="state">
          <span className={"led " + ledOf(status)} />
          <span className="state-text">{stateTextOf(status)}</span>
        </span>
        {npText && <span className="np row-np">{npText}</span>}
        <span className="row-path mono" aria-label={`Rate path ${pathText}`}>
          {pathText}
        </span>
        <span className={"row-proc" + (proc === "DSP" ? "" : " off")}>{proc}</span>
        {browser && <span className="row-browser" title={BROWSER_OUTPUT_TIP}>Browser output, not bit-perfect</span>}
        <span className="row-stats mono">
          DSP {load}% / {fmtXruns(status.xruns)}
        </span>
        {warn && (
          <span className="row-warn" title={error ? status.error! : v?.summary} aria-label={error ? "Engine error" : "Output warning"}>
            !
          </span>
        )}
      </button>
      {status.ab?.blind ? (
        <span className="row-hidden" title={METERS_HIDDEN_TIP}>
          Meters hidden
        </span>
      ) : (
        !open && <Meters />
      )}
    </footer>
  );
}

/** The full status as a bottom sheet: Escape or Close shut it, and the focus goes back to the row. */
export function StatusSheet({ onClose }: { onClose: () => void }) {
  const status = useApp((s) => s.status);
  const close = useRef<HTMLButtonElement>(null);
  const done = useRef(onClose);
  done.current = onClose;
  useEffect(() => {
    close.current?.focus();
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape" || e.defaultPrevented) return;
      // An open popover inside the sheet takes this Escape for itself.
      if (document.querySelector("#status-sheet .popover")) return;
      e.preventDefault();
      done.current();
    };
    document.addEventListener("keydown", onKey);
    return () => document.removeEventListener("keydown", onKey);
  }, []);
  return (
    <>
      <div className="sheet-backdrop" aria-hidden="true" onClick={onClose} />
      <div className="status-sheet" id="status-sheet" role="dialog" aria-modal="true" aria-labelledby="status-sheet-title">
        <div className="sheet-head">
          <h2 id="status-sheet-title">Engine status</h2>
          <button ref={close} type="button" className="icon-btn" aria-label="Close status" onClick={onClose}>
            <Close />
          </button>
        </div>
        <div className="sheet-body">{status ? <StatusItems status={status} /> : <span className="state">No status yet</span>}</div>
      </div>
    </>
  );
}
