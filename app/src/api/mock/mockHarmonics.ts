// The mock daemon's `harmonics_presets` and `harmonics_readout`: the
// engine's preset data, and closed-form estimates of the readouts (the
// engine simulates the stage; these only have to look plausible in the
// browser).

import presetData from "../../../../crates/protocol/catalog/harmonics_presets.json";
import systemData from "../../../../crates/protocol/catalog/harmonics_systems.json";
import circuitData from "./mockCircuitPresets.json";
import { harmonicsPeakDb, layerDynamic, layerSagDepth, orderShelves } from "../../lib/effects";
import { activeLayers, finalLoadName, graphOrder, networkStage, pathFromConfig } from "../../lib/harmonics/harmonicsDevices";
import { interpAt } from "../../lib/plot/plotView";
import { resolveFlux } from "../../lib/harmonics/fluxLink";
import { circuitResponse, dampingFactor, loadCurve, logFreqs, stageLoad } from "../../lib/harmonics/outputStage";
import type { CircuitPreset, HarmonicsSystem, OutputStage, OutputStageReadout } from "../types";
import type { DitherKind, HarmonicsAliasing, HarmonicsConfig, HarmonicsPreset, HarmonicsReadout, HarmonicsReadoutPoint, HarmonicsSpectrum, HarmonicsSpectrumLine, HarmonicsSpectrumPeak, HarmonicsSpectrumTrace, HarmonicsSpectrumWord, OrderTilt } from "../types";

export const MOCK_HARMONICS_PRESETS = presetData as unknown as HarmonicsPreset[];
// Match the protocol default for stock curves with no enabled field in the source JSON.
export const MOCK_HARMONICS_SYSTEMS = (systemData as unknown as HarmonicsSystem[]).map((system) => ({
    ...system,
    config: { ...system.config, devices: system.config.devices.map((device) =>
      device.kind !== "amplifier" || !device.approximation ? device : {
        ...device, approximation: { ...device.approximation, layers: device.approximation.layers.map((layer) => ({
          ...layer, enabled: layer.enabled ?? true,
        })) },
      }),
    },
  }));
export const MOCK_CIRCUIT_PRESETS = circuitData as unknown as CircuitPreset[];

const FLOOR = -200;
/** The engine's third-octave frequencies, 20 Hz to 20 kHz. */
const SWEEP_FREQS = [20, 25, 31.5, 40, 50, 63, 80, 100, 125, 160, 200, 250, 315, 400, 500, 630, 800, 1000, 1250, 1600, 2000, 2500, 3150, 4000, 5000, 6300, 8000, 10000, 12500, 16000, 20000];
const N = 256;
const db = (v: number) => Math.max(FLOOR, 20 * Math.log10(Math.abs(v)) || FLOOR);

/** Cosine-phase amplitudes [DC, H1..H9] of `f(cos θ)`. */
function project(f: (x: number) => number): number[] {
  const out = new Array(10).fill(0);
  for (let i = 0; i < N; i++) {
    const th = (2 * Math.PI * i) / N;
    const y = f(Math.cos(th));
    for (let k = 0; k < 10; k++) out[k] += y * Math.cos(k * th);
  }
  return out.map((v, k) => (v * (k === 0 ? 1 : 2)) / N);
}

/** |G_k(k f)| of a tilt's shelves (analog Butterworth shelves of order slope / 6, as fundamental frequencies), unity at 1 kHz. */
function tiltGain(o: OrderTilt, f: number): number {
  const shelf = (f: number) => {
    let g = 1;
    if (o.low.db !== 0) {
      const n = (o.low.slope ?? 12) / 6;
      const near = o.low.hz;
      const far = near / Math.pow(10, Math.abs(o.low.db) / (20 * n));
      const [z, p] = o.low.db > 0 ? [near, far] : [far, near];
      g *= Math.sqrt((z ** (2 * n) + f ** (2 * n)) / (p ** (2 * n) + f ** (2 * n)));
    }
    if (o.high.db !== 0) {
      const n = (o.high.slope ?? 6) / 6;
      const near = o.high.hz;
      const far = near * Math.pow(10, Math.abs(o.high.db) / (20 * n));
      const [z, p] = o.high.db > 0 ? [near, far] : [far, near];
      g *= Math.sqrt((1 + (f / z) ** (2 * n)) / (1 + (f / p) ** (2 * n)));
    }
    return g;
  };
  return shelf(f) / shelf(1000);
}

