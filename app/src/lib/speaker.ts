import type { Transport } from "../api/transport";
import type { ChainConfig, EngineConfig, RatePolicy, Status } from "../api/types";
import { liveFollowers } from "./device/followers";

import { fileName } from "./chain";
import { isEngineUi } from "./engineUi";

export function canEditSpeaker(transport: Transport["kind"]) {
  return transport === "tauri" || (transport === "mock" && !isEngineUi(transport));
}

export function speakerSummary(speaker: ChainConfig["speaker"]) {
  return speaker ? (speaker.enabled ? "" : "Off / ") + fileName(speaker.path) : "No model loaded";
}

export function speakerCorrection(config: EngineConfig, cal?: Status["calibration"]) {
  if (config.chain.speaker?.compensated) return "Neutral Roomcal baked in";
  const downstream = cal
    ? cal.enabled && cal.devices.some((d) => d.role === "master" && d.installed)
    : config.calibration?.master && config.calibration.enabled !== false;
  return downstream ? "Room calibration downstream" : "Uncompensated";
}

/** Only block re-enabling the loaded model. A replacement may have no correction. */
export function doubleCorrection({ chain, calibration }: EngineConfig) {
  return !!chain.speaker?.compensated && (!!calibration && calibration.enabled !== false || chain.convolution.some((c) => c.calibration && c.enabled));
}

export function fixedSpeakerRate(rate: RatePolicy) {
  return rate.default_rate === 48000 && (!rate.follow_source || rate.allowed_rates.every((r) => r === 48000));
}

export function speakerConflicts({ outputs, chain, rate }: EngineConfig) {
  return {
    rate: fixedSpeakerRate(rate) ? null : "Use fixed 48 kHz stereo.",
    followers: liveFollowers(outputs).length ? "Remove followers in Device." : null,
    binaural: chain.crossfeed?.enabled && chain.crossfeed.mode === "binaural" ? "Turn off binaural crossfeed." : null,
  };
}
