import type { CustomPart, HarmonicsConfig, Status } from "../../api/generated";
import { customCircuitOf, customMute } from "./customCircuit";
import type { HarmonicsPath } from "./harmonicsDevices";
import { driveFollows, potDevices, volumePosition } from "./signalPath";

const ports: Partial<Record<CustomPart["kind"], number>> = {
  diode: 1, triode: 2, pentode: 3, bjt: 2, mosfet: 2, jfet: 2, output_transformer: 2,
};

export function customDemand(path: HarmonicsPath, stage: HarmonicsConfig, status: Status | null, clipDb?: number) {
  if (!stage.enabled || !status?.dsp_enabled || (status.ab?.blind || status.ab?.enabled && status.ab.current !== "a")) return;
  const custom = path.devices.flatMap((device, index) => {
    if (device.kind !== "amplifier" || device.active_model !== "circuit" || device.circuit?.model.kind !== "custom") return [];
    const count = customCircuitOf(device.circuit.model).parts.reduce((sum, part) => sum + (ports[part.kind] ?? 0), 0);
    return [{ index, count, mute: customMute(status, device.id) }];
  });
  if (!custom.length) return;
  const mute = custom.find((d) => d.mute && d.mute.reason !== "overload")?.mute ?? custom.find((d) => d.mute)?.mute;
  const price = status.cpu_projection;
  const projected = price?.dominant_stage === "harmonics" && (price.load ?? 0) >= 0.65;
  const floor = status.circuit_floor;
  const hot = floor?.action === "circuit_floor" && floor.stage === "harmonics" && floor.output_rate === status.output_rate
    && path.devices.filter((d) => d.kind === "amplifier" && d.active_model === "circuit").length === 1;
  if (!mute && !hot && !projected && !custom.some((d) => d.count >= 8)) return;
  const position = volumePosition(stage);
  const upstream = (position.kind !== "device" || potDevices(path).some((i) => path.devices[i].id === position.device))
    && custom.every(({ index }) => driveFollows(path, position, index));
  const reason = !upstream ? "Move the volume before the custom circuit to use amp protection."
    : !status.volume || !status.output_rate || clipDb == null || !Number.isFinite(clipDb)
      ? "Clip point unavailable."
      : clipDb >= 1 ? "The limiter would not engage within the volume range." : null;
  return { mute, reason, episode: hot ? floor.episode : undefined, warning: hot ? floor.message : projected
    ? "Estimated CPU load is high, mostly from Circuit Lab." : "This custom circuit uses eight nonlinear ports." };
}
