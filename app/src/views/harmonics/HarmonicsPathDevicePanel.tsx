import { InstalledCircuit } from "./EditorPending";
import { useId, useState, type ReactNode } from "react";
import type { AmpGain, AmpProtection, HarmonicsClipDevice, CircuitSolverRate, HarmonicsPreset, HarmonicsLayer, HarmonicsVolumePosition, LoadRef, SeInputNetwork } from "../../api/generated";
import { FineSlider } from "../../components/FineSlider";
import { Seg } from "../../components/Seg";
import { InlineError } from "../../components/StageParts";
import { fmtDb } from "../../lib/format";
import { circuitFamilies, circuitFieldProblem, coupledInputCapacitance, coupledInputFields, electrodeFields, referenceCircuitDevice, type CircuitFamily, type CircuitField as Field, type StockCircuitModel } from "../../lib/harmonics/harmonicsCircuitAssembly";
import { amplifierInputImpedance, circuitLevel, DEFAULT_LINE_LOAD, networkStage, playingInputGainDb, stageNetwork, withPlayingInputGainDb, type Amplifier, type LoadBox } from "../../lib/harmonics/harmonicsDevices";
import { validateOutputStage } from "../../lib/harmonics/outputStage";
import { potOf, ROLE_NAME, slotRole, withDevicePot, type Pot } from "../../lib/harmonics/signalPath";
import { volumeTaper } from "../../lib/volume/taper";
import { stash } from "../../store/shared";
import { useApp } from "../../store/store";
import { ApproximationHeader, ApproximationPicker, fitRowTitle, HarmonicsApproximation, manuallyEdited, VOLUME_CHECK_HINT, volumeChecks } from "./HarmonicsApproximation";
import { rateForCircuit, SolverRateRow } from "./HarmonicsCircuit";
import { CircuitField, HarmonicsCircuitAssembly } from "./HarmonicsCircuitAssembly";
import { CircuitFitAccuracy, CircuitFitControls, fitStale, type useCircuitFit } from "./HarmonicsCircuitFit";
import { Row } from "./HarmonicsCircuitParts";
import { HarmonicsNumber } from "./HarmonicsNumber";
import { fmtCircuitResistor, LoadPicker } from "./HarmonicsOutputStage";
import { PanelHead, PotFields } from "./HarmonicsPathPanelParts";
import { HarmonicsPicker, pickerMatches } from "./HarmonicsPickers";
import { CustomCircuitImport } from "./custom/CustomCircuitImport";
import { CustomCircuitPanel, CustomJacks, CustomSolverRateRow } from "./custom/CustomCircuitPanel";
import { rememberImport } from "./custom/customCircuitStore";
import { EXAMPLE_DECKS, type ExampleDeck } from "./custom/exampleDecks";
import { isCustom, withCustomCircuit, type PathLoads } from "../../lib/harmonics/customCircuit";

type Mode = "drag" | "commit";
const TRIM_MIN_DB = -60;
const CUSTOM_FROM_FILE = "Custom circuit from a file";
const defaultInput: SeInputNetwork = { source_ohm: 1000, cap_uf: 1, leak_kohm: 100 };

const GAIN_TITLE = "This switch raises drive into every device after the volume control. With volume after Circuit Lab it raises drive from the source.";
const PROTECTION_TITLE =
  "Keeps the simulated amp out of clipping. With it on, a clean limiter's compression replaces the amp's own clipping (tube amps lose the soft clipping some listeners want). The volume bar marks where the amp starts to clip either way.";

/** What protection does at the volume now, in words. */
export function protectionText(mode: AmpProtection, fromDb: number | null | undefined, volume: number | null): string | null {
  if (mode === "off") return null;
  if (fromDb == null) return "Limiter on standby";
  const at = fmtDb(fromDb, 1);
  return volume !== null && volume > fromDb ? `Limiter active above ${at} dB` : `Limiter starts at ${at} dB`;
}