/** Signed harmonic amplitudes H2..H15 relative to the fundamental, for a sine at `amp` and `freq`. */
function harmonics(c: HarmonicsConfig, amp: number, freq: number, trace?: HarmonicsSpectrumTrace): number[] {
  const ordered = graphOrder(c) ?? [];
  const index = trace?.kind === "device" ? ordered.findIndex(({ id }) => id === trace.device) : -1;
  const active = trace?.kind === "device" ? ordered.slice(trace.isolated ? index : 0, index + 1) : ordered;
  const layers = active.flatMap((node) => {
    if (node.kind !== "amplifier" || node.active_model !== "approximation" || !node.approximation) return [];
    const network = node.approximation.output_network;
    return node.approximation.layers.map((layer) => layer.kind === "flux"
      ? { ...resolveFlux(layer, network && networkStage(network, node.approximation?.circuit_fit?.source_ohm ?? node.outputs[0].impedance_ohm)), kind: "flux" as const }
      : layer);
  });
  const h = new Array(14).fill(0);
  for (const l of layers) {
    if (!l.enabled) continue;
    if (l.kind === "chebyshev") {
      const a = l.levels_db.map((v, i) => {
        if (v === null || v === undefined) return 0;
        let s = l.signs[i] === "-" ? -1 : 1;
        if (l.invert_even && i % 2 === 0) s = -s;
        return s * l.amount * Math.pow(10, v / 20);
      });
      // The curve x + Σ a_k T_k(x), read at the drive's operating point.
      const curve = (x: number) => a.reduce((y, ak, i) => y + ak * Math.cos((i + 2) * Math.acos(Math.max(-1, Math.min(1, x)))), x);
      const d = Math.pow(10, l.drive_db / 20);
      const fund = project((x) => curve(d * x))[1];
      const at = project((x) => curve(d * amp * x) / fund);
      for (let k = 0; k < 8; k++) h[k] += (at[k + 2] / amp) * (l.tilt ? tiltGain(orderShelves(l.tilt, k + 2), freq) : 1);
    } else if (l.kind === "flux") {
      const boost = Math.pow(10, l.max_boost_db / 20);
      const shelf = (f: number) => Math.min(boost, Math.max(1, l.corner_hz / f));
      const r = shelf(freq) / shelf(l.calibration_hz);
      h[1] -= Math.pow(10, l.target_h3_db / 20) * amp * amp * r * r;
    } else if (l.kind === "hysteresis" && l.amount > 0) {
      // Blend Rayleigh pinning (~amp) and Langevin knee (~amp²) by width/saturation.
      const base = Math.pow(10, l.target_h3_db / 20) * l.amount;
      const pin = l.width * (1 - 0.6 * l.saturation);
      h[1] -= base * (pin * amp + (1 - pin) * amp * amp);
      h[3] += base * 0.15 * amp * amp;
    }
  }
  // Series: a rough stand-in for the cross terms above H9.
  if (layers.filter((l) => l.enabled).length > 1)
    for (let k = 8; k < 14; k++) h[k] += (1e-4 * amp * amp) / (k - 6);
  return h;
}

