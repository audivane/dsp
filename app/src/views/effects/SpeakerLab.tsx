import { PhysicalExport } from "./PhysicalExport";
import { FitResponse } from "./FitResponse";
import { liveStages } from "../../lib/ab/liveStages";
import { StageComparison } from "../ab/LiveEditors";
import { Trash } from "../../components/Icons";
import { StageHead } from "../../components/StageParts";
import { StepSlider } from "../../components/StepSlider";
import { fileName } from "../../lib/chain";
import { withDefaultRate } from "../../lib/device/rates";
import { fmtDb } from "../../lib/format";
import { canEditSpeaker, doubleCorrection, speakerConflicts, speakerCorrection } from "../../lib/speaker";
import { store, useApp } from "../../store/store";
import { useFileEditor } from "../files/FileSession";
import { LibraryApply, OpenCompanion, useDesktopLibrary } from "./DesktopLibrary";

export function SpeakerLab() {
  const st = store();
  const transport = useApp((s) => s.transport);
  const config = useApp((s) => s.config);
  const fault = useApp((s) => s.status?.speaker_fault);
  const cal = useApp((s) => s.status?.calibration);
  const file = useFileEditor();
  const localLibrary = useDesktopLibrary(!file);
  const library = file ? file.library : localLibrary;
  if (!config || !canEditSpeaker(transport)) return null;

  const speaker = config.chain.speaker;
  const issues = speakerConflicts(config);
  const blocked = Object.values(issues).some(Boolean);
  const canLoad = !issues.followers && !issues.binaural;
  const live = liveStages(config);
  const follow = !issues.rate && !speaker?.enabled && !live.codec && !live.speaker && !config.rate.follow_source;
  const duplicate = doubleCorrection(config);
  const switchable = speaker && (speaker.enabled || (!blocked && !duplicate));
  return (
    <section className="view stack-rows" aria-labelledby="speaker-title">
      <StageHead id="speaker-title" title="Virtual speaker" on={!!speaker?.enabled}
        powerDisabled={speaker ? !switchable : !canLoad}
        powerTitle={!speaker ? "Choose a speaker model" : !switchable ? issues.rate ?? "Check playback settings" : undefined}
        onPower={speaker ? () => void st.editSpeaker(speaker.path, { enabled: !speaker.enabled }) : () => void st.loadSpeaker()}>
        {library?.speakerLab && <OpenCompanion app="speakerLab" label="Open Speaker Lab" />}
      </StageHead>
      <section className="panel ir-list speaker-lab" aria-label="Speaker Lab">
        <div className="ir-card">
          <div style={{ minWidth: 0 }}>
            <div className="n" title={speaker?.path}>{speaker ? fileName(speaker.path) : "Speaker Lab model"}</div>
            <div className="m">{speaker ? speakerCorrection(config, cal) : "Load a native model for 48 kHz stereo playback."}</div>
          </div>
          <div className="speaker-actions">
            <button className="btn" aria-label={speaker ? "Replace Speaker Lab export" : "Load Speaker Lab export"}
              disabled={!canLoad} onClick={() => void st.loadSpeaker()}>
              {speaker ? "Replace…" : "Load…"}
            </button>
            {speaker && (
              <button className="icon-btn" aria-label="Remove Speaker Lab export" title="Remove" onClick={() => void st.editSpeaker(speaker.path, null)}>
                <Trash />
              </button>
            )}
          </div>
        </div>
        {!!library?.speaker.length && (
          <div className="row">
            <LibraryApply label="Speaker Lab library" paths={library.speaker} action={issues.rate ? "Load inactive" : "Apply speaker"}
              disabled={!canLoad} apply={(path) => st.loadSpeaker(path)} />
          </div>
        )}
        {fault && <div className="notice warn" role="alert">
          {fault}
          {speaker?.enabled && <button className="btn small" onClick={() => void st.editSpeaker(speaker.path, {})}>Reload model</button>}
        </div>}
        {(blocked || follow || duplicate) && (
          <div className="speaker-setup">
            {issues.rate && <span className="hint">Models use a 48 kHz clock. You can load one now and enable it after switching. Changing rates can briefly interrupt playback.</span>}
            {issues.rate && <button className="btn" onClick={() => void st.editRate((r) => withDefaultRate({ ...r, follow_source: false }, 48000))}>Set fixed 48 kHz</button>}
            {follow && (
              <button className="btn" onClick={() => void st.editRate((r) => ({ ...r, follow_source: true }))}>Follow source rate</button>
            )}
            {issues.followers && <button className="link-btn" onClick={() => st.setView("device")}>Manage followers in Device</button>}
            {issues.binaural && <span className="hint">{issues.binaural}</span>}
            {duplicate && <span className="hint">Turn off room calibration before enabling this model. It already includes correction.</span>}
          </div>
        )}
        {speaker && (
          <div className="speaker-levels" key={speaker.path}>
            {(["drive_db", "trim_db"] as const).map((field) => {
              const label = field === "drive_db" ? "Drive" : "Trim";
              return (
                <div key={field} className="fact">
                  <div className="k">{label}</div>
                  <StepSlider className="gain" value={speaker[field]} label={`Speaker ${label.toLowerCase()}`}
                    range={{ min: field === "drive_db" ? -36 : -60, max: 0, step: 0.5 }}
                    format={(v) => `${fmtDb(v)} dB`} showValue onCommit={(v) => st.editSpeaker(speaker.path, { [field]: v })} />
                </div>
              );
            })}
          </div>
        )}
      </section>
      {speaker && st.transport.speakerResponse && <FitResponse key={speaker.path} speaker={speaker} transport={st.transport} />}
      <StageComparison stage="speaker" />
      {file && <PhysicalExport key={file.track?.digest} file={file} />}
      <div className="panel">
        <div className="row">
          <button className="link-btn" onClick={() => st.setView("crossfeed", "binaural")}>Binaural in Stereo image</button>
          <span className="hint">For headphones, turn off the virtual speaker and use a measured response.</span>
        </div>
        <div className="row">
          <button className="link-btn" onClick={() => st.setView("conv")}>Roomcal in Convolution</button>
          <span className="hint">{speaker?.compensated ? "This model already includes neutral room correction." : "Correct the playback speakers after EQ with a neutral calibration."}</span>
        </div>
      </div>
    </section>
  );
}