export function DevicePanel({
  device, name, dcBlock, position, presets, follows, amp, disabled, end, fit, measurement, probeInfo, firstCompression,
  blocked, cancelCurve, pickCurve, idBlocked, rename, setRate, setPosition, actions, connection, feeds, loads, set,
}: {
  device: Amplifier;
  measurement?: HarmonicsClipDevice;
  probeInfo: string;
  firstCompression?: string;
  name: string;
  dcBlock: boolean;
  position: HarmonicsVolumePosition;
  presets: HarmonicsPreset[];
  follows: boolean;
  amp?: {
    gain: AmpGain;
    protection: AmpProtection;
    fromDb: number | null | undefined;
    measured: boolean;
    controls: ReactNode;
    limiterReason?: string;
    setGain: (gain: AmpGain) => void;
    setProtection: (protection: AmpProtection) => void;
  };
  disabled: boolean;
  end: () => void;
  fit: {
    controller: ReturnType<typeof useCircuitFit>;
    solverRateHz?: number;
    isolated: boolean;
    load?: string;
  };
  blocked: (device: Amplifier) => string | undefined;
  cancelCurve: () => void;
  pickCurve: (layer: HarmonicsLayer) => Promise<boolean>;
  idBlocked: (id: string) => string | undefined;
  rename: (id: string) => void;
  setRate: (rate: CircuitSolverRate) => void;
  setPosition: (p: HarmonicsVolumePosition) => void;
  actions: ReactNode;
  connection?: Parameters<typeof SeriesResistor>[0];
  feeds: string;
  /** What this device drives, for importing a custom circuit. */
  loads?: PathLoads;
  set: (fn: (device: Amplifier) => Amplifier, mode?: Mode) => void;
}) {
  const [adding, setAdding] = useState<"approximation" | "circuit" | "custom" | CircuitFamily | { deck: ExampleDeck } | null>(null);
  const volume = useApp((s) => s.status?.volume?.volume_db ?? null);
  const { circuit, approximation, active_model } = device;
  const fitPending = !!device.id && fit.controller.pendingDevice === device.id;
  const staleFit = fitStale(fit.controller, device.id, approximation);
  const sourceOhm = approximation?.circuit_fit?.source_ohm ?? device.output.impedance_ohm;
  const os = approximation?.output_network && networkStage(approximation.output_network, sourceOhm);
  const circuitReason = blocked({ ...device, active_model: "circuit" });
  const custom = isCustom(circuit?.model) ? circuit.model : undefined;
  const approxReason = blocked({ ...device, active_model: "approximation" });
  const role = slotRole(device);
  const recording = role === "recording";
  const isVolume = position.kind === "device" && position.device === device.id;
  const pot = potOf(device.pot);
  const setPot = (next: Pot) => set((current) => withDevicePot(current, next));
  const settingsId = useId();
  const [settingsOpen, setSettingsOpen] = useState(() => stash("harm-device-settings") === "open");
  const editingCircuit = !!circuit && active_model === "circuit";
  const editError = useApp(s => s.stageErrors.harmonics);
  const protection = amp?.measured && !amp.limiterReason ? protectionText(amp.protection, amp.fromDb, volume) : null;

  const settings = <>
    {active_model === "circuit" && circuit && (
      <div className="pn-sub">
        {custom ? <CustomSolverRateRow rate={circuit.solver_rate ?? "standard"} disabled={disabled} onChange={setRate} />
          : <SolverRateRow rate={circuit.solver_rate ?? "standard"} kind={circuit.model.kind} targetHz={fit.solverRateHz} disabled={disabled} onChange={setRate} />}
      </div>
    )}
    <div className="pn-body">
      {!recording && (
        <div className="pn-col">
          <h3>Input trim</h3>
          {isVolume ? <>
            <div className="pn-f"><span className="k">Role</span><span className="val vol-role">Volume</span></div>
            <PotFields id={`pot-${device.id}`} pot={pot} disabled={disabled} onChange={setPot} />
            <button type="button" className="link-btn" disabled={disabled} onClick={() => setPosition({ kind: "digital" })}>Back to digital volume</button>
          </> : <>
            <div className="pn-f trim-row">
              <span className="k">Trim</span>
              <DbTrim id={`trim-${device.id}`} label={`Trim of ${name}`} value={device.trim_db ?? 0} disabled={disabled} end={end}
                onChange={(v, mode) => set((current) => {
                  const { trim_db: _t, ...rest } = current;
                  void _t;
                  return v === 0 ? rest : { ...rest, trim_db: v };
                }, mode)} />
            </div>
            <PotFields id={`pot-${device.id}`} pot={pot} disabled={disabled} onChange={setPot} />
            {device.id && <button type="button" className="link-btn" disabled={disabled} onClick={() => setPosition({ kind: "device", device: device.id! })}>Use for volume</button>}
          </>}
        </div>
      )}
      <div className="pn-col">
        <h3>Input</h3>
        <div className="kv">
          <span className="k">Drive</span><span className="v txt">{recording ? "Fixed: part of the record" : follows ? "Volume controlled" : "Fixed"}</span>
          <span className="k">Impedance</span><span className="v">{fmtCircuitResistor(amplifierInputImpedance(device))}</span>
          {active_model === "approximation" && <><span className="k">Output impedance</span><span className="v">{fmtCircuitResistor(sourceOhm)}</span></>}
        </div>
        {!recording && <HarmonicsNumber label="Input drive (dB)" value={playingInputGainDb(device)}
          min={-60} max={40} step={0.1} disabled={disabled}
          onCommit={(db) => set((current) => current.active_model === active_model ? withPlayingInputGainDb(current, db) : current)} />}
      </div>
      <div className="pn-col">
        <h3>Connections</h3>
        {connection ? <SeriesResistor {...connection} /> : <p>Fed from a power output through its load box.</p>}
        <details className="harm-advanced">
          <summary>Jacks and ID</summary>
          {custom ? <CustomJacks device={device} /> : <JackEditor device={device} disabled={disabled} set={set} sourceOhm={sourceOhm} />}
          <DeviceId value={device.id ?? ""} disabled={disabled} blocked={idBlocked} onCommit={rename} />
        </details>
      </div>
      {measurement && <div className="pn-col">
        <h3 title={`${probeInfo}. Full-scale 1 kHz tone including earlier devices.`}>Full-volume test</h3>
        <div className="kv">
          <span className="k">Input peak</span><span className="v">{Number(measurement.input_peak_v.toPrecision(4))} V</span>
          <span className="k">Output peak</span><span className="v">{Number(measurement.output_peak_v.toPrecision(4))} V</span>
          <span className="k">Compression</span>
          <span className={measurement.compression_db >= 0.5 ? "v warn-t" : "v"}>{fmtDb(measurement.compression_db, 2, false)} dB</span>
        </div>
        {firstCompression && <p>{firstCompression} reaches 0.5 dB of compression first.</p>}
      </div>}
      {!fitPending && circuit && device.id && active_model === "circuit" && approximation?.circuit_fit && (
        <div className="pn-col">
          <h3>Parametric model fit{staleFit && <span className="hint">from the last fit</span>}</h3>
          {approximation?.circuit_fit?.accuracy && (
            <div className={"pn-f" + (staleFit ? " stale" : "")}><span className="k">Accuracy</span><span className="val"><CircuitFitAccuracy fit={approximation.circuit_fit} source={fit.controller.sources?.[device.id]} /></span></div>
          )}
          {approximation?.circuit_fit && volumeChecks(approximation.circuit_fit).map((c) => (
            <div key={c.label} className={"pn-f" + (staleFit ? " stale" : "")} title={fitRowTitle(`${VOLUME_CHECK_HINT} ${c.hint}`, staleFit)}>
              <span className="k">{c.label}</span>
              {c.ok && <span className="val">Within target</span>}
              {c.detail && <span className="pn-f-detail">{c.detail}</span>}
            </div>
          ))}
        </div>
      )}
      {((!circuit && !recording) || !approximation) && !custom && (
        <div className="pn-col">
          <h3>Models</h3>
          {!circuit && !recording && <button type="button" className="btn small" disabled={disabled} onClick={() => setAdding("circuit")}>Build a physical model</button>}
          {!approximation && <button type="button" className="btn small" disabled={disabled} onClick={() => setAdding("approximation")}>Build a parametric model</button>}
        </div>
      )}
    </div>
    {amp?.controls && <div className="pn-wide">
      <details className="harm-advanced">
        <summary>Clip target and output</summary>
        {amp.controls}
      </details>
    </div>}
  </>;
  return (
    <>
      <PanelHead role={ROLE_NAME[role]} name={name}>
        <span className="pn-ctl">
          <span className="k">Model</span>
          <Seg<Amplifier["active_model"]> label={`Model for ${name}`} value={active_model} disabled={disabled} onChange={(active_model) => {
            cancelCurve();
            set((current) => ({ ...current, active_model }));
            setAdding(null);
          }} options={[
            ["circuit", "Physical", circuitReason ?? (circuit ? undefined : "Build a physical model below."), !!circuitReason || !circuit],
            ["approximation", "Parametric", approxReason ?? (approximation ? undefined : "Build a parametric model below."), !!approxReason || !approximation],
          ]} />
        </span>
        {amp && <span className="pn-ctl">
          <span className="k" title={GAIN_TITLE}>Chain gain</span>
          <Seg<AmpGain> label="Amp gain" value={amp.gain} disabled={disabled} onChange={amp.setGain} options={[
            ["unity", "0 dB", "No extra drive."],
            ["plus3", "+3 dB", GAIN_TITLE],
            ["plus6", "+6 dB", GAIN_TITLE],
          ]} />
        </span>}
        {amp && <span className="pn-ctl">
          <span className="k" title={PROTECTION_TITLE}>Amp protection</span>
          <Seg<AmpProtection> label="Amp protection" value={amp.protection} disabled={disabled} onChange={amp.setProtection} options={[
            ["off", "Off", "The amp clips like the real circuit at high volume."],
            ["limiter", "Limiter", amp.limiterReason ?? PROTECTION_TITLE, !!amp.limiterReason],
          ]} />
        </span>}
        <span className="pn-actions">
          {!recording && editingCircuit && !adding && (
            <button type="button" className="btn small" disabled={disabled} onClick={() => setAdding("circuit")}
              title="Replace with a stock circuit, reference deck or custom file">Replace circuit</button>
          )}
          {actions}
        </span>
      </PanelHead>
      {amp && <InlineError slot="harmonics" />}
      {!editError && amp?.limiterReason && <div className="pn-note" role="status">{amp.limiterReason}</div>}
      {protection && <div className="pn-note" role="status">{protection}</div>}
      <div className="editor-setup">
          <div className="editor-tools">
            <button type="button" className="btn small" aria-expanded={settingsOpen} aria-controls={settingsId}
              onClick={() => { stash("harm-device-settings", settingsOpen ? "closed" : "open"); setSettingsOpen(!settingsOpen); }}>Device settings</button>
            {editingCircuit && <span className="hint">{feeds}</span>}
            {editingCircuit && !fitPending && staleFit && <span className="warn-t">Fit out of date</span>}
            {editingCircuit && device.id && (
              <CircuitFitControls device={device.id} approximation={approximation} controller={fit.controller} disabled={disabled || !!adding} isolated={fit.isolated}
                label={approximation?.circuit_fit ? "Refit from circuit" : "Fit from circuit"} />
            )}
          </div>
          {settingsOpen && <div id={settingsId}>{settings}</div>}
        </div>
      {adding && <div className="pn-wide">
        {adding === "approximation" && <ApproximationPicker presets={presets} onCancel={() => { cancelCurve(); setAdding(null); }} onPick={(layer) => {
          void pickCurve(layer).then((applied) => { if (applied) setAdding(null); });
        }} />}
        {adding === "circuit" && <HarmonicsPicker title={circuit ? "Replace circuit" : "Build physical model"} searchLabel="Search layouts and decks" onCancel={() => setAdding(null)}>
          {(query) => {
            const stock = circuitFamilies.filter((family) => pickerMatches(query, family.label));
            const decks = !recording ? EXAMPLE_DECKS.filter((deck) => pickerMatches(query, deck.name)) : [];
            const customMatch = !recording && pickerMatches(query, CUSTOM_FROM_FILE);
            if (!stock.length && !decks.length && !customMatch) return <p className="stage-note">No matching circuits.</p>;
            return <>
              {stock.length > 0 && <div className="harm-picker-group" role="group" aria-label="Stock circuits">
                <div className="side-label" aria-hidden="true">Stock circuits</div>
                {stock.map(({ id, label }) =>
                  <button type="button" key={id} data-device-id={`build:${id}`} className="harm-system" onClick={() => setAdding(id)}>{label}</button>)}
              </div>}
              {(decks.length > 0 || customMatch) && <div className="harm-picker-group" role="group" aria-label="Reference decks and custom files">
                <div className="side-label" aria-hidden="true">Reference decks and custom files</div>
                {decks.map((deck) =>
                  <button type="button" key={deck.id} data-device-id={`deck:${deck.id}`} className="harm-system" onClick={() => setAdding({ deck })}>{deck.name}</button>)}
                {customMatch &&
                  <button type="button" data-device-id="build:custom" className="harm-system" onClick={() => setAdding("custom")}>{CUSTOM_FROM_FILE}</button>}
              </div>}
            </>;
          }}
        </HarmonicsPicker>}
        {(adding === "custom" || (typeof adding === "object" && adding !== null)) && <CustomCircuitImport
          title={typeof adding === "object" ? adding.deck.name : CUSTOM_FROM_FILE}
          initialDeck={typeof adding === "object" ? adding.deck : undefined}
          rate={device.circuit?.solver_rate} loads={loads} disabled={disabled}
          applyLabel={circuit ? "Replace circuit" : "Apply"}
          onCancel={() => setAdding(null)}
          onApply={(draft) => {
            const reason = blocked(withCustomCircuit(device, draft));
            if (reason) return reason;
            if (draft.circuit) rememberImport(draft.circuit);
            set((current) => withCustomCircuit(current, draft));
            setAdding(null);
            return undefined;
          }} />}
        {typeof adding === "string" && adding !== "approximation" && adding !== "circuit" && adding !== "custom" && <HarmonicsCircuitAssembly family={adding} disabled={disabled}
          blocked={(model) => blocked({ ...withCircuit(device, model), active_model: "circuit" })}
          onApply={(model) => {
            set((current) => ({ ...withCircuit(current, model), active_model: "circuit" }));
            setAdding(null);
          }} onCancel={() => setAdding(null)} />}
      </div>}
      <InstalledCircuit.Provider value={editingCircuit && !adding ? device.id : undefined}>
        {!adding && active_model === "circuit" && circuit && custom && (
          <div className="pn-parts">
            <CustomCircuitPanel device={device} model={custom} disabled={disabled} end={end} set={set} />
          </div>
        )}
        {!adding && active_model === "circuit" && circuit && circuit.model.kind !== "custom" && (
          <div className="pn-parts">
            <HarmonicsCircuitAssembly model={circuit.model} disabled={disabled}
              blocked={(model) => blocked(withCircuit(device, model))}
              end={end} onApply={(model, m) => set((current) => withCircuit(current, model), m)} />
            {circuit.model.kind === "se_triode" && <details className="harm-output-network pn-pad">
              <summary>Coupled input parts</summary>
              <label className="check">
                <input type="checkbox" checked={!!circuit.input_network} disabled={disabled} onChange={(event) => {
                  const checked = event.target.checked;
                  set((current) => {
                    if (!current.circuit) return current;
                    const { input_network: _network, ...next } = current.circuit;
                    return { ...current, circuit: checked ? { ...next, input_network: { ...defaultInput, leak_kohm: current.input.impedance_ohm / 1000 || DEFAULT_LINE_LOAD / 1000 } } : next };
                  });
                }} />
                <span>Use custom coupled input parts</span>
              </label>
              {circuit.input_network && <CoupledInputFields value={circuit.input_network} disabled={disabled} end={end}
                set={(fn, m) => set((current) => current.circuit?.input_network
                  ? { ...current, circuit: { ...current.circuit, input_network: fn(current.circuit.input_network) } } : current, m)} />}
            </details>}
          </div>
        )}
      </InstalledCircuit.Provider>
      {!adding && active_model === "approximation" && approximation && (
        <div className="pn-wide">
          <HarmonicsApproximation approximation={approximation} os={os} dcBlock={dcBlock} presets={presets} disabled={disabled}
            header={<ApproximationHeader device={device.id} approximation={approximation} hasCircuit={!!circuit} into={feeds.slice(feeds.indexOf(": ") + 2)} fitLoad={fit.load}
              controller={fit.controller} disabled={disabled || !!adding} isolated={fit.isolated} presets={presets} />}
            end={end} set={(fn, m) => set((current) => current.approximation ? { ...current, approximation: manuallyEdited(fn(current.approximation)) } : current, m)}
            setOs={(fn, m) => set((current) => {
              if (!current.approximation?.output_network) return current;
              const fit = current.approximation.circuit_fit;
              const next = fn(networkStage(current.approximation.output_network, fit?.source_ohm ?? current.output.impedance_ohm));
              const approximation = { ...current.approximation, output_network: stageNetwork(next) };
              if (fit) return { ...current, approximation: manuallyEdited({ ...approximation, circuit_fit: { ...fit, source_ohm: next.source_ohm } }) };
              return { ...current, output: { ...current.output, impedance_ohm: next.source_ohm }, approximation };
            }, m)} />
        </div>
      )}
      {!amp && <InlineError slot="harmonics" />}
    </>
  );
}

