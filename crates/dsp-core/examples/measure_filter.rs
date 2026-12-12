//! Compare named upsampling filters offline, one JSON object per preset.
use audivane_dsp_core::upsampling::resample::measure_upsampler;
use audivane_protocol::{ALLOWED_RATES, RateTarget, UpsamplerConfig, is_output_rate};
use serde_json::json;

fn main() -> Result<(), String> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let [source, output, presets @ ..] = args.as_slice() else {
        return Err(USAGE.into());
    };
    let source: u32 = source.parse().map_err(|_| USAGE)?;
    let output: u32 = output.parse().map_err(|_| USAGE)?;
    if presets.is_empty() {
        return Err(USAGE.into());
    }
    if !ALLOWED_RATES.contains(&source)
        || !is_output_rate(output)
        || output <= source
        || !output.is_multiple_of(source)
    {
        return Err(
            "expected supported rates with output an integer multiple of source (2x or higher)"
                .into(),
        );
    }

    let tones = [1000.0, 5000.0, 15000.0];
    let images = tones.map(|hz| f64::from(source) - hz);
    for preset in presets {
        let cfg = UpsamplerConfig {
            target: RateTarget::Rate(output),
            preset: Some(preset.clone()),
            design: None,
        };
        let measured = measure_upsampler(&cfg, source).map_err(|e| format!("{preset}: {e}"))?;
        let r = &measured.response;
        println!(
            "{}",
            json!({
                "preset": preset,
                "source_hz": source,
                "output_hz": output,
                "latency_output_frames": r.latency_samples,
                "passband_ripple_db": r.passband_ripple_db,
                "impulse_window": r.impulse,
                "peak_index_in_window": r.impulse_peak,
                "tone_hz": tones,
                "phase_reference": "first nonzero impulse sample, wrapped",
                "phase_rad": measured.phase_rad_at(&tones),
                "image_hz": images,
                "image_magnitude_db": measured.magnitude_db_at(&images),
            })
        );
    }
    Ok(())
}

const USAGE: &str = "usage: measure_filter SOURCE_HZ OUTPUT_HZ PRESET [PRESET ...]";
