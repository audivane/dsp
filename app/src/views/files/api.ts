import { invoke } from "@tauri-apps/api/core";
import type { PhysicalDesign, PhysicalInfo } from "../../lib/physicalDesign";
import type { EngineConfig } from "../../api/types";
import type { PreparedPair } from "./comparisonLogic";
import { sha256Hex } from "../../api/music/hash";
import { BITRATES, stageLabel, type CodecId } from "./Controls";

export interface Stage {
  codec: string;
  kbps: number;
}
export function settings(cfg: EngineConfig) {
  return { chain: cfg.chain, quantum: cfg.quantum, drive: Math.min(cfg.volume.volume_db, cfg.volume.max_volume_db ?? 0) };
}
type Snapshot = ReturnType<typeof settings>;
export interface Track {
  rendered: boolean;
  name: string;
  rate: number;
  frames: number;
  digest: string;
  peaks: number[];
  codecs: string[];
}
export interface Delivery {
  frames: number;
  rate: number;
  peak: number;
  true_peak: number;
  verified: boolean;
}
export const paths = {
  original: "Original",
  studio: "DSP chain",
  room: "DSP + Roomcal",
  headphones: "DSP + binaural",
  destination: "DSP + destination",
};
export type PathMode = keyof typeof paths;

/** A baked destination cannot be removed by dropping the separate Roomcal filters. */
export function filePathIssue(cfg: EngineConfig, rate: number, mode: PathMode, stages: readonly Stage[] = []): string | undefined {
  if (stages.length > 2) return "Choose at most two codec stages.";
  if (mode === "original") return;
  if (cfg.chain.codec?.enabled && stages.length)
    return "Turn off the live codec, bypass the codec chain or choose Original.";
  if (cfg.stems?.enabled || cfg.varispeed?.enabled) return "Turn off Stems and Varispeed for file processing.";
  if (cfg.chain.codec?.enabled && rate !== 48000) return "Live codecs require a 48 kHz track. Turn it off to render at this rate.";
  const speaker = cfg.chain.speaker;
  if (!speaker?.enabled) return;
  if (rate !== 48000) return "Virtual speaker requires a 48 kHz source file.";
  if (speaker.compensated && cfg.chain.convolution.some((c) => c.enabled && c.calibration))
    return "The speaker already includes Roomcal. Disable the separate calibration.";
  if (speaker.compensated && mode === "studio") return "Choose a destination to include the speaker’s built-in Roomcal correction.";
}
export interface Side {
  mode: PathMode;
  stages: Stage[];
}
export interface Plan {
  start: number;
  frames: number;
  a: Side;
  b: Side;
}
export type LibraryDesign = PhysicalInfo & { digest: string };
export function inspectPhysicalDesign(path: string) {
  return invoke<LibraryDesign>("inspect_physical_design", { path });
}

export interface ExportSettings {
  imported?: LibraryDesign;
  physical_design?: { digest: string; design: PhysicalDesign };
  stages?: Stage[];
  match_level?: boolean;
  physical?: NonNullable<EngineConfig["chain"]["speaker"]>;
  format: "wav32" | "wav24" | "flac24";
  trim_db: number;
  dither: boolean;
  tail: boolean;
  mode: PathMode;
}
export function exportOptions(options: ExportSettings): ExportSettings {
  const { physical, physical_design, imported: _imported, match_level, stages, ...base } = options;
  if (base.mode === "original") return { ...base, tail: false };
  if (!physical) return { ...base, stages };
  const match = match_level ?? true;
  return structuredClone({ ...base, stages, physical: match ? { ...physical, trim_db: -24 } : physical,
    physical_design, match_level: match });
}

export function exportIssue(cfg: EngineConfig, track: Track, options: ExportSettings, designs?: string[]) {
  const { mode, physical, stages } = exportOptions(options);
  if (physical && !designs?.includes(physical.path)) return "Reselect the physical design in Virtual speaker.";
  if (stages?.some(({ codec, kbps }) => !track.codecs.includes(codec) || !BITRATES[codec as CodecId]?.includes(kbps)))
    return "Choose an available file codec in Codec.";
  return filePathIssue(physical ? { ...cfg, chain: { ...cfg.chain, speaker: physical } } : cfg, track.rate, mode, stages);
}