function JackEditor({ device, disabled, set, sourceOhm }: { device: Amplifier; disabled: boolean; sourceOhm: number; set: (fn: (device: Amplifier) => Amplifier) => void }) {
  if (device.active_model === "circuit" && device.circuit?.model.kind === "ss_feedback") {
    return <div className="row"><span className="k">Input impedance</span><output aria-label="Input impedance">{fmtCircuitResistor(amplifierInputImpedance(device))}</output></div>;
  }
  if (device.active_model === "circuit") {
    return <HarmonicsNumber label="Input impedance (Ω)" value={device.input.impedance_ohm} min={50} max={1_000_000} disabled={disabled}
      onCommit={(impedance_ohm) => set((current) => ({ ...current, input: { ...current.input, impedance_ohm } }))} />;
  }
  return <>
    <JackFields direction="Input" jack={device.input} disabled={disabled} onChange={(input) => set((current) => ({ ...current, input }))} />
    <JackFields direction="Output" jack={{ ...device.output, impedance_ohm: sourceOhm }} disabled={disabled} onChange={(output) => set((current) => {
      const approximation = current.approximation;
      const network = approximation?.output_network;
      if (network && validateOutputStage(networkStage(network, output.impedance_ohm))) return current;
      const fit = approximation?.circuit_fit;
      if (approximation && fit) {
        return {
          ...current,
          output: { ...output, impedance_ohm: current.output.impedance_ohm },
          approximation: fit.source_ohm === output.impedance_ohm ? approximation
            : manuallyEdited({ ...approximation, circuit_fit: { ...fit, source_ohm: output.impedance_ohm } }),
        };
      }
      return { ...current, output };
    })} />
  </>;
}

