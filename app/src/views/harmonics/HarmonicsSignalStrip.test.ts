import { expect, it } from "vitest";
import { blankPath, newAmplifier } from "../../lib/harmonics/harmonicsDevices";
import { slotFacts } from "./HarmonicsSignalStrip";

it.each([
  ["circuit", "Physical, Standard"],
  ["approximation", "Parametric"],
] as const)("labels the %s model in the signal strip and list", (active_model, label) => {
  const path = { ...blankPath(true), devices: [{ ...newAmplifier("line"), active_model }] };
  const facts = slotFacts(path, 0, { position: { kind: "digital" }, ampAt: 0, volText: "0" });
  expect(facts[0].text).toBe(label);
});
