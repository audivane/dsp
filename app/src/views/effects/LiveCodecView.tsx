import { liveStages } from "../../lib/ab/liveStages";
import { StageComparison } from "../ab/LiveEditors";
import { InlineError, MissingNotice, StageHead, useStageMissing } from "../../components/StageParts";
import { CodecBitrate, CodecOptions } from "../../components/CodecFields";
import type { LiveCodec } from "../../api/types";
import { withDefaultRate } from "../../lib/device/rates";
import { isEngineUi } from "../../lib/engineUi";
import { chooseCodec, codecConflicts, codecDelayFrames, workerCodec } from "../../lib/liveCodec";
import { CodecChain } from "../files/Controls";
import { useFileEditor } from "../files/FileSession";
import { store, useApp } from "../../store/store";

export function LiveCodecView() {
  const st = store();
  const file = useFileEditor();
  const config = useApp((s) => s.config);
  const player = useApp((s) => isEngineUi(s.transport));
  const fault = useApp((s) => s.status?.codec_fault);
  const draft = useApp((s) => s.stageDrafts.opus);
  const missing = useStageMissing("opus");
  if (!config) return null;

  const codec = draft === undefined ? config.chain.codec : draft;
  const choice = chooseCodec(codec?.kind ?? "opus", codec);
  const estimated = workerCodec(choice.kind);
  const delayMs = Number((codecDelayFrames(choice, config.quantum) / 48).toFixed(2));
  const on = !!codec?.enabled;
  const issues = codecConflicts(config, player);
  const canToggle = !missing && (on || !Object.values(issues).some(Boolean));
  const live = liveStages(config);
  const follow = !player && !issues.rate && !on && !config.rate.follow_source && !live.speaker && !live.codec;
  return (
    <section className="view stack-rows" aria-labelledby="opus-title">
      <StageHead id="opus-title" title="Codec" part={missing ? undefined : "output"} on={on}
        powerDisabled={!canToggle} onPower={() => st.setStageEnabled("opus", !on)} />
      {missing && <MissingNotice id="opus" />}
      {fault && <p className="notice warn" role="alert">{fault}</p>}
      <div className="panel">
        <div className="row">
          <select className="plain" aria-label="Codec in A" disabled={missing} value={choice.kind}
            onChange={({ target: { value } }) => st.editStage("opus", (c) => ({
              enabled: c?.enabled ?? false, ...chooseCodec(value as LiveCodec, c),
            }))}>
            <CodecOptions />
          </select>
          <span className="hint" title={estimated ? "Based on the requested buffer. The actual device period can vary." : undefined}>
            48 kHz stereo · {delayMs} ms {estimated ? "estimated delay" : "delay"}
          </span>
        </div>
        <div className="row">
          <span className="k">Bitrate</span>
          <CodecBitrate key={choice.kind} choice={choice} disabled={missing}
            onChange={(kbps, mode) => st.editStage("opus", (c) => ({ enabled: c?.enabled ?? false, kind: choice.kind, kbps }), mode)}
            onEnd={() => st.endStageDrag("opus")} />
        </div>
        {!missing && (Object.values(issues).some(Boolean) || follow) && (
          <div className="row">
            {issues.rate && player && <button className="btn" onClick={() => st.toggleAllowedRate(48000)}>Allow 48 kHz</button>}
            {issues.rate && !player && <button className="btn" onClick={() => void st.editRate((r) => withDefaultRate({ ...r, follow_source: false }, 48000))}>Set fixed 48 kHz</button>}
            {follow && <button className="btn" onClick={() => void st.editRate((r) => ({ ...r, follow_source: true }))}>Follow source rate</button>}
            {issues.followers && <button className="link-btn" onClick={() => st.setView("device")}>Manage followers in Device</button>}
          </div>
        )}
        <InlineError slot="opus" />
      </div>
      <StageComparison stage="codec" />
      {file && <fieldset className="panel file-options" disabled={!!file.busy}>
        <div className="row">
          <h2>File preprocessing</h2>
          <span className="hint">{file.track?.name ?? "Open a track in Files to add codec stages."}</span>
        </div>
        {file.track && <>
          <CodecChain stages={file.options.stages ?? []} codecs={file.track.codecs}
            onChange={(stages) => file.update({ stages: stages.length ? stages : undefined })} />
          <span className="hint">{file.options.mode === "original" ? "Original bypasses file effects."
            : "Up to two stages after DSP. Exports stereo audio at 48 kHz."}</span>
        </>}
      </fieldset>}
    </section>
  );
}
