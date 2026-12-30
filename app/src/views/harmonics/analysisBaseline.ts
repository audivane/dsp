import type { HarmonicsReadout, HarmonicsReadoutPoint } from "../../api/types";

type Reading = Pick<HarmonicsReadout, "rate_hz" | "solver_rate_hz" | "custom_circuits" | "points" | "freq_sweep" | "stale">;

export function baselineReading(readout: Reading | null, fresh: boolean) {
  if (!readout || readout.stale || !fresh) return null;
  return {
    rates: JSON.stringify([readout.rate_hz, readout.solver_rate_hz,
      readout.custom_circuits?.map(c => [c.device, c.solver_rate_hz])]),
    tone: readout.points.find(p => !p.failure && p.freq_hz === 1000 && p.input_dbfs === 0),
    sweep: readout.freq_sweep?.some(p => p.failure) ? undefined : readout.freq_sweep,
  };
}

export type Baseline = NonNullable<ReturnType<typeof baselineReading>> & { key: string };

export function retainedBaseline(base: Baseline | null, key: string | undefined, reading: ReturnType<typeof baselineReading>) {
  // Keep a captured reference during edits until the settled solver rate is known.
  return base && key === base.key && (!reading || reading.rates === base.rates) ? base : null;
}

type Gain = Pick<HarmonicsReadoutPoint, "input_dbfs" | "freq_hz" | "gain_db" | "failure">;

export function baselineGains(tones: Gain[], sweep?: Gain[]) {
  if (!sweep || tones.length < 2 || tones.some(p => p.failure)) return undefined;
  const byFrequency = new Map(sweep.filter(p => !p.failure && p.input_dbfs === tones[0].input_dbfs).map(p => [p.freq_hz, p.gain_db]));
  const gains = tones.map(p => byFrequency.get(p.freq_hz) ?? NaN);
  return gains.every(Number.isFinite) ? gains : undefined;
}