/** GedLee Gm of the static curve with harmonic levels `h` (H2..H15). */
function gedleeGm(h: number[]): number {
  const c = (x: number) => h.reduce((y, hk, i) => y + hk * Math.cos((i + 2) * Math.acos(x)), x);
  const M = 400;
  const e = 1e-3;
  let sum = 0;
  for (let i = 1; i < M; i++) {
    const x = -1 + (2 * i) / M;
    if (Math.abs(x) > 1 - 2 * e) continue;
    const d2 = (c(x + e) - 2 * c(x) + c(x - e)) / (e * e);
    const w = Math.cos((Math.PI * x) / 2) ** 2;
    sum += (w * d2) ** 2 * (2 / M);
  }
  return Math.sqrt(sum);
}

function point(c: HarmonicsConfig, input_dbfs: number, freq_hz: number, rate: number): HarmonicsReadoutPoint {
  const all = c.enabled ? harmonics(c, Math.pow(10, input_dbfs / 20), freq_hz) : new Array(14).fill(0);
  // Orders above Nyquist fold back: listed apart, out of the harmonics and THD.
  const above = (i: number) => (i + 2) * freq_hz > rate / 2;
  const h = all.map((v, i) => (above(i) ? 0 : v));
  const aliased = all.flatMap((v, i) => {
    if (!above(i) || db(v) <= FLOOR) return [];
    const f = ((i + 2) * freq_hz) % rate;
    return [{ order: i + 2, freq_hz: Math.min(f, rate - f), level_db: db(v) }];
  });
  const thd = Math.sqrt(h.reduce((s, v) => s + v * v, 0));
  // Nothing trims the stage: the fundamental passes at about unity.
  const gain_db = 0;
  const p: HarmonicsReadoutPoint = { input_dbfs, freq_hz, thd_db: db(thd), gedlee_gm: gedleeGm(h), harmonics_db: h.map(db) as HarmonicsReadoutPoint["harmonics_db"], gain_db };
  if (aliased.length) p.aliased = aliased;
  return p;
}

/** The measured aliasing, roughly: the orders of a 0 dBFS 20 kHz tone that
 * fold into 20 Hz–20 kHz (H2–H15 of the curve), and a tape layer below
 * its clean rate at about −40 dBc. */
function mockAliasing(c: HarmonicsConfig, rate: number): HarmonicsAliasing {
  const tone_hz = 20000;
  const folded = c.enabled ? (point(c, 0, tone_hz, rate).aliased ?? []).filter((a) => a.freq_hz >= 20 && a.freq_hz <= 20000) : [];
  const power = folded.reduce((s, a) => s + Math.pow(10, a.level_db / 10), 0);
  const worst = folded.reduce<(typeof folded)[number] | undefined>((t, a) => (!t || a.level_db > t.level_db ? a : t), undefined);
  const level_db = power > 0 ? Math.max(FLOOR, 10 * Math.log10(power)) : FLOOR;
  return { tone_hz, level_db, worst_hz: worst?.freq_hz ?? 0, worst_db: worst?.level_db ?? FLOOR, warn: level_db > -60 };
}

/**
 * The volume at which a full-scale source clips the path's amp, roughly: a
 * stock amp clips at 0 dB on the knob, its Gain moves that down, a trim
 * before the volume point up. None without a gain device or with the
 * volume after the path.
 */
export function mockAmpClipDb(c: HarmonicsConfig | null | undefined): number | undefined {
  if (!c?.enabled || c.volume_position?.kind === "after_harmonics") return undefined;
  const amps = (graphOrder(c) ?? []).filter((d) => d.kind === "amplifier" && !(d.approximation?.layers.some((l) => l.kind === "hysteresis") && !d.circuit));
  if (!amps.length) return undefined;
  const gain = c.amp_gain === "plus6" ? 6 : c.amp_gain === "plus3" ? 3 : 0;
  const trims = amps.reduce((t, d) => t - (d.kind === "amplifier" ? d.trim_db ?? 0 : 0), 0);
  return Math.round((0.4 * (amps.length - 1) - gain + trims) * 10) / 10 - 0.2;
}

