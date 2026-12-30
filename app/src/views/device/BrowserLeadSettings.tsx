// Device -> Browser audio lead: Live, Safe or Render ahead (browser engine
// only; the setting is kept in browser storage and reapplied on reconnect).

import { Hint } from "../../components/Hint";
import { NumField } from "../../components/NumField";
import { Seg } from "../../components/Seg";
import {
  RENDER_AHEAD_MAX_MS,
  RENDER_AHEAD_MIN_MS,
  clampRenderAheadMs,
  type BrowserLeadMode,
} from "../../lib/browserLead";
import { parseNumber } from "../../lib/format";
import { store, useApp } from "../../store/store";
import { FoldPanel } from "./FoldPanel";

export function BrowserLeadSettings() {
  const st = store();
  const lead = useApp((s) => s.browserLead);
  return (
    <FoldPanel titleId="browser-lead-title" title="Browser audio buffering" className="browser-lead-panel">
      <div className="row">
        <Hint
          className="k"
          text="How far ahead the engine queues audio for the browser's AudioWorklet. Live starts with the lowest latency; Safe tolerates more jitter; Render ahead buffers a deep lead before playing, for slow devices and heavy processing. Changing it reopens the browser output."
          name="About Lead mode"
        >
          Lead mode
        </Hint>
        <Seg<BrowserLeadMode>
          label="Browser audio lead mode"
          value={lead.mode}
          onChange={(mode) => void st.setBrowserLead({ mode })}
          options={[
            ["live", "Live", "60 ms lead: lowest latency. Grows up to 120 ms after repeated dropouts."],
            ["safe", "Safe", "200 ms lead: for phones and after repeated underruns. Grows up to 250 ms."],
            ["render_ahead", "Render ahead", "Buffers seconds ahead before playback starts (up to 120 s, ring capped at 256 MB)."],
          ]}
        />
      </div>
      {lead.mode === "render_ahead" && (
        <div className="row">
          <Hint
            className="k"
            text="How far ahead the browser output ring renders before the worklet starts playing. Larger buffers tolerate slower than real-time processing; audio starts once the buffer fills."
            name="About Render ahead"
          >
            Render ahead
          </Hint>
          <NumField
            label="Render ahead"
            unit="s"
            value={lead.ms / 1000}
            format={(v) => (Number.isInteger(v) ? String(v) : v.toFixed(1))}
            parse={parseNumber}
            onCommit={(seconds) => void st.setBrowserLead({ ms: clampRenderAheadMs(seconds * 1000) })}
            step={1}
            min={RENDER_AHEAD_MIN_MS / 1000}
            max={RENDER_AHEAD_MAX_MS / 1000}
            title="Render-ahead lead in seconds (2 to 120)"
            className="chip"
          />
        </div>
      )}
      <p className="hint">Changing the lead reopens the browser audio output; playback resumes after a brief pause.</p>
    </FoldPanel>
  );
}
