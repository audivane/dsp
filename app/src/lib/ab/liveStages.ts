import type { EngineConfig, Status } from "../../api/types";
import { codecConflicts } from "../liveCodec";
import type { Transport } from "../../api/transport";
import { isEngineUi } from "../engineUi";
import { canEditSpeaker, speakerConflicts } from "../speaker";
import { chainB } from "./abPatch";

export function liveStages({ chain, ab }: EngineConfig) {
  const b = ab && (ab.chain_b ?? chainB(ab, chain));
  return {
    codec: !!(chain.codec?.enabled || b?.codec?.enabled),
    speaker: !!(chain.speaker?.enabled || b?.speaker?.enabled),
  };
}

export function liveRouteIssue(cfg: EngineConfig, transport: Transport["kind"]) {
  // Pending edits can make the daemon's last materialized B stale.
  const b = cfg.ab && chainB(cfg.ab, cfg.chain);
  const player = isEngineUi(transport);
  const codec = cfg.chain.codec?.enabled || b?.codec?.enabled;
  const speaker = cfg.chain.speaker?.enabled || b?.speaker?.enabled;
  if (speaker && !canEditSpeaker(transport)) return "Fitted virtual speakers require the desktop app.";
  if (codec) {
    const issues = codecConflicts(cfg, player);
    if (issues.rate) return player ? "Allow 48 kHz for the codec." : "The codec requires fixed 48 kHz stereo.";
    if (issues.followers) return "Remove followers before enabling the codec.";
  }
  if (speaker) {
    for (const chain of [cfg.chain, b]) {
      if (!chain?.speaker?.enabled) continue;
      const issue = Object.values(speakerConflicts({ ...cfg, chain })).find(Boolean);
      if (issue) return issue;
    }
  }
  return null;
}

export function trialIssue(cfg: EngineConfig, status: Status | null) {
  const fault = [status?.codec_fault, status?.speaker_fault].filter(Boolean).join(" ");
  if (fault) return fault;
  const { codec, speaker } = liveStages(cfg);
  if (!codec && !speaker) return null;
  if (!status?.ab?.enabled || !status.dsp_enabled || status.active_sink === "direct") return "Route audio through Live DSP before starting a trial.";
  if (status.state === "error") return status.error || "Check the playback device before starting a trial.";
  if (status.graph_rate !== 48000) return "Play a 48 kHz source before starting a trial.";
  return null;
}