/** `sweepFreq` / `sweepLevel`: the sweeps' one tone and level (as `sweep_freq_hz` / `sweep_level_dbfs`). */
export function mockHarmonicsReadout(c: HarmonicsConfig, rate: number, sweep: boolean, sweepFreq?: number, sweepLevel?: number): HarmonicsReadout {
  const freqs = [1000, 40];
  const points = [0, -18].flatMap((l) => freqs.map((f) => point(c, l, f, rate)));
  // Tape layers run oversampled: no clean rate to fall below.
  const res: HarmonicsReadout = {
    rate_hz: rate,
    level_vs_off_db: c.enabled && (graphOrder(c) ?? []).some((d) => d.kind === "amplifier") ? 0.2 : 0,
    peak_gain_db: c.enabled ? harmonicsPeakDb({ dc_block: c.dc_block, layers: activeLayers(c) }) : 0,
    small_signal_gain_db: 0,
    aliasing: mockAliasing(c, rate),
    points,
  };
  const clip = mockAmpClipDb(c);
  if (clip !== undefined) {
    res.amp_clip_db = clip;
    if (c.amp_protection === "limiter" && clip < 0) res.amp_protection_db = clip - 1;
  }
  const path = pathFromConfig(c);
  const final = path?.devices.at(-1);
  const load = path?.termination;
  if (load) res.circuit_load = finalLoadName(load);
  if (c.enabled && final?.kind === "amplifier" && final.active_model === "circuit" && final.circuit?.solver_rate === "output") res.solver_rate_hz = rate;
  const network = c.enabled && final?.kind === "amplifier" && final.active_model === "approximation" ? final.approximation?.output_network : undefined;
  const os = network && final?.kind === "amplifier" && load?.kind === "speaker"
    ? mockOutputStage({ ...networkStage(network, final.approximation?.circuit_fit?.source_ohm ?? final.output.impedance_ohm), load: load.load }, rate) : undefined;
  if (os) {
    res.output_stage = os;
    res.peak_gain_db += os.peak_gain_db;
  }
  if (sweep) {
    if (sweepFreq !== undefined && !(sweepFreq >= 10 && sweepFreq <= 20000)) throw new Error(`harmonics: sweep_freq_hz must be in 10..=20000 (got ${sweepFreq})`);
    if (sweepLevel !== undefined && !(sweepLevel >= -120 && sweepLevel <= 0)) throw new Error(`harmonics: sweep_level_dbfs must be in -120..=0 (got ${sweepLevel})`);
    res.sweep = (sweepFreq !== undefined ? [sweepFreq] : freqs).flatMap((f) => Array.from({ length: 21 }, (_, i) => point(c, -40 + 2 * i, f, rate)));
    res.freq_sweep = (sweepLevel !== undefined ? [sweepLevel] : [0, -18]).flatMap((l) => SWEEP_FREQS.map((f) => {
      const measured = point(c, l, f, rate);
      if (os) measured.gain_db = interpAt(os.freqs_hz, os.response_db, f) ?? measured.gain_db;
      return measured;
    }));
    // Approximate the under-load readout using the layer with the deepest
    // sag (depth × amount). Rail compression drives its curve harder as
    // the sine's level rises.
    const layers = activeLayers(c);
    const sag = Math.max(0, ...layers.map((l) => (l.kind === "chebyshev" && l.enabled ? layerSagDepth(l, layers) : 0)));
    if (c.enabled && layers.some((l) => layerDynamic(l, layers)))
      res.under_load = res.sweep.map((p) => {
        const drop = sag * Math.pow(10, p.input_dbfs / 20);
        const harmonics_db = p.harmonics_db.map((h, k) => (h <= -199 ? h : h + (k + 1) * drop)) as HarmonicsReadoutPoint["harmonics_db"];
        return { ...p, thd_db: p.thd_db + drop, harmonics_db };
      });
  }
  return res;
}

/** The engine's dither variances (LSB², unshaped), for the mock floor. */
const DITHER_VAR: Partial<Record<DitherKind, number>> = { none: 0, feedback1: 1 / 24, rectangular: 1 / 3, gaussian: 0.108149, highpass_tpdf: 0.0457 };
const SPECTRUM_POINTS = 2048;

