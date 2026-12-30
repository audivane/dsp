import type { ChainConfig, EngineConfig, LiveCodec } from "../api/types";
import { liveFollowers } from "./device/followers";
import { fixedSpeakerRate } from "./speaker";

type CodecSpec = { name: string; def: number } & (
  | { frames: number }
  | { priming: (kbps: number) => number }
) & (
  | { min: number; max: number }
  | { rates: readonly number[] }
);

export const CODECS: Record<LiveCodec, CodecSpec> = {
  opus: { name: "Opus", frames: 360, def: 128, min: 32, max: 256 },
  lc3: { name: "LC3", frames: 600, def: 128, rates: [32, 48, 64, 96, 128, 160, 192, 256, 320] },
  sbc: { name: "SBC", frames: 201, def: 320, rates: [96, 128, 160, 192, 256, 320] },
  aptx: { name: "aptX", frames: 94, def: 384, rates: [384] },
  aptx_hd: { name: "aptX HD", frames: 94, def: 576, rates: [576] },
  ldac: { name: "LDAC", frames: 256, def: 660, rates: [330, 660, 990] },
  aac: { name: "AAC", priming: () => 3072, def: 128, rates: [48, 64, 80, 96, 128, 160, 192, 256, 320] },
  mp3: { name: "MP3", priming: mp3Priming, def: 192, rates: [64, 96, 128, 160, 192, 256, 320] },
  mp2: { name: "MP2", priming: () => 1761, def: 192, rates: [64, 96, 128, 160, 192, 224, 256, 320, 384] },
  ogg_vorbis: { name: "Vorbis", priming: () => 3776, def: 160, rates: [64, 96, 128, 160, 192, 256, 320] },
  pcm16: { name: "PCM16", frames: 0, def: 1536, rates: [1536] },
};
export const workerCodec = (kind: LiveCodec) => "priming" in CODECS[kind];
export const CODEC_KINDS = Object.keys(CODECS) as LiveCodec[];
export type CodecChoice = { kind: LiveCodec; kbps: number };

function mp3Priming(kbps: number) {
  if (kbps === 64) return 8145;
  if (kbps === 96) return 6993;
  return kbps < 192 ? 5841 : 4689;
}

export function codecDelayFrames({ kind, kbps }: CodecChoice, quantum: number) {
  const spec = CODECS[kind];
  if ("frames" in spec) return spec.frames;
  // Estimate the device period with the requested 48 kHz buffer.
  return Math.ceil((spec.priming(kbps) - 1 + Math.max(quantum, 512) + quantum) / 256) * 256;
}

export function codecChoice(value: number | { kind?: LiveCodec; kbps: number }): CodecChoice {
  // Old saved B selections contained only the Opus bitrate.
  return typeof value === "number" ? { kind: "opus", kbps: value } : { kind: value.kind ?? "opus", kbps: value.kbps };
}

export function chooseCodec(kind: LiveCodec, current?: ChainConfig["codec"] | null): CodecChoice {
  return current && (current.kind ?? "opus") === kind ? codecChoice(current) : { kind, kbps: CODECS[kind].def };
}

export function bitrateError(kind: LiveCodec, kbps: number | null) {
  if (!CODEC_KINDS.includes(kind)) return "Unknown codec.";
  const spec = CODECS[kind];
  if ("rates" in spec) return kbps !== null && spec.rates.includes(kbps) ? null : `Invalid ${spec.name} bitrate. Choose ${spec.rates.join(", ")} kbps.`;
  return kbps !== null && Number.isInteger(kbps) && kbps >= spec.min && kbps <= spec.max
    ? null : `${spec.name} bitrate must be ${spec.min} to ${spec.max} whole kbps.`;
}

export function codecSummary(codec: ChainConfig["codec"]) {
  return codec?.enabled ? `${CODECS[codec.kind ?? "opus"].name} · ${codec.kbps} kbps` : "Off";
}

export function codecConflicts({ rate, outputs }: EngineConfig, player: boolean) {
  return {
    rate: player ? !rate.allowed_rates.includes(48000) : !fixedSpeakerRate(rate),
    followers: liveFollowers(outputs).length > 0,
  };
}
