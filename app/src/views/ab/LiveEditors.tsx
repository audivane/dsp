import type { ChainConfig, LiveCodec } from "../../api/types";
import { NumField } from "../../components/StageParts";
import { playingSel, type CustomSel } from "../../lib/ab/abCustom";
import { fileName } from "../../lib/chain";
import { CodecBitrate, CodecOptions } from "../../components/CodecFields";
import { chooseCodec, codecChoice } from "../../lib/liveCodec";
import { errorText } from "../../store/shared";
import { store, useApp } from "../../store/store";
import { useDesktopLibrary } from "../effects/DesktopLibrary";

type Stage = "codec" | "speaker";
type Props = {
  stage: Stage;
  a: ChainConfig;
  sel: CustomSel;
  disabled: boolean;
  change: (update: Pick<CustomSel, Stage>) => void;
};

export function LiveEditor({ stage, a, sel, disabled, change }: Props) {
  const st = store();
  const library = useDesktopLibrary(stage === "speaker");
  const follow = <><option value="">Follow A</option><option value="off">Off</option></>;
  if (stage === "codec") {
    const choice = sel.codec == null ? sel.codec : codecChoice(sel.codec);
    return <span className="ab-out">
      <select className="plain" aria-label="Codec in B" disabled={disabled}
        value={choice === null ? "off" : choice?.kind ?? ""}
        onChange={({ target: { value } }) => change({ codec: !value ? undefined : value === "off" ? null : chooseCodec(value as LiveCodec, a.codec) })}>
        {follow}
        <CodecOptions />
      </select>
      {choice && <CodecBitrate key={choice.kind} choice={choice} disabled={disabled}
        onChange={(kbps) => change({ codec: { ...choice, kbps } })} />}
    </span>;
  }

  const model = sel.speaker;
  const paths = new Set(library?.speaker);
  if (a.speaker) paths.add(a.speaker.path);
  if (model) paths.add(model.path);
  const choose = (path: string) => {
    const levels = model ?? a.speaker;
    change({ speaker: { path, drive_db: levels?.drive_db ?? -6, trim_db: levels?.trim_db ?? -24 } });
  };
  async function browse() {
    try {
      const path = await st.transport.pickSpeaker?.();
      if (path) choose(path);
    } catch (e) {
      st.toast(errorText(e), "error");
    }
  }
  return <span className="ab-out">
    <select className="plain" aria-label="Virtual speaker in B" disabled={disabled} title={model?.path}
      value={model === undefined ? "" : model === null ? "off" : model.path}
      onChange={({ target: { value } }) => !value || value === "off" ? change({ speaker: value ? null : undefined }) : choose(value)}>
      {follow}
      {[...paths].map((path) => <option key={path} value={path} title={path}>{fileName(path)}</option>)}
    </select>
    <button type="button" className="btn small" disabled={disabled} onClick={() => void browse()}>Browse for B…</button>
    {model && ([["drive_db", "Drive", -36, 0], ["trim_db", "Trim", -60, 0],
      ["woofer_db", "Woofer", -24, 6], ["tweeter_db", "Tweeter", -24, 6]] as const).map(([key, name, min, max]) => {
      return <span className="ab-out" key={key}>{name}
        <NumField label={`B speaker ${name.toLowerCase()}`} value={model[key] ?? 0} unit="dB" disabled={disabled}
          check={(v) => v != null && v >= min && v <= max ? null : `Enter ${min} to ${max} dB.`}
          onCommit={(v) => v != null && change({ speaker: { ...model, [key]: v } })} />
      </span>;
    })}
  </span>;
}

export function StageComparison({ stage }: { stage: Stage }) {
  const st = store();
  const cfg = useApp((s) => s.config);
  const draft = useApp((s) => s.abCustomSel);
  const systems = useApp((s) => s.harmonicsSystems);
  const disabled = useApp((s) => s.blindRun?.phase === "running");
  if (!cfg) return null;
  const sel = draft ?? playingSel(cfg.chain, cfg.ab, systems ?? [], st.compareMemory());
  return <div className="panel">
    <div className="row">
      <h2>Compare in B</h2>
      <LiveEditor stage={stage} a={cfg.chain} sel={sel} disabled={disabled}
        change={(patch) => st.setAbCustomSel({ ...sel, ...patch })} />
      <button type="button" className="btn small" disabled={disabled} onClick={() => st.setView("ab")}>Review in A/B compare</button>
    </div>
    {draft && <p className="hint">Draft only. Apply in A/B compare to hear the changes.</p>}
  </div>;
}