function JackFields<T extends Amplifier["output"]>({ direction, jack, disabled, onChange }: {
  direction: "Input" | "Output";
  jack: T;
  disabled: boolean;
  onChange: (jack: T) => void;
}) {
  return <>
    <HarmonicsNumber label={`${direction} nominal peak (V)`} value={jack.nominal_peak_v} min={0.01} max={1000} disabled={disabled}
      onCommit={(nominal_peak_v) => onChange({ ...jack, nominal_peak_v })} />
    <HarmonicsNumber label={`${direction} impedance (Ω)`} value={jack.impedance_ohm} min={direction === "Input" ? 50 : 0} max={1_000_000} disabled={disabled}
      onCommit={(impedance_ohm) => onChange({ ...jack, impedance_ohm })} />
  </>;
}

function DeviceId({ value, disabled, blocked, onCommit }: {
  value: string;
  disabled: boolean;
  blocked: (id: string) => string | undefined;
  onCommit: (id: string) => void;
}) {
  const id = useId();
  const [error, setError] = useState<string>();
  return (
    <Row id={id} label="Device ID" title="Identifies this device in its connections and analysis traces.">
      <input id={id} className="text-input" defaultValue={value} disabled={disabled} maxLength={64}
        autoComplete="off" spellCheck={false} aria-invalid={!!error} aria-describedby={error ? `${id}-error` : undefined}
        onChange={() => setError(undefined)}
        onBlur={(event) => {
          const next = event.currentTarget.value;
          const problem = blocked(next);
          setError(problem);
          if (!problem && next !== value) onCommit(next);
        }}
        onKeyDown={(event) => {
          if (event.key === "Escape") event.currentTarget.value = value;
          if (event.key === "Enter" || event.key === "Escape") event.currentTarget.blur();
        }} />
      {error && <span className="hint" id={`${id}-error`} role="status">{error}</span>}
    </Row>
  );
}

