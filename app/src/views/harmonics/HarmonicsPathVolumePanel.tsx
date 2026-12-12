import type { HarmonicsVolumePosition } from "../../api/generated";
import type { HarmonicsPath } from "../../lib/harmonics/harmonicsDevices";
import { clipPointText, positionText, potDevices, potOf, potPosition, type Pot } from "../../lib/harmonics/signalPath";
import { PanelHead, PotFields } from "./HarmonicsPathPanelParts";

const HEADROOM_CUT = "The virtual DAC headroom stays a cut: hot tracks play quieter.";

const POSITIONS: [HarmonicsVolumePosition["kind"], string, string][] = [
  ["digital", "Digital, before Harmonics", "Clean digital attenuation before the virtual DAC. The amp's drive follows the volume, and turning down gives back the virtual DAC headroom (room for EQ and room-correction peaks)."],
  ["pot", "Passive pot", `A pot right after the virtual DAC, before the first gain device. ${HEADROOM_CUT}`],
  ["device", "A device's own pot", `Where that model's topology puts it, at its input. Devices before it hold their drive; the other devices' pots stay fixed trims. ${HEADROOM_CUT}`],
  ["after_harmonics", "After Harmonics", `The devices run at a fixed drive (the Source at full scale and their trims); the volume turns down after the path. ${HEADROOM_CUT}`],
];

export function VolumePanel({ path, names, position, disabled, setPosition, setDevicePot, clipDb, measured }: {
  path: HarmonicsPath;
  names: string[];
  position: HarmonicsVolumePosition;
  disabled: boolean;
  setPosition: (p: HarmonicsVolumePosition) => void;
  setDevicePot: (index: number, pot: Pot) => void;
  clipDb: number | null | undefined;
  measured: boolean;
}) {
  const pots = potDevices(path);
  const firstPot = pots[0] !== undefined ? path.devices[pots[0]].id : undefined;
  const nameOf = (id: string) => names[path.devices.findIndex((d) => d.id === id)];
  const clip = clipPointText(clipDb, position, measured);
  const pick = (kind: HarmonicsVolumePosition["kind"]) => {
    if (kind === position.kind) return;
    if (kind === "device") {
      if (firstPot) setPosition({ kind: "device", device: position.kind === "device" ? position.device : firstPot });
    } else setPosition({ kind });
  };
  const detail = position.kind === "digital" ? <p>Nothing to set. Without Harmonics every position works like this one.</p>
    : position.kind === "pot" ? <>
      <PotFields id="vol-pot" pot={potOf(position)} disabled={disabled} onChange={(pot) => setPosition(potPosition(pot))} />
      <p>Right after the virtual DAC, loaded by the first device's input.</p>
    </>
      : position.kind === "device" ? <>
        <div className="pn-f">
          <label className="k" htmlFor="vol-pot-of">Pot of</label>
          <span className="val">
            <select id="vol-pot-of" className="plain" value={position.device} disabled={disabled} onChange={(e) => setPosition({ kind: "device", device: e.target.value })}>
              {pots.map((i) => <option key={path.devices[i].id} value={path.devices[i].id}>{names[i]}</option>)}
            </select>
          </span>
        </div>
        {(() => {
          const at = path.devices.findIndex((d) => d.id === position.device);
          const device = path.devices[at];
          return device?.kind === "amplifier" && <PotFields id="vol-dev-pot" pot={potOf(device.pot)} disabled={disabled} onChange={(pot) => setDevicePot(at, pot)} />;
        })()}
        <p>Presets for specific gear name the pot they use.</p>
      </> : <p>The amp's drive is fixed: set it with the devices' trims. Distortion does not change with the volume.</p>;
  return <>
    <PanelHead role="Volume" name={positionText(position, position.kind === "device" ? nameOf(position.device) : undefined)}>
      <span className="hint">Pick a position here or on a dashed spot in the strip.</span>
    </PanelHead>
    <div className="pn-body vol-cols">
      <div className="pn-col">
        <h3>Where the volume sits</h3>
        <div className="pos-list" role="radiogroup" aria-label="Volume position">
          {POSITIONS.map(([kind, title, text]) => {
            const none = kind === "device" && !firstPot;
            return <button key={kind} type="button" role="radio" className="pos" aria-checked={position.kind === kind} disabled={disabled || none}
              title={none ? "No gain device in the path" : undefined} onClick={() => pick(kind)}>
              <i className="dot" /><span className="t">{title}{kind === "digital" && <span className="hint">default</span>}</span><span className="d">{text}</span>
            </button>;
          })}
        </div>
      </div>
      <div className="pn-col">
        <h3>{({ digital: "Digital", pot: "Pot", device: "Which pot", after_harmonics: "Amp drive" } as const)[position.kind]}</h3>
        {detail}
      </div>
      <div className="pn-col">
        <h3>Clip point</h3>
        <div className="pn-big c">{clip.value}</div>
        <p>{position.kind === "after_harmonics" ? "The volume is after the amp; its drive is fixed."
          : clip.value === "-" ? "Measured by the engine once the path is built."
            : clip.value === "Above the top" ? "A full-scale recording does not clip the amp, even with the volume at the top."
              : `A full-scale recording clips the amp from ${clip.value} on the volume. Moves with Gain, the A/B side's level and learned DAC headroom.`}</p>
      </div>
    </div>
  </>;
}
