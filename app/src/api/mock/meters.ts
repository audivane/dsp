// Meters and spectrum, simulated at 30 Hz.

import { profileChannelResponseDb } from "../../lib/eq/eqmath";
import type { Meters, Spectrum } from "../types";
import type { MockDaemon } from "./daemon";

/** An equal-power stereo pair with a slowly varying mid/side spread. */
function mockStereo(t: number) {
  const correlation = 0.6 + 0.25 * Math.sin(t);
  const side_fraction = (1 - correlation) / 2;
  const density = Array.from({ length: 32 * 32 }, (_, i) => {
    const side = i % 32 - 15.5;
    const mid = Math.floor(i / 32) - 15.5;
    return Math.round(255 * Math.exp(-(side ** 2 / side_fraction + mid ** 2 / (1 - side_fraction)) / 96));
  });
  return { correlation, side_fraction, density, epoch: 0 };
}

export const metersMethods = {
  meters(): Meters {
    if (this.music) return this.music.meters(this.abBlind);
    this.phase += 0.033;
    const playing = this.feeding().length > 0 && !this.released;
    const muted = this.volume.muted;
    const chain = this.chainOn();
    const eqGain = this.config.dsp_enabled && chain.eq ? chain.eq.preamp_db + 3 : 0;
    const rawBase = -16 + 4 * Math.sin(this.phase * 0.7) + 2 * Math.sin(this.phase * 2.3);
    const digital = this.activeSink() !== "direct" && this.config.dsp_enabled;
    const ch = (i: number) => {
      if (!playing || muted) return { inP: -120, chain: -120, p: -120, r: -120 };
      const bal = i === 0 ? Math.min(0, -this.volume.balance_db) : Math.min(0, this.volume.balance_db);
      const inP = Math.min(0, rawBase + Math.random() * 7 - (i ? 0.8 : 0));
      const chainP = inP + eqGain;
      // Float peak before the quantizer: after the digital volume, may exceed 0 dBFS.
      const p = chainP + (digital ? this.volume.volume_db + bal : 0);
      return { inP, chain: chainP, p, r: Math.min(0, p) - 9 - Math.random() * 1.5 };
    };
    const l = ch(0);
    const r = ch(1);
    const lim = chain.limiter;
    const dspPath = playing && this.config.dsp_enabled && this.activeSink() !== "direct";
    let limiter: Meters["limiter"];
    if (lim && lim.mode !== "off") {
      // Simulated with a hotter crest than the bars, so the stage has work to do.
      const peak = Math.max(l.p, r.p) + 12;
      let gr = 0;
      if (dspPath) {
        if (lim.mode === "auto_headroom") {
          while (peak - this.limHeadroom > lim.ceiling_dbfs && this.limHeadroom < 12) {
            this.limHeadroom += 0.5;
            this.limEvents++;
          }
          // The limiter alone: the virtual DAC headroom is applied before it and not counted.
          gr = Math.max(0, peak - this.limHeadroom - lim.ceiling_dbfs);
        } else {
          gr = Math.max(0, peak - lim.ceiling_dbfs);
          if (gr > 0.01 && !this.limReducing) this.limEvents++;
          this.limReducing = gr > 0.01;
        }
        for (const c of [l, r]) c.p = Math.min(c.p, lim.ceiling_dbfs);
      }
      limiter = { active: dspPath, headroom_db: dspPath ? this.limHeadroom : 0, learned_db: dspPath ? this.limHeadroom : 0, gain_reduction_db: Math.round(gr * 100) / 100, events: this.limEvents };
    }
    const held = limiter?.active ? limiter.headroom_db : 0;
    if (held !== this.limHeld) {
      this.limHeld = held;
      this.emitStatus();
    }
    if (l.p >= 0) this.clippedCh[0]++;
    if (r.p >= 0) this.clippedCh[1]++;
    this.clipped = this.clippedCh[0] + this.clippedCh[1];
    return {
      peak_db: [l.p, r.p],
      rms_db: [l.r, r.r],
      clipped: this.clipped,
      clipped_ch: [...this.clippedCh],
      input_peak_db: [l.inP, r.inP],
      chain_peak_db: playing && this.config.dsp_enabled && this.activeSink() !== "direct" ? [l.chain, r.chain] : [],
      xruns: 0,
      dsp_load: this.status().dsp_load,
      ...(limiter ? { limiter } : {}),
    };
  },
  spectrum(): Spectrum {
    const rate = this.graphRate();
    const outputRate = this.status().output_rate || rate;
    const fMin = 10;
    const bpo = 24;
    // Like the daemon: each tap up to its own Nyquist (less a little) or
    // 100 kHz, no bin straddling the top.
    const binCount = (r: number) => {
      const top = Math.min(r / 2 - 100, 100000);
      return Math.max(1, Math.floor(bpo * Math.log2(top / fMin) - 0.5) + 1);
    };
    const t = this.phase;
    const levelAt = (i: number, f: number) => {
      const oct = Math.log2(f / 55);
      const tilt = oct > 0 ? -3.0 * oct : -1.2 * Math.abs(oct);
      // Steeper above 20 kHz: little real content up there.
      const ultra = f > 20000 ? -30 * Math.log2(f / 20000) : 0;
      const motion =
        4.5 * Math.sin(t * 1.5 + i * 0.08) +
        3.0 * Math.cos(t * 2.4 - i * 0.13) +
        2.0 * Math.sin(t * 0.7 + Math.log2(f) * 2.0);
      return Math.max(-88, Math.min(-3, -24 + tilt + ultra + motion));
    };
    const tap = (n: number) => {
      const freqs: number[] = [];
      const db: number[] = [];
      for (let i = 0; i < n; i++) {
        const f = fMin * Math.pow(2, i / bpo);
        freqs.push(f);
        db.push(levelAt(i, f));
      }
      return { freqs, db };
    };
    const input = tap(binCount(rate));
    const pre = input.db.map((v) => Math.round(v * 10) / 10);
    // Past the source's Nyquist the output holds only the upsampler's stopband.
    const output = tap(binCount(outputRate));
    const outDb = output.db.map((v, i) => (output.freqs[i] < rate / 2 ? v : -88));
    const chain = this.chainOn();
    let post: number[];
    if (this.config.dsp_enabled && chain.eq) {
      // The EQ runs at the graph rate, below its Nyquist.
      const inBand = output.freqs.filter((f) => f < rate / 2);
      const l = profileChannelResponseDb(chain.eq, 0, rate, inBand);
      const r = profileChannelResponseDb(chain.eq, 1, rate, inBand);
      post = outDb.map((v, i) => Math.round(Math.max(-90, Math.min(0, v + (i < inBand.length ? (l[i] + r[i]) * 0.5 : 0))) * 10) / 10);
    } else {
      post = outDb.map((v) => Math.round(v * 10) / 10);
    }
    return { f_min_hz: fMin, bins_per_octave: bpo, pre, post, rate, stereo: mockStereo(t) };
  },
} satisfies ThisType<MockDaemon>;

export type MetersSlice = typeof metersMethods;