function CoupledInputFields({ value, disabled, end, set }: {
  value: SeInputNetwork;
  disabled: boolean;
  end: () => void;
  set: (fn: (value: SeInputNetwork) => SeInputNetwork, mode?: Mode) => void;
}) {
  const [invalid, setInvalid] = useState<Record<string, number>>({});
  const renderField = (field: Field, key: string, current: number, update: (value: number, mode?: Mode) => void) => (
    <CircuitField key={key} field={field} value={invalid[key] ?? current} disabled={disabled} end={end}
      onChange={(next, mode) => {
        if (typeof next !== "number") return;
        if (circuitFieldProblem(field, next)) {
          setInvalid((fields) => ({ ...fields, [key]: next }));
          return;
        }
        setInvalid(({ [key]: _invalid, ...fields }) => fields);
        update(next, mode);
      }} />
  );
  return <>
    {coupledInputFields.map((field) => {
      const key = field.id as "source_ohm" | "cap_uf";
      return renderField(field, key, value[key], (number, mode) => set((current) => ({ ...current, [key]: number }), mode));
    })}
    {coupledInputCapacitance.map(({ id, label }) => {
      const caps = value[id];
      if (!caps) return null;
      return <details key={id} className="harm-advanced">
        <summary>{label}</summary>
        {electrodeFields.map((field) => {
          const key = field.id as keyof typeof caps;
          return renderField(field, `${id}.${key}`, caps[key], (number, mode) =>
            set((current) => ({ ...current, [id]: { ...current[id] ?? caps, [key]: number } }), mode));
        })}
      </details>;
    })}
  </>;
}

