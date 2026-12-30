import {
  DEFAULT_SPECTRUM_PREFS, SPEC_ATTACK_S, SPEC_RELEASE_S, SPECTRUM_SMOOTHINGS,
  type SpectrumSmoothing, type SpectrumTap,
} from "../../lib/plot/spectrum";

const KEY = "avdsp-visualizer";

export const settings = {
  attack: { label: "Attack", unit: "ms", values: [10, 25, 50, 100] },
  release: { label: "Release", unit: "ms", values: [100, 200, 300, 500, 750, 1000] },
  range: { label: "Range", unit: "dB", values: [60, 90, 120] },
  seconds: { label: "Spectrogram", unit: "s", values: [0, 3, 6, 12] },
};

export type VisualizerPrefs = Record<keyof typeof settings, number> & {
  tap: SpectrumTap;
  smoothing: SpectrumSmoothing;
  peakHold: boolean;
};

export const defaults: VisualizerPrefs = {
  tap: DEFAULT_SPECTRUM_PREFS.tap,
  smoothing: DEFAULT_SPECTRUM_PREFS.smoothing,
  peakHold: false,
  attack: SPEC_ATTACK_S * 1000,
  release: SPEC_RELEASE_S * 1000,
  range: 90,
  seconds: 6,
};

export const settingKeys = Object.keys(settings) as (keyof typeof settings)[];

export function loadVisualizerPrefs(): VisualizerPrefs {
  const prefs = { ...defaults };
  try {
    const p: Partial<VisualizerPrefs> = JSON.parse(localStorage.getItem(KEY) ?? "{}");
    if (p.tap === "post" || p.tap === "pre" || p.tap === "both") prefs.tap = p.tap;
    if (p.smoothing && SPECTRUM_SMOOTHINGS.includes(p.smoothing)) prefs.smoothing = p.smoothing;
    if (typeof p.peakHold === "boolean") prefs.peakHold = p.peakHold;
    for (const key of settingKeys) {
      const value = p[key];
      if (value != null && settings[key].values.includes(value)) prefs[key] = value;
    }
  } catch { /* Storage unavailable or malformed. */ }
  return prefs;
}

export function saveVisualizerPrefs(prefs: VisualizerPrefs) {
  try {
    localStorage.setItem(KEY, JSON.stringify(prefs));
  } catch { /* Storage unavailable. */ }
}
