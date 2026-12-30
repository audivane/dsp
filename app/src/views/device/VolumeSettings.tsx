// Volume settings (not the level): the ceiling, what the desktop slider
// does, the guard against apps getting louder, and (Linux) each DAC's own
// hardware level. The volume is digital; the engine never writes a DAC's
// mixer, only the hardware slider here does.
// Written with get_config + set_config, like `avdsp ctl volume`, with the level,
// balance and mute left out: those stay with the top bar's guarded writes.
// Each box checks the engine's bounds before anything is sent.

import type { BlockedVolumeChange, GuardMode, SinkVolumePolicy, VolumeConfig } from "../../api/types";
import { fmtDb, fmtInt } from "../../lib/format";
import { windowsEngine } from "../../lib/device/windowsEngine";
import { windowsDriverMissing } from "../../lib/device/windowsDriver";
import { hardwareMuteText, volumeFieldProblem } from "../../lib/volume/volumeSettings";
import { store, useApp } from "../../store/store";
import { Seg } from "../../components/Seg";
import { InlineError, NumField } from "../../components/StageParts";
import { HardwareVolumeRows } from "./HardwareVolume";
import { Hint } from "../../components/Hint";

const REASON: Record<string, string> = {
  locked: "held by the lock",
  capped: "capped",
  slewed: "slowed down",
  direct_bit_perfect: "kept at 100% on Direct",
};

function blockedText(b: BlockedVolumeChange): string {
  const src = b.source.kind === "stream" ? (b.source.app ?? `stream ${b.source.node}`) : b.source.kind === "sink" ? `the ${b.source.sink === "direct" ? "Direct" : "DSP"} sink` : "a control client";
  return `Last: ${src} asked for ${fmtDb(b.requested_db, 1)} dB, ${REASON[b.reason] ?? b.reason} at ${fmtDb(b.applied_db, 1)} dB.`;
}

/** Whether a ceiling change lets the volume go louder: raised, or cleared. */
export function ceilingRaised(old: number | null, next: number | null): boolean {
  if (old === null) return false;
  return next === null || next > old;
}

/** On the web gateway a paired phone is a full controller: raising or clearing the ceiling asks first. */
function confirmCeiling(old: number | null, next: number | null, web: boolean, ask: (q: string) => boolean = (q) => window.confirm(q)): boolean {
  if (!web || !ceilingRaised(old, next)) return true;
  return ask(
    next === null
      ? "Remove the volume ceiling? The volume can then go to full scale, which can be very loud."
      : `Raise the volume ceiling to ${fmtDb(next, 1)} dB? The volume can then go louder than before.`,
  );
}