/** A series resistor on a device's input (a line connection only). */
function SeriesResistor({ ohm, disabled, set }: { ohm?: number; from: string; disabled: boolean; set: (ohm: number | undefined) => void }) {
  return ohm === undefined ? <>
    <button type="button" className="btn small" disabled={disabled} onClick={() => set(1_000)}>Add a series resistor</button>
  </> : <>
    <HarmonicsNumber label="Series resistor (Ω)" value={ohm} min={0} max={1_000_000} disabled={disabled} onCommit={set} />
    <button type="button" className="link-btn" disabled={disabled} onClick={() => set(undefined)}>Remove the series resistor</button>
  </>;
}

/** A volume-bar style slider for the device trim's -60..0 dB, fine near 0 dB, its readout typable. */
const TRIM_TAPER = volumeTaper(TRIM_MIN_DB, 0, -20, 0.3);

export function DbTrim({ id, label, value, disabled, end, onChange }: {
  id: string;
  label: string;
  value: number;
  disabled: boolean;
  end: () => void;
  onChange: (db: number, mode: "drag" | "commit") => void;
}) {
  return (
    <span className="val db-trim">
      <FineSlider id={id} label={label} value={value} taper={TRIM_TAPER} disabled={disabled} text={`${fmtDb(value, 1)} dB`} commitOnUnmount
        title={`${label}: ${TRIM_MIN_DB} to 0 dB. Drag, use the arrow keys or the wheel (Shift: fine), double-click to open it fully, or click the number to type.`}
        onChange={(db, mode) => {
          onChange(db, mode);
          if (mode === "commit") end();
        }}
        onReset={() => {
          onChange(0, "commit");
          end();
        }} />
    </span>
  );
}