/**
 * The mock daemon's `harmonics_spectrum`: H2–H15 of the readout's estimate
 * where they land (folded above Nyquist), each one bin of the exact
 * (unwindowed) spectrum, and the output word's floor as the engine computes it.
 */
export function mockHarmonicsSpectrum(c: HarmonicsConfig, rate: number, freqHz: number, levelDbfs: number, traces: HarmonicsSpectrumTrace[], word: HarmonicsSpectrumWord): HarmonicsSpectrum {
  if (!(freqHz >= 10 && freqHz <= 0.45 * rate)) throw new Error(`harmonics: freq_hz must be in 10..=${0.45 * rate} (got ${freqHz})`);
  if (!(levelDbfs >= -120 && levelDbfs <= 0)) throw new Error(`harmonics: level_dbfs must be in -120..=0 (got ${levelDbfs})`);
  const size = (width: number) => Math.min(1 << 19, Math.max(1 << 12, 2 ** Math.ceil(Math.log2(rate / width))));
  const active = c.enabled || traces.some((trace) => trace.kind === "device");
  const tape = active && c.devices.some((device) =>
    device.kind === "amplifier" && device.active_model === "approximation"
      && device.approximation?.layers.some((layer) => layer.kind === "hysteresis" && layer.enabled && layer.amount > 0));
  let n = size(0.75);
  if (tape) {
    const limit = 2 ** Math.floor(Math.log2(rate * 0.7));
    const previousSize = size(Math.min(12, Math.max(1, freqHz / 16)));
    n = Math.min(n, Math.max(limit, previousSize));
  }
  const binHz = rate / n;
  const bin = Math.min(n / 2 - 1, 2 * Math.floor(freqHz / (2 * binHz)) + 1);
  const f0 = bin * binHz;
  const amp = Math.pow(10, levelDbfs / 20);
  const nyq = rate / 2;
  const freqs = Array.from({ length: SPECTRUM_POINTS }, (_, i) => 10 * Math.pow(nyq / 10, i / (SPECTRUM_POINTS - 1)));
  const lsb = Math.pow(2, 1 - word.bits);
  const noise = lsb * lsb * (1 / 12 + (DITHER_VAR[word.dither] ?? 1 / 6));
  // The source word's noise (TPDF), riding the tone in.
  const srcLsb = word.source_bits ? Math.pow(2, 1 - word.source_bits) : 0;
  const srcNoise = srcLsb * srcLsb * (1 / 12 + 1 / 6);
  const lines: HarmonicsSpectrumLine[] = (traces.length ? traces : [{ kind: "stage" } as HarmonicsSpectrumTrace]).map((trace) => {
    const h = c.enabled ? harmonics(c, amp, f0, trace) : new Array(14).fill(0);
    const gain_db = 0;
    const peaks: HarmonicsSpectrumPeak[] = h.flatMap((v, i) => {
      const level_db = db(v);
      if (level_db <= FLOOR) return [];
      const k = i + 2;
      const raw = (k * f0) % rate;
      return [{ order: k, freq_hz: Math.min(raw, rate - raw), level_db, aliased: k * f0 > nyq }];
    });
    const all = [{ freq_hz: f0, level_db: 0 }, ...peaks];
    const half = Math.sqrt(freqs[1] / freqs[0]);
    const out = amp * Math.pow(10, gain_db / 20);
    const fundP = (out * out) / 2;
    const relNoise = noise / fundP + srcNoise / ((amp * amp) / 2);
    const floorDb = relNoise > 0 ? 10 * Math.log10((relNoise * 2) / n) : -250;
    // A rough stand-in for the engine's noise draw: a fixed-seed band around the floor.
    let seed = 0x5eed;
    const rnd = () => ((seed = (seed * 1103515245 + 12345) & 0x7fffffff) / 0x7fffffff);
    const levels_lo_db: number[] = [];
    const levels_db = freqs.map((f) => {
      let v = -250;
      for (const p of all) {
        // Peak held over the point's span, as the engine plots it.
        if (p.freq_hz >= f / half && p.freq_hz < f * half) v = Math.max(v, p.level_db);
      }
      const bins = Math.max(1, (f * half - f / half) / binHz);
      const top = floorDb + Math.min(6, Math.log10(bins + 1) * 4) * rnd() + 1;
      const bottom = floorDb - 1 - Math.min(12, Math.log10(bins + 1) * 8) * rnd();
      levels_lo_db.push(Math.round(bottom * 100) / 100);
      return Math.round(Math.max(v, top) * 100) / 100;
    });
    const thd = peaks.filter((p) => !p.aliased).reduce((s, p) => s + Math.pow(10, p.level_db / 10), 0);
    const band = peaks.filter((p) => p.freq_hz >= 20 && p.freq_hz <= 20000).reduce((s, p) => s + Math.pow(10, p.level_db / 10), 0);
    const bandFrac = Math.max(0, (Math.min(20000, nyq) - 20) / nyq);
    const p10 = (p: number, floor: number) => (p > 0 ? Math.max(floor, 10 * Math.log10(p)) : floor);
    const wave = Array.from({ length: 512 }, (_, i) => {
      const th = (2 * Math.PI * i) / 512;
      return amp * Math.pow(10, gain_db / 20) * (Math.cos(th) + h.reduce((y, hk, k) => y + hk * Math.cos((k + 2) * th), 0));
    });
    return {
      trace,
      gain_db,
      thd_db: p10(thd, FLOOR),
      thd_n_db: p10(band + relNoise * bandFrac, FLOOR),
      // Unwindowed: a partial of peak A gives |X| = A n / 2, white noise E|X|² = σ² n.
      floor_db: p10((relNoise * 2) / n, -250),
      levels_db,
      levels_lo_db,
      peaks,
      wave,
    };
  });
  return { rate_hz: rate, freq_hz: f0, level_dbfs: levelDbfs, bin_hz: binHz, word, freqs_hz: freqs, lines };
}