export function VolumeSettings() {
  const st = store();
  const vol = useApp((s) => s.config?.volume ?? null);
  const status = useApp((s) => s.status?.volume ?? null);
  // The limited Windows version has no Audivane endpoints to follow.
  const noEndpoints = useApp((s) => windowsDriverMissing(s.status));
  const supported = useApp((s) => s.stageCaps.volumeSettings !== false);
  // Windows endpoint volume wording, and no ALSA mixer rows, on any Windows engine.
  const win = useApp((s) => windowsEngine(s.status));
  const web = useApp((s) => s.transport === "web");
  // An engine older than the volume guard sends no `guard`: nothing here can be set.
  if (!vol || !supported || !vol.guard) {
    return (
      <div className="panel vol-panel">
        <h2>Volume</h2>
        <p className="lede">This engine version cannot change the volume settings. Update the engine to use them.</p>
      </div>
    );
  }
  const set = (fn: (v: VolumeConfig) => VolumeConfig) => void st.setVolumeSettings(fn);
  const g = vol.guard;
  const noRiseLimit = g.max_rise_db_per_s === 0;
  return (
    <div className="panel vol-panel" aria-labelledby="vol-title">
      <h2 id="vol-title">Volume</h2>
      {hardwareMuteText(status) && (
        <p className="hint" role="status">
          {hardwareMuteText(status)}
        </p>
      )}
      <div className="row">
        <Hint as="label" className="k" htmlFor="vol-ceiling" text="The loudest the master volume can ever go, −120 to 0 dB, from any source (this app, the desktop, the command line). Empty: no ceiling." name="About Ceiling">
          Ceiling
        </Hint>
        <NumField id="vol-ceiling" label="Volume ceiling in dB" value={vol.max_volume_db} unit="dB" placeholder="none" check={(v) => volumeFieldProblem("ceiling", v)} onCommit={(v) => confirmCeiling(vol.max_volume_db, v, web) && set((x) => ({ ...x, max_volume_db: v }))} />
      </div>
      {!noEndpoints && <div className="row">
        <Hint className="k" text={win ? "How Windows endpoint volume controls Audivane." : "What the desktop volume slider (and media keys, pavucontrol) does on the Audivane outputs."} name="About Desktop slider">
          Desktop slider
        </Hint>
        <Seg<SinkVolumePolicy>
          label="Desktop volume slider"
          value={vol.sink_volume}
          onChange={(sink_volume) => set((v) => ({ ...v, sink_volume }))}
          options={win ? [
            ["follow", "Controls Audivane", "Both Windows Audivane sliders control the same volume and mute. The volume ceiling and guard apply to both."],
            ["ignore", "Off", "The Windows Audivane sliders have no effect. Audivane's own volume controls and shortcuts remain available."],
          ] : [
            ["follow", "Controls Audivane", "The desktop slider moves Audivane's volume (with the ceiling and guard), and PipeWire passes the audio untouched."],
            ["ignore", "Left to PipeWire", "The desktop slider scales the audio inside PipeWire, before Audivane sees it. Below 100% the output is not bit-perfect."],
          ]}
        />
      </div>}
      <div className="row">
        <Hint className="k" text="Protection against an app (or the desktop) suddenly getting louder while Audivane drives the DAC hot." name="About Guard">
          Guard
        </Hint>
        <Seg<GuardMode>
          label="Volume guard"
          value={g.mode}
          onChange={(mode) => set((v) => ({ ...v, guard: { ...v.guard, mode } }))}
          options={[
            ["off", "Off", "No protection."],
            ["lock", "Lock", "Apps cannot raise their own volume, and the desktop slider cannot move Audivane's at all. Apps can still turn down, and mute works."],
            ["limit", "Limit", "Rises are capped, and slowed to the rate below unless there is no rise limit; turning down passes at once."],
          ]}
        />
        <span className="blocked" title="Volume changes the guard or the ceiling blocked or reduced since the engine started">
          {fmtInt(status?.blocked ?? 0)} blocked
        </span>
      </div>
      {g.mode === "limit" && (
        <div className="row">
          <Hint as="label" className="k" htmlFor="vol-rise" text="The fastest a volume may rise, 0 to 1000 dB per second. 0 lets a rise through at once (only the caps apply)." name="About Max rise">
            Max rise
          </Hint>
          <NumField
            id="vol-rise"
            label="Maximum rise in dB per second"
            value={g.max_rise_db_per_s}
            unit="dB/s"
            disabled={noRiseLimit}
            title={noRiseLimit ? "No rise limit: rises are not slowed, only capped. Untick the box to set a rate." : undefined}
            check={(v) => volumeFieldProblem("rise", v)}
            onCommit={(v) => v !== null && void st.setGuardRiseRate(v)}
          />
          <label
            className="ups-check"
            title="Rises go straight to the requested level, still capped by the ceiling and the app stream cap (max rise 0 dB/s: only the cap). This also stops the desktop slider stepping while a rise is slowed down. Turning it off restores the last rate (6 dB/s if none)."
          >
            <input type="checkbox" checked={noRiseLimit} onChange={(e) => void st.setGuardRiseLimit(!e.target.checked)} />
            <span>No rise limit (only the cap)</span>
          </label>
          <Hint as="label" className="k" htmlFor="vol-stream" text="The loudest an app's own stream volume may be set to, −120 to 0 dB (0 dB = 100%). Empty: 100%." name="About App stream cap">
            App stream cap
          </Hint>
          <NumField
            id="vol-stream"
            label="App stream volume cap in dB"
            value={g.stream_max_db}
            unit="dB"
            placeholder="100%"
            check={(v) => volumeFieldProblem("stream", v)}
            onCommit={(v) => set((x) => ({ ...x, guard: { ...x.guard, stream_max_db: v } }))}
          />
        </div>
      )}
      {status?.last_blocked && <p className="blocked">{blockedText(status.last_blocked)}</p>}
      {!win && <HardwareVolumeRows />}
      <InlineError slot="volume" />
    </div>
  );
}
