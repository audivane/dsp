// This allowlist is also enforced by PhysicalDesign in dsp-core. Never send
// the driver, room impulses or destination marker back as editor settings.
export const amplifiers = {
  ideal: "Ideal source",
  ss: "Solid state",
  set: "SET · regulated",
  set_tube: "SET · tube rectifier",
  pp: "Push-pull pentode",
};
export interface PhysicalDesign {
  amp: keyof typeof amplifiers;
  shared: boolean;
  primary_h: number;
  crossover_hz: number;
  tweeter: "flat" | "physical";
  factor: 4 | 8;
  scales: [number, number, number, number, number];
}
export interface PhysicalInfo {
  design: PhysicalDesign;
  compensated: boolean;
  vented: boolean;
}

function inRange(value: unknown, min: number, max: number) {
  return typeof value === "number" && value >= min && value <= max;
}

// Browser inspection is for display only. The engine validates the entire
// original File independently, even when every editable control was changed.
export function inspectSpeaker(data: unknown): PhysicalInfo | undefined {
  if (typeof data !== "object" || !data) throw Error("Choose a Speaker Lab JSON export.");
  const profile = data as PhysicalDesign & {
    version: string; driver?: { vented?: boolean }; destination?: string; rate: number; peak: number;
  };
  if (profile.version === "coupled-fit-1") return;
  const { amp, shared, primary_h, crossover_hz, tweeter, factor, scales, driver, destination } = profile;
  if (profile.version !== "speaker-physical-1" || profile.rate !== 48000 || profile.peak !== 1 ||
      typeof amp !== "string" || !Object.hasOwn(amplifiers, amp) || typeof shared !== "boolean" || (amp === "ideal" && shared) ||
      !inRange(primary_h, 1, 500) || !inRange(crossover_hz, 0, 6000) ||
      !(tweeter === "flat" || (tweeter === "physical" && crossover_hz > 0)) || (factor !== 4 && factor !== 8) ||
      !Array.isArray(scales) || scales.length !== 5 || !scales.every(value => inRange(value, 0, 2)) ||
      typeof driver?.vented !== "boolean" || (destination !== undefined && destination !== "neutral-roomcal")) {
    throw Error("Choose a valid 48 kHz physical design or native fit from Speaker Lab.");
  }
  return {
    design: { amp, shared, primary_h, crossover_hz, tweeter, factor, scales: [...scales] },
    compensated: destination === "neutral-roomcal", vented: driver.vented,
  };
}
