// Stem playback in the browser mock: three bundled models, two installed
// models, the import of a third, and a stage that is active whenever it is
// enabled with a model.

import type { Band, EngineConfig, SetStemsParams, StemControl, StemDynamics, StemName, StemsConfig, StemsImport, StemsModelInfo, StemsStatus } from "../types";
import { DEFAULT_STEMS, STEM_GAIN, applyStemsPatch, bank, compressorOut, control, dynamicsNeutral, layoutStems, residualOf, silentFallback } from "../../lib/stems";

const nativeModel = (id: string, name: string, bytes: number, alignment = 128): StemsModelInfo => ({
  id,
  name,
  notice: "Native Audivane Stems. Separation runs on this computer at full precision.",
  layouts: ["four", "six"],
  stage1: "r48",
  alignment,
  sample_rate: 44100,
  bytes,
  bundled: true,
  error: null,
});

const MODELS: StemsModelInfo[] = [
  nativeModel("bundled-stems", "Audivane Stems 1.0 Small", 5_677_689),
  nativeModel("bundled-stems-medium", "Audivane Stems 1.0 Medium", 27_402_655),
  nativeModel("bundled-stems-quality", "Audivane Stems 1.0 Quality", 27_403_302, 1024),
  {
    id: "four-3f2a9c1e7b44",
    name: "Example four-stem model (split)",
    notice: "Example notice: the model's licence and origin are shown here.",
    layouts: ["four", "six"],
    stage1: "split",
    alignment: 128,
    sample_rate: 44100,
    bytes: 47_024_706,
    bundled: false,
    error: null,
  },
  {
    id: "four-91d0c55a2e10",
    name: "Example combined model",
    notice: "",
    layouts: ["four"],
    stage1: "combined",
    alignment: 128,
    sample_rate: 44100,
    bytes: 31_942_065,
    bundled: false,
    error: null,
  },
];

interface StemsMock {
  models: StemsModelInfo[];
  import: StemsImport | null;
  nextImport: number;
}

const state = new WeakMap<object, StemsMock>();

function mock(owner: object): StemsMock {
  let s = state.get(owner);
  if (!s) {
    s = { models: MODELS.map((m) => ({ ...m })), import: null, nextImport: 0 };
    state.set(owner, s);
  }
  return s;
}

export function mockStemsModels(owner: object): StemsModelInfo[] {
  return mock(owner).models.map((m) => ({ ...m }));
}

export function mockSetStems(cfg: EngineConfig, params: SetStemsParams, bad: (m: string) => never): void {
  for (const [k, v] of Object.entries(params ?? {})) if (v === null) bad(`invalid type: null, expected a value for ${k}`);
  const next = applyStemsPatch(cfg.stems ?? DEFAULT_STEMS, params ?? {});
  const r = next.residual;
  if (r) {
    if (r.gain_db < STEM_GAIN.min || r.gain_db > STEM_GAIN.max) bad(`stems.residual.gain_db must be between ${STEM_GAIN.min} and ${STEM_GAIN.max} dB (got ${r.gain_db})`);
    if ((r.eq ?? []).length || r.stereo || r.dynamics) bad("stems.residual takes gain and mute only");
  }
  for (const b of [next.four ?? {}, next.six ?? {}]) {
    for (const [stem, c] of Object.entries(b)) {
      if (!c) continue;
      if (c.gain_db < STEM_GAIN.min || c.gain_db > STEM_GAIN.max) bad(`stems.${stem}.gain_db must be between ${STEM_GAIN.min} and ${STEM_GAIN.max} dB (got ${c.gain_db})`);
      if ((c.eq ?? []).length > 4) bad(`stems.${stem}.eq: ${(c.eq ?? []).length} bands is more than the 4 supported`);
      for (const band of c.eq ?? []) if (Math.abs(band.gain_db) > 12) bad(`stems.${stem}.eq gain_db must be between -12 and 12 dB (got ${band.gain_db})`);
      const sx = c.stereo;
      if (sx) {
        if (!(sx.width >= 0 && sx.width <= 2)) bad(`stems.${stem}.stereo.width must be between 0 and 2 (got ${sx.width})`);
        if (!(sx.width_corner_hz >= 200 && sx.width_corner_hz <= 2000)) bad(`stems.${stem}.stereo.width_corner_hz must be between 200 and 2000 Hz (got ${sx.width_corner_hz})`);
        if (!(sx.pan >= -1 && sx.pan <= 1)) bad(`stems.${stem}.stereo.pan must be between -1 and 1 (got ${sx.pan})`);
      }
      const d = c.dynamics;
      if (d) {
        const check = (field: string, v: number, lo: number, hi: number, unit: string) => {
          if (!(v >= lo && v <= hi)) bad(`stems.${stem}.dynamics.${field} must be between ${lo} and ${hi}${unit} (got ${v})`);
        };
        check("threshold_db", d.threshold_db, -60, 0, " dB");
        check("ratio", d.ratio, 1, 20, "");
        check("attack_ms", d.attack_ms, 0.1, 200, " ms");
        check("release_ms", d.release_ms, 5, 2000, " ms");
        check("knee_db", d.knee_db, 0, 24, " dB");
        check("makeup_db", d.makeup_db, 0, 24, " dB");
      }
    }
  }
  if (next.enabled && !next.model) bad("choose a stem model before enabling stems");
  cfg.stems = next;
}