const clock = 48000;
export const usesDsp = (plan: Plan) => plan.a.mode !== "original" || plan.b.mode !== "original";
export function planFor(track: Track, range: [number, number], a: Side, b: Side): Plan {
  const total = Math.floor((track.frames * clock) / track.rate);
  const start = Math.min(Math.max(0, total - 24000), Math.round(range[0] * clock));
  const frames = Math.min(30 * clock, total - start, Math.round(range[1] * clock) - start);
  if (!Number.isSafeInteger(start) || !Number.isSafeInteger(frames) || start < 0 || frames < 24000) {
    throw Error("Select at least half a second of audio.");
  }
  return { start, frames, a, b };
}
function label(side: Side) {
  return [paths[side.mode], ...side.stages.map(stageLabel)].join(" → ");
}
export async function recipeFor(track: Track, plan: Plan, chain: Snapshot) {
  // Identify the chain without writing IR paths or preset names to the recipe.
  const settings = usesDsp(plan) ? await sha256Hex(new TextEncoder().encode(JSON.stringify(chain))) : null;
  return {
    version: "audivane-files-1",
    source: track.digest,
    settings,
    drive_db: usesDsp(plan) ? chain.drive : null,
    opus_mode: "lowdelay",
    ...plan,
  };
}

export async function restoreRecipe(data: unknown, track: Track, chain: Snapshot): Promise<Plan> {
  const invalid = () => Error("Choose a valid recipe for this track and installed codecs.");
  const side = (s: Side): Side => {
    if (
      !s ||
      s.mode === "destination" ||
      typeof s.mode !== "string" ||
      !Object.hasOwn(paths, s.mode) ||
      !Array.isArray(s.stages) ||
      s.stages.length > 2
    )
      throw invalid();
    const stages = s.stages.map((stage) => {
      if (!stage || !track.codecs.includes(stage.codec) || !BITRATES[stage.codec as CodecId]?.includes(stage.kbps))
        throw invalid();
      return { codec: stage.codec, kbps: stage.kbps };
    });
    return { mode: s.mode, stages };
  };
  const r = data as Awaited<ReturnType<typeof recipeFor>>;
  if (
    r?.version !== "audivane-files-1" ||
    r.source !== track.digest ||
    !Number.isSafeInteger(r.start) ||
    !Number.isSafeInteger(r.frames) ||
    r.frames < 24000 ||
    r.frames > 30 * clock ||
    r.start < 0 ||
    r.start + r.frames > Math.floor((track.frames * clock) / track.rate)
  )
    throw invalid();
  const plan = { start: r.start, frames: r.frames, a: side(r.a), b: side(r.b) };
  const expected = await recipeFor(track, plan, chain);
  if (r.opus_mode !== expected.opus_mode || expected.drive_db !== r.drive_db || expected.settings !== r.settings)
    throw Error("Load the original DSP settings before reopening this recipe.");
  return plan;
}

export class Files {
  private readonly owner = crypto.randomUUID();
  private call<T>(name: string, args = {}) {
    return invoke<T>("files_" + name, { owner: this.owner, ...args });
  }
  open() {
    return this.call<Track | null>("open");
  }
  close() {
    return this.call<void>("close");
  }
  cancel() {
    return this.call<void>("cancel");
  }
  async read(track: Track, start: number, frames: number) {
    const buffer = await this.call<ArrayBuffer>("read", { digest: track.digest, start, frames });
    if (buffer.byteLength !== frames * 8) throw Error("Incomplete source audio.");
    return new Float32Array(buffer);
  }
  async prepare(track: Track, pair: Plan, chain: Snapshot): Promise<PreparedPair> {
    const bytes = await this.call<ArrayBuffer>("prepare", {
      digest: track.digest,
      pair,
      chain: usesDsp(pair) ? chain : null,
    });
    if (bytes.byteLength !== pair.frames * 16) throw Error("Incomplete comparison.");
    return {
      a: new Float32Array(bytes, 0, pair.frames * 2),
      b: new Float32Array(bytes, pair.frames * 8, pair.frames * 2),
      labels: [label(pair.a), label(pair.b)],
      identical: JSON.stringify(pair.a) === JSON.stringify(pair.b),
      codecOnly: pair.a.mode === pair.b.mode,
      recipe: await recipeFor(track, pair, chain),
    };
  }
  export(track: Track, options: ExportSettings, chain: Snapshot) {
    return this.call<Delivery | null>("export", {
      digest: track.digest,
      options: exportOptions(options),
      chain: options.mode === "original" ? null : chain,
    });
  }
  save = (value: unknown, recipe = false) => this.call<void>("save_json", { value, recipe });
}