/**
 * The output stage's readout: the circuit itself (the engine fits a filter
 * to it; here the "realised" response is the circuit with a small ripple
 * near the top of the band at 44.1 and 48 kHz, as the engine's fit shows).
 */
function mockOutputStage(s: OutputStage, rate: number): OutputStageReadout | undefined {
  const curve = loadCurve(stageLoad(s));
  if (!curve) return undefined;
  const freqs = logFreqs(10, Math.min(40000, rate / 2), 240);
  const r = circuitResponse(s, curve, freqs);
  const slow = rate < 88200;
  const response = r.db.map((v, i) => v + (slow ? 0.15 * Math.max(0, Math.log2(freqs[i] / 10000)) * Math.sin(freqs[i] / 1500) : 0));
  const err = freqs.reduce((m, f, i) => (f >= 20 && f <= 20000 ? Math.max(m, Math.abs(response[i] - r.db[i])) : m), 0);
  const peak = Math.max(0, ...response);
  const round = (v: number) => Math.round(v * 1000) / 1000;
  const out: OutputStageReadout = {
    freqs_hz: freqs.map(round),
    response_db: response.map(round),
    target_db: r.db.map(round),
    load_ohm: r.loadOhm.map(round),
    load_deg: r.loadDeg.map(round),
    source_ohm: r.sourceOhm.map((v) => Math.round(v * 1e5) / 1e5),
    reference_db: r.referenceDb,
    fit_error_db: Math.max(0.004, err),
    fit_error_deg: Math.max(0.05, err * 6),
    poles: (s.low_hz ? 1 : 0) + (s.high ? 2 : 0) + 4,
    peak_gain_db: peak * 1.1 + 0.02,
    above_band_db: -0.5,
  };
  if (slow) out.phase_reference = "minimum_phase";
  const df = dampingFactor(s);
  if (df !== null) out.damping_factor = df;
  return out;
}