export function mockImportStems(owner: object, path: string, bad: (m: string) => never): { import: number } {
  const s = mock(owner);
  if (s.import?.state === "running") bad("a model import is already running");
  if (!path.startsWith("/")) bad("the model folder must be an absolute path");
  const n = ++s.nextImport;
  s.import = { state: "running", n, step: "checking the graphs" };
  setTimeout(() => {
    const id = "four-0c7e4d2b9a61";
    if (!s.models.some((m) => m.id === id)) s.models.push({ ...MODELS.find((m) => m.stage1 === "combined")!, id, name: path.split("/").pop() || "Imported model" });
    s.import = { state: "done", n, id };
  }, 800);
  return { import: n };
}

export function mockRemoveStems(owner: object, cfg: EngineConfig, id: string, bad: (m: string) => never): void {
  if (id.startsWith("bundled-")) bad("the bundled model is part of the app and cannot be removed");
  if (cfg.stems?.model === id) bad("the model is selected; choose another or none first");
  const s = mock(owner);
  const i = s.models.findIndex((m) => m.id === id);
  if (i < 0) bad(`model ${id} is not installed`);
  s.models.splice(i, 1);
}

export function mockStemsStatus(owner: object, cfg: EngineConfig, playing: boolean, deadlineMs = cfg.quantum / 48): StemsStatus {
  const c = cfg.stems ?? DEFAULT_STEMS;
  const s = mock(owner);
  const model = s.models.find((m) => m.id === c.model);
  const on = c.enabled && !!model;
  // A compressor pulling a few dB, varying with time.
  const gain_reduction_db: StemsStatus["gain_reduction_db"] = {};
  if (on) {
    for (const [stem, sc] of Object.entries(bank(c))) {
      if (sc && !dynamicsNeutral(sc.dynamics)) {
        const d = sc.dynamics!;
        gain_reduction_db[stem as keyof typeof gain_reduction_db] = playing ? Math.max(0, (1 - 1 / d.ratio) * (-12 - d.threshold_db) * (0.8 + 0.4 * Math.random())) : 0;
      }
    }
  }
  return {
    enabled: c.enabled,
    state: !c.enabled ? "off" : !model ? "error" : playing ? "active" : "idle",
    model: c.model ?? null,
    layout: c.layout,
    // One processing block plus model latency and the guard.
    latency_ms: on ? deadlineMs + (model?.bundled ? 11 : 18) : 0,
    deadline_ms: on ? deadlineMs : 0,
    adjusted: null,
    engine: on
      ? model?.bundled
        ? { kind: "native", precision: "full", threads: 1, reason: c.precision === "efficient" ? "Native tensor bundles run at full precision" : null }
        : { kind: "tract", precision: "full", threads: 3, reason: "the native engine does not support this model's architecture" }
      : null,
    misses: 0,
    fallback_ms: 0,
    resets: 0,
    hop_ms_p99: on && playing ? 14.4 : 0,
    hop_ms_max: on && playing ? 21 : 0,
    cpu_share: on && playing ? 0.8 : 0,
    peak_db: -6,
    silent_fallback: c.enabled && silentFallback(c),
    gain_reduction_db,
    error: c.enabled && !model ? `model ${c.model} is not installed` : null,
    import: s.import,
  };
}

const band = (kind: Band["kind"], freq_hz: number, gain_db: number, q: number): Band => ({ kind, freq_hz, gain_db, q, enabled: true });
const comp = (threshold_db: number, ratio: number): StemDynamics => ({ enabled: true, threshold_db, ratio, attack_ms: 10, release_ms: 150, knee_db: 6, makeup_db: 0 });

