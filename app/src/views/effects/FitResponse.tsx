import { useEffect, useState } from "react";
import type { SpeakerResponse, Transport } from "../../api/transport";
import type { ChainConfig } from "../../api/types";
import { StepSlider } from "../../components/StepSlider";
import { NumField } from "../../components/StageParts";
import { store } from "../../store/store";
import { MiniPlot } from "../../components/MiniPlot";
import { Seg } from "../../components/Seg";
import { errorText } from "../../store/shared";

type View = "level" | "phase" | "difference";

export function fitCurves(data: SpeakerResponse, mode: View) {
  const [left, right] = data.phase;
  if (mode === "difference") {
    const db = left.map((l, i) => {
      const r = right[i];
      return l == null || r == null ? NaN : ((l - r + 540) % 360) - 180;
    });
    return [{ label: "L − R", colour: "var(--accent)", db, wrapAt: 180 }];
  }
  return ["Left", "Right"].map((label, i) => ({
    label, colour: i ? "var(--ch-r)" : "var(--ch-l)", dash: !!i,
    db: mode === "level" ? data.db[i] : data.phase[i].map(v => v ?? NaN),
    wrapAt: mode === "level" ? undefined : 180,
  }));
}

type Model = NonNullable<ChainConfig["speaker"]>;

function DriverLevels({ speaker, twoWay }: { speaker: Model; twoWay: boolean }) {
  const edit = (gains: Pick<Model, "woofer_db" | "tweeter_db">) => store().editSpeaker(speaker.path, gains);
  return <div className="row">
    {([["woofer_db", "Woofer"], ["tweeter_db", "Tweeter"]] as const).map(([key, title]) => {
      if (key === "tweeter_db" && !twoWay) return null;
      const name = twoWay ? title : "Driver";
      const value = speaker[key] ?? 0;
      return <div className="row" key={key}>
        <span className="k">{name}</span>
        <StepSlider className="gain" value={value} label={name + " gain"}
          range={{ min: -24, max: 6, step: 0.5 }} format={v => v + " dB"}
          onCommit={v => edit({ [key]: v })} />
        <NumField label={name + " level"} value={value} unit="dB"
          check={v => v != null && v >= -24 && v <= 6 ? null : "Enter −24 to +6 dB."}
          onCommit={v => v != null && edit({ [key]: v })} />
      </div>;
    })}
    <button className="link-btn" disabled={!speaker.woofer_db && !speaker.tweeter_db}
      onClick={() => void edit({ woofer_db: 0, tweeter_db: 0 })}>Reset drivers</button>
  </div>;
}

export function FitResponse({ speaker, transport }: { speaker: Model; transport: Transport }) {
  const { path, woofer_db = 0, tweeter_db = 0 } = speaker;
  const [mode, setMode] = useState<View>("level");
  const [level, setLevel] = useState(-60);
  const [refresh, setRefresh] = useState(0);
  const [result, setResult] = useState<SpeakerResponse | string>();
  useEffect(() => {
    let stale = false;
    setResult(last => typeof last === "string" ? undefined : last);
    transport.speakerResponse?.(path, level, [woofer_db, tweeter_db]).then(
      response => { if (!stale) setResult(response); },
      error => { if (!stale) setResult(errorText(error)); },
    );
    return () => { stale = true; };
  }, [path, level, transport, refresh, woofer_db, tweeter_db]);
  const data = typeof result === "object" ? result : null;
  return <section className="panel stack-rows" aria-label="Fitted model response">
    <div className="row">
      <h2>Model response</h2>
      <Seg<View> label="Speaker response" value={mode} onChange={setMode}
        options={[["level", "Magnitude"], ["phase", "Phase"], ["difference", "L − R phase"]]} />
      <label>Impulse <select className="plain" value={level} disabled={!result}
        title="Relative to model peak, before monitor trim. No sound plays."
        onChange={e => setLevel(Number(e.target.value))}>
        {[-60, -24, -12, 0].map(db => <option key={db} value={db}>{db} dB</option>)}
      </select></label>
      <button className="link-btn" disabled={!result} onClick={() => setRefresh(v => v + 1)}>Refresh</button>
    </div>
    {data ? <>
      <DriverLevels speaker={speaker} twoWay={data.two_way} />
      <MiniPlot label={mode === "level" ? "Relative magnitude in dB" : "Phase in degrees"}
        height={222} fMin={data.hz[0]} fMax={data.hz[data.hz.length - 1]}
        freqs={data.hz} curves={fitCurves(data, mode)}
        {...(mode === "level" ? { yMin: -60, yMax: 0, yStep: 10 } : { yMin: -180, yMax: 180, yStep: 60 })} />
      <div className="hint">
        {data.two_way ? "Two-way" : "Single driver"} · {data.room_taps[0] ? "Room included" : "Direct"}
        {data.compensated && " · Roomcal"} · {mode === "level" ? "dB relative to peak" : "Degrees, 128-frame model delay removed"}
      </div>
    </> : <div role="status">{typeof result === "string" ? result : "Calculating response…"}</div>}
  </section>;
}
