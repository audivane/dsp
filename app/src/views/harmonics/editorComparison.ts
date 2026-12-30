import type { HarmonicsConfig } from "../../api/generated";
import { customTopology } from "../../lib/harmonics/customCircuit";
import { splitCircuit } from "../../lib/harmonics/harmonicsCircuitAssembly";

/** Only value edits inside the selected circuit may share a baseline.
 * Keep the other devices, route, jack conditions and actual test setup. */
export function editorComparisonKey(config: HarmonicsConfig, id: string, conditions: string): string {
  const devices = config.devices.map((device) => {
    if (device.id !== id || device.kind !== "amplifier" || !device.circuit) return device;
    const { model, ...settings } = device.circuit;
    if (model.kind === "custom") {
      return { ...device, circuit: { ...settings, wiring: customTopology(model) } };
    }
    const { family, parts, wires, lineLoad } = splitCircuit(model);
    return { ...device, circuit: { ...settings, family, wiring: Object.keys(parts).sort(), wires, lineLoad } };
  });
  // A path edit rebuilds the same devices with a different property order.
  // Preserve meaningful array order, including component and edge order.
  return JSON.stringify([id, conditions, { ...config, devices }], (_, value) =>
    value && typeof value === "object" && !Array.isArray(value)
      ? Object.fromEntries(Object.keys(value).sort().map(key => [key, value[key]]))
      : value);
}
