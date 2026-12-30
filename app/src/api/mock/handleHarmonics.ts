// The harmonics calls: the stage setter, presets and systems, fits, readouts and the live meter. One slice of the call dispatcher (`handle.ts`): returns
// UNHANDLED for methods it does not own. Methods that throw through
// `bad` carry `this: MockDaemon`: TypeScript drops `never`-call narrowing
// when `this` comes from ThisType.

import { clone } from "./fixtures";
import { MOCK_CIRCUIT_PRESETS, MOCK_HARMONICS_PRESETS, MOCK_HARMONICS_SYSTEMS, mockHarmonicsReadout, mockHarmonicsSpectrum } from "./mockHarmonics";
import { defaultHarmonics } from "../../lib/effects";
import { mockHarmonicsLive } from "./mockHarmonicsLive";
import { mockFitSources } from "./harmonicsFit";
import { mockCustomFaults, mockCustomImport, mockCustomLive, mockCustomReadouts } from "./customCircuit";
import type { MockDaemon } from "./daemon";
import { UNHANDLED, unhandled, type HandleContext } from "./handleContext";

export const harmonicsHandleMethods = {
  handleHarmonics(this: MockDaemon, ctx: HandleContext) {
    const { call, cfg, mutate } = ctx;
    switch (call.method) {
      case "set_harmonics":
        if (mockCustomLive.accepts(cfg.chain.harmonics, call.params, cfg.dsp_enabled, !!cfg.ab)) {
          const next = clone(call.params)!;
          // Only values changed: the wiring checked out before; the values are admitted later.
          mockCustomLive.submit(next, this.status().output_rate || 48_000, () => this.config.chain.harmonics,
            (harmonics) => { this.config.chain = { ...this.config.chain, harmonics }; this.emitConfig(); }, () => this.emitStatus());
          return null;
        }
        mockCustomLive.rebuilt();
        return mutate(() => {
          const chain = { ...cfg.chain, harmonics: clone(call.params) };
          this.validateChain(chain);
          cfg.chain = chain;
        });
      case "harmonics_presets":
        return clone(MOCK_HARMONICS_PRESETS);
      case "harmonics_systems":
        return clone(MOCK_HARMONICS_SYSTEMS);
      case "harmonics_circuit_presets":
        return clone(MOCK_CIRCUIT_PRESETS);
      case "harmonics_stock_curve_gain": {
        const { config, device_id } = call.params;
        const device = config.devices.find(({ id }) => id === device_id);
        const curve = device?.kind === "amplifier" ? device.approximation?.layers[0] : undefined;
        if (curve?.kind !== "chebyshev") this.bad("the parametric model must have one Chebyshev curve");
        return -curve.drive_db;
      }
      case "harmonics_fit_sources":
        return mockFitSources(call.params.config);
      case "harmonics_custom_import":
        return mockCustomImport(call.params, this.status().output_rate || 48_000);
      case "harmonics_fit_start":
        return this.harmonicsFits.start(call.params.config, call.params.device_id);
      case "harmonics_fit_poll":
        return this.harmonicsFits.poll(call.params.job);
      case "harmonics_fit_cancel":
        return this.harmonicsFits.cancel(call.params.job);
      case "harmonics_fit_apply":
        return mutate(() => {
          const harmonics = this.harmonicsFits.apply(cfg.chain.harmonics, call.params.job);
          const chain = { ...cfg.chain, harmonics };
          this.validateChain(chain);
          cfg.chain = chain;
        });
      case "harmonics_readout": {
        const q = call.params ?? {};
        if (q.config) this.validateChain({ ...cfg.chain, harmonics: q.config });
        const h = q.config ?? cfg.chain.harmonics ?? { ...defaultHarmonics(), enabled: false };
        const rate = this.status().output_rate || 96000;
        const readout = mockHarmonicsReadout(h, rate, !!q.sweep, q.sweep_freq_hz, q.sweep_level_dbfs);
        const custom = mockCustomReadouts(h, rate);
        return {
          ...readout,
          ...(custom.length ? { custom_circuits: custom } : {}),
          ...(custom.length && mockCustomLive.pending() ? { stale: true } : {}),
        };
      }
      case "harmonics_spectrum": {
        const q = call.params;
        if (q.config) this.validateChain({ ...cfg.chain, harmonics: q.config });
        const h = q.config ?? cfg.chain.harmonics ?? { ...defaultHarmonics(), enabled: false };
        const rate = this.status().output_rate || 96000;
        const out = cfg.chain.output;
        const spectrum = mockHarmonicsSpectrum(h, rate, q.freq_hz, q.level_dbfs, q.traces ?? [], { bits: out.bits, dither: out.dither });
        // Zoomed: no bins kept, so the plotted points stand.
        if (q.range_hz) return { rate_hz: spectrum.rate_hz, freq_hz: spectrum.freq_hz, bin_hz: spectrum.bin_hz, first_bin: 1, lines: spectrum.lines.map(() => null) };
        return spectrum;
      }
      case "harmonics_live": {
        const st = this.status();
        const playing = st.state === "playing" && this.config.dsp_enabled;
        this.liveSeq++;
        // A blind test hides it (it would give the side away).
        if (this.abBlind) return { ...mockHarmonicsLive(null, st.output_rate || 96000, false, 0, 0), state: "hidden" };
        // The side playing.
        const h = cfg.ab && this.abSide === "b" ? cfg.ab.chain_b?.harmonics : cfg.chain.harmonics;
        return mockHarmonicsLive(h, st.output_rate || 96000, playing, Date.now() - this.liveStart, this.liveSeq);
      }
      case "harmonics_custom_reset": {
        const count = mockCustomFaults.reset();
        this.emitStatus();
        return count;
      }
      default:
        return unhandled(call);
    }
    return UNHANDLED;
  },
} satisfies ThisType<MockDaemon>;

export type HarmonicsHandleSlice = typeof harmonicsHandleMethods;
