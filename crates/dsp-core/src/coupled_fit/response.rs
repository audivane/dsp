//! Offline inspection of a fitted model. Use a fresh renderer so playback
//! history, the linked ceiling and output gain never influence the plot.
use super::{CoupledFit, PRE, TAPS};
use crate::Stage;
use rustfft::{FftPlanner, num_complex::Complex};
use serde::Serialize;

#[derive(Serialize)]
pub struct Response {
    pub hz: Vec<f64>,
    pub db: [Vec<f64>; 2],
    pub phase: [Vec<Option<f64>>; 2],
    pub room_taps: [usize; 2],
    pub two_way: bool,
    pub compensated: bool,
    pub frames: usize,
}

/// A level-specific impulse response, referenced to the larger channel
/// peak over the plotted band. Remove only the model's fixed pre-roll.
pub fn measure(bytes: &[u8], level_db: f64, gains: [f64; 2]) -> Result<Response, String> {
    if !(-60.0..=0.0).contains(&level_db) {
        return Err("Probe level must be between -60 and 0 dB.".into());
    }
    let mut fit = CoupledFit::from_json(bytes)?;
    fit.validate_live()?;
    fit.set_driver_gains(gains[0], gains[1])?;
    let frames = (2 * TAPS + *fit.room_taps.iter().max().unwrap())
        .next_power_of_two()
        .max(65536);
    let mut channels = [vec![0.; frames + PRE], vec![0.; frames + PRE]];
    let [l, r] = &mut channels;
    l[0] = fit.peak * 10_f64.powf(level_db / 20.);
    r[0] = l[0];
    fit.process(&mut [l, r]);
    if fit.fault().is_some() {
        return Err("Model fault during the response probe.".into());
    }

    let fft = FftPlanner::<f64>::new().plan_fft_forward(frames);
    let step = 48000. / frames as f64;
    let mut bins: Vec<usize> = (0..=768)
        .map(|i| (10. * 2000_f64.powf(i as f64 / 768.) / step).round() as usize)
        .collect();
    bins.dedup();
    let spectra = channels.map(|row| {
        let mut data: Vec<_> = row[PRE..].iter().map(|&v| Complex::new(v, 0.)).collect();
        fft.process(&mut data);
        bins.iter().map(|&k| data[k]).collect::<Vec<_>>()
    });
    let peak = spectra
        .iter()
        .flatten()
        .map(|v| v.norm())
        .fold(0_f64, f64::max);
    if peak <= 0. || !peak.is_finite() || spectra.iter().flatten().any(|v| !v.norm().is_finite()) {
        return Err("No usable speaker response.".into());
    }
    Ok(Response {
        hz: bins.iter().map(|&k| k as f64 * step).collect(),
        db: spectra.each_ref().map(|row| {
            row.iter()
                .map(|v| 20. * (v.norm() / peak).max(1e-6).log10())
                .collect()
        }),
        phase: spectra.each_ref().map(|row| {
            row.iter()
                .map(|v| (v.norm() > peak * 1e-6).then(|| v.arg().to_degrees()))
                .collect()
        }),
        room_taps: fit.room_taps,
        two_way: fit.tweeter.is_some(),
        compensated: fit.has_destination(),
        frames,
    })
}
