/** Deterministic signals for the offline music core tests. */

/** Deterministic stereo/mono tone with a given amplitude and frequency. */
export function tone(
  frames: number,
  sampleRate: number,
  frequency: number,
  amplitude = 0.25,
  channels: 1 | 2 = 1,
): Float64Array[] {
  const out: Float64Array[] = [];
  for (let channel = 0; channel < channels; channel += 1) {
    const data = new Float64Array(frames);
    for (let i = 0; i < frames; i += 1) {
      data[i] = amplitude * Math.sin((2 * Math.PI * frequency * i) / sampleRate + channel * 0.1);
    }
    out.push(data);
  }
  return out;
}

/** Deterministic noise-like test signal without Math.random. */
export function noise(frames: number, amplitude = 0.25, channels: 1 | 2 = 1, seed = 0x12345678): Float64Array[] {
  let state = seed >>> 0;
  const next = () => {
    state = (Math.imul(state, 1664525) + 1013904223) >>> 0;
    return state / 0x1_0000_0000;
  };
  const out: Float64Array[] = [];
  for (let channel = 0; channel < channels; channel += 1) {
    const data = new Float64Array(frames);
    for (let i = 0; i < frames; i += 1) data[i] = amplitude * (2 * next() - 1);
    out.push(data);
  }
  return out;
}
