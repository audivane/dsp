// How each protocol call behaves in the in-page engine transport:
//
// - "real": the daemon code is unchanged in wasm.
// - "browser": the browser replacement lives in engine-web or the TS host.
// - "unsupported": not possible in a browser; the daemon answers with its own
//   unsupported error/zero and the UI hides it.
//
// Typed over the generated `Call` union, so a new protocol method does not
// compile until classified here (70 real, 12 browser, 11 unsupported).

import type { Call } from "../generated/Call";

export type EngineCallClass = "real" | "browser" | "unsupported";

export const ENGINE_CALLS = {
  // Real, unchanged (70).
  status: "real",
  get_config: "real",
  set_config: "real",
  set_codec: "real",
  set_crossfeed: "real",
  set_eq: "real",
  set_convolution: "real",
  set_convolution_safety: "real",
  set_upsampler: "real",
  set_pitch: "real",
  detect_tuning: "real",
  set_harmonics: "real",
  harmonics_presets: "real",
  harmonics_systems: "real",
  harmonics_circuit_presets: "real",
  harmonics_fit_sources: "real",
  harmonics_stock_curve_gain: "real",
  harmonics_fit_start: "real",
  harmonics_fit_poll: "real",
  harmonics_fit_cancel: "real",
  harmonics_fit_apply: "real",
  harmonics_custom_import: "real",
  harmonics_custom_reset: "real",
  harmonics_readout: "real",
  harmonics_spectrum: "real",
  harmonics_live: "real",
  set_limiter: "real",
  set_dsp_enabled: "real",
  set_output: "real",
  set_rate: "real",
  set_ab: "real",
  ab_select: "real",
  ab_blind: "real",
  ab_measure: "real",
  set_volume: "real",
  set_volume_guarded: "real",
  set_varispeed: "real",
  set_stems: "real",
  list_stems_models: "real",
  import_stems_model: "real",
  remove_stems_model: "real",
  uploads_list: "real",
  uploads_remove: "real",
  get_output_eq: "real",
  set_output_eq: "real",
  list_presets: "real",
  get_preset: "real",
  save_preset: "real",
  load_preset: "real",
  blank_preset: "real",
  delete_preset: "real",
  rename_preset: "real",
  import_apo: "real",
  conv_response: "real",
  upsampler_response: "real",
  resolve_design: "real",
  check_design: "real",
  measure_play: "real",
  measure_stop: "real",
  measure_status: "real",
  measure_run: "real",
  bundle_show: "real",
  bundle_load: "real",
  bundle_unload: "real",
  bundle_ab: "real",
  bundle_gain: "real",
  bundle_enable: "real",
  meters: "real",
  subscribe: "real",

  // Browser replacement (12).
  list_devices: "browser",
  set_device: "browser",
  release_device: "browser",
  acquire_device: "browser",
  now_playing: "browser",
  list_streams: "browser",
  set_stream_volume: "browser",
  set_keep_dac_awake: "browser",
  set_formats: "browser",
  set_lead_mode: "browser",
  self_test: "browser",
  shutdown: "browser",

  // Not possible (11).
  set_speaker: "unsupported",
  route: "unsupported",
  set_routing_mode: "unsupported",
  assign_devices: "unsupported",
  set_max_followers: "unsupported",
  set_follower: "unsupported",
  get_follower_limit: "unsupported",
  get_hardware_volume: "unsupported",
  set_hardware_volume: "unsupported",
  step_hardware_volume: "unsupported",
  play_windows_input: "unsupported",
} as const satisfies Record<Call["method"], EngineCallClass>;

export type EngineCallMethod = keyof typeof ENGINE_CALLS;

export function engineCallClass(method: string): EngineCallClass | null {
  return Object.prototype.hasOwnProperty.call(ENGINE_CALLS, method) ? ENGINE_CALLS[method as EngineCallMethod] : null;
}