/** The browser demo's opening mix: stems on, with a few strips already shaped. */
export function demoStems(): StemsConfig {
  const vocals: StemControl = { gain_db: 1.5, muted: false, eq: [band("peaking", 250, -2, 1.2), band("peaking", 3000, 2.5, 1), band("high_shelf", 10000, 1.5, 0.7)], dynamics: comp(-22, 2.5) };
  const drums: StemControl = { gain_db: 0, muted: false, eq: [], dynamics: comp(-18, 3) };
  const bass: StemControl = { gain_db: -2, muted: false, eq: [band("low_shelf", 80, 3, 0.7)] };
  const other: StemControl = { gain_db: -1, muted: false, eq: [], stereo: { width: 1.2, width_shape: "above_bass", width_corner_hz: 700, pan: 0, crossfeed: "none" } };
  return {
    ...DEFAULT_STEMS,
    enabled: true,
    model: MODELS[0].id,
    four: { drums, bass, vocals, other },
    six: {
      drums,
      bass,
      vocals,
      guitar: { gain_db: -1.5, muted: false, eq: [], stereo: { width: 1, width_shape: "flat", width_corner_hz: 700, pan: -0.25, crossfeed: "none" } },
      piano: { gain_db: 0, muted: false, eq: [band("peaking", 400, -1.5, 1.4)], stereo: { width: 1.3, width_shape: "flat", width_corner_hz: 700, pan: 0.1, crossfeed: "none" } },
      other,
    },
    residual: { gain_db: -6, muted: false, eq: [] },
  };
}

/** A repeatable pseudo-random value in [0, 1) for `n`. */
const hash = (n: number) => {
  const x = Math.sin(n * 127.1 + 311.7) * 43758.5453;
  return x - Math.floor(x);
};

/** Each stem's level before its compressor and fader at `t` seconds, dBFS: a plausible 120 BPM song. */
function sourceDb(stem: StemName | "residual", t: number): number {
  const beat = t / 0.5;
  const inBeat = beat - Math.floor(beat);
  const jitter = (rate: number, depth: number) => (hash(Math.floor(t * rate)) - 0.5) * depth;
  switch (stem) {
    case "drums": {
      const hit = Math.exp(-inBeat / 0.12);
      const snare = Math.floor(beat) % 2 === 1 ? 2 : 0;
      return -20 + 16 * hit + snare + jitter(30, 2);
    }
    case "bass":
      return -15 + 3 * Math.exp(-inBeat / 0.4) + 1.5 * Math.sin(t * 1.3) + jitter(15, 1.5);
    case "vocals": {
      const phrase = (t % 6) / 6;
      const sung = phrase < 0.75 ? 1 : 0;
      return sung ? -16 + 5 * Math.abs(Math.sin(t * 9.5)) + jitter(12, 3) : -58 + jitter(10, 4);
    }
    case "guitar":
      return -20 + 6 * Math.exp(-((t % 1) / 0.35)) + jitter(20, 2);
    case "piano":
      return -23 + 8 * Math.exp(-((t % 0.75) / 0.3)) + jitter(8, 1.5);
    case "other":
      return -19 + 3 * Math.sin(t * 0.7) + 3 * Math.exp(-inBeat / 0.25) + jitter(20, 2);
    case "residual":
      return -32 + jitter(25, 5);
  }
}

/**
 * Demo meters: each strip's output peak (dBFS, -Infinity when silent) and
 * its compressor's gain reduction (dB) at `t` seconds. The engine reports
 * no per-stem levels; only the browser demo shows them.
 */
export function demoStemFrame(cfg: StemsConfig, playing: boolean, t: number): Partial<Record<StemName | "residual", { peak: number; gr: number }>> {
  const out: Partial<Record<StemName | "residual", { peak: number; gr: number }>> = {};
  const stems = layoutStems(cfg.layout);
  for (const s of [...stems, "residual" as const]) {
    const c = s === "residual" ? residualOf(cfg) : control(cfg, s);
    const silent = !playing || c.muted;
    if (silent) {
      out[s] = { peak: -Infinity, gr: 0 };
      continue;
    }
    const lift = (c.eq ?? []).reduce((a, b) => a + (b.enabled ? Math.max(0, b.gain_db) * 0.3 : 0), 0);
    const inDb = sourceDb(s, t) + lift;
    const d = c.dynamics && !dynamicsNeutral(c.dynamics) ? c.dynamics : null;
    const gr = d ? Math.max(0, inDb - (compressorOut(d, inDb) - d.makeup_db)) : 0;
    out[s] = { peak: inDb - gr + (d?.makeup_db ?? 0) + c.gain_db, gr };
  }
  return out;
}