export function LoadBoxPanel({ device, name, disabled, actions, idBlocked, rename, setLoad, setPad }: {
  device: LoadBox;
  name: string;
  disabled: boolean;
  actions: ReactNode;
  feeds: string;
  idBlocked: (id: string) => string | undefined;
  rename: (id: string) => void;
  setLoad: (load: LoadRef) => void;
  setPad: (db: number) => void;
}) {
  return (
    <>
      <PanelHead role={ROLE_NAME.loadbox} name={name}>{actions}</PanelHead>
      <div className="pn-body">
        <div className="pn-col"><h3>Termination</h3>
          <LoadPicker label="Load" load={device.load} disabled={disabled} setLoad={setLoad} />
        </div>
        <div className="pn-col"><h3>Pad</h3>
          <HarmonicsNumber label="Attenuation (dB)" value={device.pad_db} min={0} max={120} step={1} disabled={disabled}
            onCommit={setPad} />
        </div>
        <div className="pn-col"><h3>Device</h3>
          <DeviceId value={device.id ?? ""} disabled={disabled} blocked={idBlocked} onCommit={rename} />
        </div>
      </div>
      <InlineError slot="harmonics" />
    </>
  );
}

type DeviceAction = { reason?: string; run: () => void };

export function DeviceActions({ name, disabled, reset, earlier, later, remove }: {
  name: string;
  disabled: boolean;
  reset?: DeviceAction;
  earlier?: DeviceAction;
  later?: DeviceAction;
  remove: DeviceAction;
}) {
  return (
    <span className="pn-actions">
      {reset && <button type="button" className="btn small" disabled={disabled || !!reset.reason}
        title={reset.reason ?? "Restore this device's parts from the system"} onClick={reset.run}>Reset device</button>}
      {earlier && <button type="button" className="btn small" disabled={disabled || !!earlier.reason} title={earlier.reason}
        aria-label={`Move ${name} earlier`} onClick={earlier.run}>Move earlier</button>}
      {later && <button type="button" className="btn small" disabled={disabled || !!later.reason} title={later.reason}
        aria-label={`Move ${name} later`} onClick={later.run}>Move later</button>}
      <button type="button" className="btn small danger" disabled={disabled || !!remove.reason} title={remove.reason}
        aria-label={`Remove ${name}`} onClick={remove.run}>Remove</button>
    </span>
  );
}

