import { useApp } from "../store/store";
import { workerCodec, bitrateError, CODECS, CODEC_KINDS, type CodecChoice } from "../lib/liveCodec";
import { NumField } from "./StageParts";
import { ValueSlider } from "./ValueSlider";

export function CodecOptions() {
  const workers = useApp(s => s.status?.codec_workers ?? false);
  return CODEC_KINDS.map(kind => {
    const unavailable = !workers && workerCodec(kind);
    return <option key={kind} value={kind} disabled={unavailable}>
      {CODECS[kind].name}{unavailable ? " · Desktop bundle" : ""}
    </option>;
  });
}

export function CodecBitrate({ choice: { kind, kbps }, disabled, onChange, onEnd }: {
  choice: CodecChoice;
  disabled: boolean;
  onChange: (kbps: number, mode?: "drag" | "commit") => void;
  /** A uses the stage slider. B commits a compact numeric field. */
  onEnd?: () => void;
}) {
  const spec = CODECS[kind];
  const label = `${onEnd ? "" : "B "}${spec.name} bitrate`;
  if ("rates" in spec) {
    if (spec.rates.length === 1) return <span className="hint">{kbps} kbps · fixed</span>;
    return <select className="plain" aria-label={label} disabled={disabled} value={kbps}
      onChange={(e) => onChange(Number(e.target.value))}>
      {spec.rates.map((v) => <option key={v} value={v}>{v} kbps</option>)}
    </select>;
  }
  if (!onEnd) return <NumField label={label} value={kbps} unit="kbps" digits={0} disabled={disabled}
    check={(v) => bitrateError(kind, v)} onCommit={(v) => { if (v !== null) onChange(v); }} />;
  return <ValueSlider id="codec-bitrate" label={label} value={kbps} min={spec.min} max={spec.max}
    step={1} disabled={disabled} format={(v) => `${v} kbps`} onChange={onChange} onEnd={onEnd} />;
}