function withCircuit(device: Amplifier, model: StockCircuitModel): Amplifier {
  const level = circuitLevel(model);
  const reference = referenceCircuitDevice(model.kind, level === "speaker");
  if (isCustom(device.circuit?.model)) {
    const { import_revision: _rev, approximation: _approx, preset: _preset, input_gain_db: _gain, ...rest } = device;
    void _rev; void _approx; void _preset; void _gain;
    const { impedance, ...input } = reference.inputs[0];
    const rate = device.circuit?.solver_rate
      ? rateForCircuit(model.kind, device.circuit.solver_rate)
      : reference.circuit.solver_rate;
    return {
      ...rest,
      input: { ...input, impedance_ohm: impedance.kind === "resistor" ? impedance.ohm : DEFAULT_LINE_LOAD },
      output: { ...reference.outputs[0] },
      circuit: { model, ...(rate ? { solver_rate: rate } : {}) },
    };
  }
  const output = device.approximation ? device.output : { ...device.output, level };
  const circuit = { ...device.circuit, model };
  if (!device.circuit) {
    const rate = reference.circuit.solver_rate;
    if (rate) circuit.solver_rate = rate;
  }
  if (circuit.solver_rate) circuit.solver_rate = rateForCircuit(model.kind, circuit.solver_rate);
  return { ...device, output, circuit };
}
