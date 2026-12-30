//! Causal native analysis and one-hop-delayed mask synthesis.

use super::{HOP, Weights};
use realfft::num_complex::{Complex32, Complex64};
use realfft::{ComplexToReal, RealFftPlanner, RealToComplex};
use std::sync::Arc;

const SYN: usize = HOP * 2;
const FFT: usize = 2048;
const LONG: usize = 4096;
const BINS: usize = FFT / 2 + 1;
pub(super) const STEREO_BINS: usize = 2 * BINS;
const LONG_BINS: usize = LONG / 2 + 1;
const BANDS: usize = 32;
const REGIONS: usize = 4 * BANDS;
const FEATURES: usize = 19;

fn region_index(value: f32) -> Result<usize, String> {
    if !(0.0..REGIONS as f32).contains(&value) || value.fract() != 0.0 {
        return Err(format!("invalid native region index {value}"));
    }
    Ok(value as usize)
}

// Each bin contributes to exactly one column. Store just its coefficient
// after checking the exported matrix agrees with the mask region map.
fn sparse_pool(
    name: &str,
    dense: Vec<f32>,
    columns: usize,
    column: impl Fn(usize) -> usize,
) -> Result<Vec<f32>, String> {
    dense
        .chunks_exact(columns)
        .enumerate()
        .map(|(bin, row)| {
            let dst = column(bin);
            if !row[dst].is_finite()
                || row[dst] <= 0.0
                || row.iter().enumerate().any(|(i, &x)| i != dst && x != 0.0)
            {
                return Err(format!("invalid native {name} row {bin}"));
            }
            Ok(row[dst])
        })
        .collect()
}

pub(super) struct Spectral {
    carrier: Vec<f32>,
    long_window: Vec<f32>,
    synthesis: Vec<f32>,
    regions: Vec<usize>,
    pool: Vec<f32>,
    detail_pool: Vec<f32>,
    long_pool: Vec<f32>,

    history: Vec<f32>,
    level: [f32; BANDS],
    power_ema: f64,
    weight_ema: f64,
    alpha: f64,
    overlap: Vec<f32>,

    // In quiet bands the stereo power ratio amplifies carrier roundoff.
    // Keep the 2048-point transform wide, then round once to the model dtype.
    forward: Arc<dyn RealToComplex<f64>>,
    carrier_frame: Vec<f64>,
    carrier_bins: Vec<Complex64>,
    carrier_scratch: Vec<Complex64>,
    long_forward: Arc<dyn RealToComplex<f32>>,
    inverse: Arc<dyn ComplexToReal<f32>>,
    scratch: Vec<Complex32>,
    frame: Vec<f32>,
    spectrum: Vec<Complex32>,
    magnitude: Vec<f32>,
    fine: Vec<f32>,
    // The long FFT and the masked inverse never need this at the same time.
    work: Vec<Complex32>,
}

impl Spectral {
    pub(super) fn new(w: &mut Weights, outputs: usize) -> Result<Self, String> {
        Self::load(outputs, |name, shape| w.take(name, shape))
    }

    fn load(
        outputs: usize,
        mut take: impl FnMut(&str, &[usize]) -> Result<Vec<f32>, String>,
    ) -> Result<Self, String> {
        if !matches!(outputs, 4 | 6) {
            return Err(format!("invalid native output count {outputs}"));
        }
        let carrier = take("carrier", &[FFT])?;
        let long_window = take("long_window", &[LONG])?;
        let synthesis = take("synthesis", &[SYN])?;
        let regions = take("regions", &[BINS])?
            .into_iter()
            .map(region_index)
            .collect::<Result<Vec<_>, _>>()?;
        let pool = sparse_pool("pool", take("pool", &[BINS, BANDS])?, BANDS, |i| {
            regions[i] / 4
        })?;
        let detail_pool = sparse_pool(
            "detail_pool",
            take("detail_pool", &[BINS, REGIONS])?,
            REGIONS,
            |i| regions[i],
        )?;
        let long_pool = sparse_pool(
            "long_pool",
            take("long_pool", &[LONG_BINS, REGIONS])?,
            REGIONS,
            |i| regions[i / 2],
        )?;

        let mut planner = RealFftPlanner::new();
        let forward = RealFftPlanner::<f64>::new().plan_fft_forward(FFT);
        let long_forward = planner.plan_fft_forward(LONG);
        let inverse = planner.plan_fft_inverse(FFT);
        let scratch_len = long_forward
            .get_scratch_len()
            .max(inverse.get_scratch_len());
        Ok(Self {
            carrier,
            long_window,
            synthesis,
            regions,
            pool,
            detail_pool,
            long_pool,
            history: vec![0.0; 2 * LONG],
            level: [0.0; BANDS],
            power_ema: 0.0,
            weight_ema: 0.0,
            alpha: -(-(HOP as f64) / 44_100.0).exp_m1(),
            overlap: vec![0.0; outputs * 2 * HOP],
            carrier_frame: forward.make_input_vec(),
            carrier_bins: forward.make_output_vec(),
            carrier_scratch: forward.make_scratch_vec(),
            forward,
            long_forward,
            inverse,
            scratch: vec![Complex32::default(); scratch_len],
            frame: vec![0.0; LONG],
            spectrum: vec![Complex32::default(); 2 * BINS],
            magnitude: vec![0.0; 2 * BINS],
            fine: vec![0.0; LONG_BINS],
            work: vec![Complex32::default(); LONG_BINS],
        })
    }

    pub(super) fn swap_spectrum(&mut self, other: &mut Vec<Complex32>) {
        std::mem::swap(&mut self.spectrum, other);
    }

    pub(super) fn keep_four(&mut self) {
        self.overlap.truncate(4 * 2 * HOP);
    }

    pub(super) fn reset(&mut self) {
        self.history.fill(0.0);
        self.level.fill(0.0);
        self.power_ema = 0.0;
        self.weight_ema = 0.0;
        self.overlap.fill(0.0);
        self.spectrum.fill(Complex32::default());
        self.scratch.fill(Complex32::default());
        self.frame.fill(0.0);
        self.magnitude.fill(0.0);
        self.fine.fill(0.0);
        self.work.fill(Complex32::default());
    }

    fn spectra(&mut self, input: &[f32]) -> f32 {
        let mut power = 0.0f64;
        for (channel, samples) in input.as_chunks::<HOP>().0.iter().enumerate() {
            let history = &mut self.history[channel * LONG..][..LONG];
            history.copy_within(HOP.., 0);
            history[LONG - HOP..].copy_from_slice(samples);
            for ((out, x), w) in self
                .carrier_frame
                .iter_mut()
                .zip(&history[LONG - FFT..])
                .zip(&self.carrier)
            {
                *out = f64::from(x * w);
            }
            let spec = &mut self.spectrum[channel * BINS..][..BINS];
            self.forward
                .process_with_scratch(
                    &mut self.carrier_frame,
                    &mut self.carrier_bins,
                    &mut self.carrier_scratch,
                )
                .expect("fixed carrier FFT dimensions");
            for ((m, z), wide) in self.magnitude[channel * BINS..]
                .iter_mut()
                .zip(spec)
                .zip(&self.carrier_bins)
            {
                *z = Complex32::new(wide.re as f32, wide.im as f32);
                *m = z.norm_sqr().sqrt();
                power += f64::from(*m * *m);
            }

            for ((out, x), w) in self.frame.iter_mut().zip(history).zip(&self.long_window) {
                *out = *x * w;
            }
            self.long_forward
                .process_with_scratch(&mut self.frame, &mut self.work, &mut self.scratch)
                .expect("fixed long FFT dimensions");
            for (m, z) in self.fine.iter_mut().zip(&self.work) {
                let mag = z.norm_sqr().sqrt();
                *m = if channel == 0 { mag } else { (*m + mag) * 0.5 };
            }
        }
        (power / (2 * BINS) as f64) as f32
    }

    // Bias-corrected one-second power average. The instantaneous peak guard
    // and floor apply to the reference only, never to the persisted EMA.
    fn reference(&mut self, power: f32) -> f32 {
        let decay = 1.0 - self.alpha;
        self.power_ema = decay * self.power_ema + self.alpha * f64::from(power);
        self.weight_ema = decay * self.weight_ema + self.alpha;
        let smooth = (self.power_ema / self.weight_ema) as f32;
        smooth.max(0.25 * power).max(0.032 * 0.032).sqrt()
    }

    pub(super) fn analyze(
        &mut self,
        input: &[f32],
        main: &mut [f32],
        onset: &mut [f32],
        low: &mut [f32],
    ) {
        debug_assert_eq!(input.len(), 2 * HOP);
        debug_assert_eq!(main.len(), BANDS * FEATURES);
        debug_assert_eq!(onset.len(), BANDS);
        debug_assert_eq!(low.len(), 12 * 8);
        let power = self.spectra(input);
        let rms = power.max(1e-8).sqrt();
        let gain = 3.2 / self.reference(power);
        main.fill(0.0);
        let mut stereo_power = [[0.0; 2]; BANDS];
        // Phase is [real L, real R, imag L, imag R]. Detail is [ear, region].
        for (i, &region) in self.regions.iter().enumerate() {
            let band = region / 4;
            let row = &mut main[band * FEATURES..][..FEATURES];
            let weight = self.pool[i];
            for ear in 0..2 {
                let k = ear * BINS + i;
                let z = self.spectrum[k];
                let m = self.magnitude[k];
                row[ear] += z.re * weight;
                row[2 + ear] += z.im * weight;
                row[4 + ear * 4 + region % 4] += (m / rms).ln_1p() * self.detail_pool[i];
                stereo_power[band][ear] += m * m * weight;
            }
            row[16] += (self.magnitude[i] + self.magnitude[BINS + i]) * 0.5 * weight;
        }
        let long_rms = rms * std::f32::consts::SQRT_2;
        for (i, fine) in self.fine.iter_mut().enumerate() {
            *fine = (*fine / long_rms).ln_1p();
            let region = self.regions[i / 2];
            main[region / 4 * FEATURES + 12 + region % 4] += *fine * self.long_pool[i];
        }
        low.copy_from_slice(&self.fine[..low.len()]);

        for (band, row) in main.as_chunks_mut::<FEATURES>().0.iter_mut().enumerate() {
            for phase in &mut row[..4] {
                *phase /= rms;
            }
            let level = (32.0 * row[16] * gain).ln_1p();
            onset[band] = (level - self.level[band]).max(0.0);
            self.level[band] = level;
            row[16] = level;
            let [left, right] = stereo_power[band];
            row[18] = (left - right).abs() / (left + right + 1e-8);
        }
        let mean = self.level.iter().sum::<f32>() / BANDS as f32;
        for row in main.as_chunks_mut::<FEATURES>().0 {
            row[17] = row[16] - mean;
        }
    }

    pub(super) fn synthesize(&mut self, logits: &[f32], output: &mut [f32], direct: bool) {
        debug_assert_eq!(output.len(), self.overlap.len());
        debug_assert_eq!(logits.len(), output.len() / (2 * HOP) * REGIONS * 4);
        let mut masks = [Complex32::default(); REGIONS];
        for (channel, (out, tail)) in output
            .as_chunks_mut::<HOP>()
            .0
            .iter_mut()
            .zip(self.overlap.as_chunks_mut::<HOP>().0.iter_mut())
            .enumerate()
        {
            // Logits are [stem, region, ear, real/imag].
            let ear = channel % 2;
            let stem = &logits[channel / 2 * REGIONS * 4..][..REGIONS * 4];
            for (mask, pair) in masks.iter_mut().zip(stem.as_chunks::<4>().0.iter()) {
                let z = Complex32::new(pair[ear * 2], pair[ear * 2 + 1]);
                *mask = z * (1.0 + 0.25 * z.norm_sqr()).sqrt().recip();
            }
            let estimate = &mut self.work[..BINS];
            for (i, x) in estimate.iter_mut().enumerate() {
                *x = self.spectrum[ear * BINS + i] * masks[self.regions[i]];
            }
            estimate[0].im = 0.0;
            estimate[BINS - 1].im = 0.0;
            self.inverse
                .process_with_scratch(estimate, &mut self.frame[..FFT], &mut self.scratch)
                .expect("fixed inverse FFT dimensions and real endpoints");
            let frame = &self.frame[FFT - SYN..FFT];
            for i in 0..HOP {
                out[i] = frame[i] / FFT as f32 * self.synthesis[i] + tail[i];
                tail[i] = frame[HOP + i] / FFT as f32 * self.synthesis[HOP + i];
            }
        }
        if direct {
            return;
        }
        // Keep overlap in network order. The public six replace aggregate,
        // guitar, piano with guitar, piano, aggregate - (guitar + piano).
        if let [_, _, _, aggregate, guitar, piano] = output.as_chunks_mut::<{ 2 * HOP }>().0 {
            for i in 0..2 * HOP {
                let other = aggregate[i] - (guitar[i] + piano[i]);
                aggregate[i] = guitar[i];
                guitar[i] = piano[i];
                piano[i] = other;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::FRAC_PI_2;

    // Recreate NativeSix's fixed buffers without loading a neural checkpoint.
    fn analysis(size: usize, i: usize) -> f32 {
        let peak = size - HOP;
        if i < peak {
            (i as f64 * FRAC_PI_2 / peak as f64).sin() as f32
        } else {
            ((i - peak) as f64 * FRAC_PI_2 / HOP as f64).cos() as f32
        }
    }

    fn spectral(outputs: usize) -> Spectral {
        let mut regions = Vec::new();
        for r in 0..REGIONS {
            let width = match r / 4 {
                0..12 => 1,
                12..20 => 2,
                20..24 => 4,
                24..28 => 12,
                _ => 41,
            };
            regions.extend(std::iter::repeat_n(r, width));
        }
        regions.push(REGIONS - 1); // Nyquist
        Spectral::load(outputs, |name, shape| {
            Ok(match name {
                "carrier" | "long_window" => (0..shape[0]).map(|i| analysis(shape[0], i)).collect(),
                "synthesis" => (0..SYN)
                    .map(|i| {
                        let hann = (i as f64 * FRAC_PI_2 / HOP as f64).sin().powi(2);
                        hann as f32 / analysis(FFT, FFT - SYN + i)
                    })
                    .collect(),
                "regions" => regions.iter().map(|&i| i as f32).collect(),
                "pool" | "detail_pool" | "long_pool" => {
                    let column = |i: usize| match name {
                        "pool" => regions[i] / 4,
                        "long_pool" => regions[i / 2],
                        _ => regions[i],
                    };
                    let mut counts = vec![0; shape[1]];
                    for i in 0..shape[0] {
                        counts[column(i)] += 1;
                    }
                    let mut data = vec![0.0; shape[0] * shape[1]];
                    for (i, row) in data.chunks_exact_mut(shape[1]).enumerate() {
                        row[column(i)] = 1.0 / counts[column(i)] as f32;
                    }
                    data
                }
                _ => panic!("unexpected buffer {name}"),
            })
        })
        .unwrap()
    }

    #[test]
    fn invalid_region_and_pool_mappings_are_rejected() {
        for bad in [-1.0, 3.5, 128.0, f32::NAN, f32::INFINITY] {
            assert!(region_index(bad).is_err());
        }
        for bad in [vec![0.0, 1.0], vec![0.5, 0.5], vec![0.0, 0.0]] {
            assert!(sparse_pool("pool", bad, 2, |_| 0).is_err());
        }
    }

    #[test]
    fn reference_tracks_unclamped_power_and_resets() {
        let mut s = spectral(4);
        for _ in 0..10 {
            assert_eq!(s.reference(0.0), 0.032);
        }
        assert_eq!(s.reference(4.0), 1.0);
        s.reset();
        assert_eq!(s.reference(4.0), 2.0);
        let decay = (-(HOP as f64) / 44_100.0).exp();
        assert_eq!(
            s.reference(0.0),
            ((4.0 * decay / (1.0 + decay)) as f32).sqrt()
        );
    }

    fn close(actual: f32, expected: f32) {
        assert!((actual - expected).abs() < 1e-5, "{actual} != {expected}");
    }

    #[test]
    fn asymmetric_stereo_matches_python_features_and_public_six() {
        // R45._features, NativeSix._synthesize and R44.public on two hops
        // with fixed logits, independent of any learned parameters.
        let mut s = spectral(6);
        let mut input = [0.0; 2 * HOP];
        input[0] = 0.25;
        input[87] = -0.5;
        input[HOP + 14] = 1.0;
        input[HOP + 58] = 0.125;
        let logits: Vec<_> = (0..6 * REGIONS * 4)
            .map(|i| ((i % 19) as f32 - 9.0) * 0.125)
            .collect();
        let mut main = [0.0; BANDS * FEATURES];
        let mut onset = [0.0; BANDS];
        let mut low = [0.0; 96];
        let mut output = [0.0; 6 * 2 * HOP];
        s.analyze(&input, &mut main, &mut onset, &mut low);
        let first_band = [
            -0.0621775, 1.181098, 0.1093023, 0.6547191, 0.0119372, 0.0851588, 0.161265, 0.2297354,
            0.8984605, 0.8980291, 0.8967395, 0.8946064, 0.4219028, 0.4402931, 0.4587519, 0.4757065,
            4.408994, -0.094943, 0.9753236,
        ];
        for (&x, expected) in main.iter().zip(first_band) {
            close(x, expected);
        }
        close(onset[0], 4.408994);
        close(low[0], 0.418023);
        close(low[95], 0.4240486);
        s.synthesize(&logits, &mut output, false);
        close(output[67], 0.00519044);
        close(output[11 * HOP + 67], 0.00017377);

        s.analyze(&[0.0; 2 * HOP], &mut main, &mut onset, &mut low);
        close(onset[0], 0.1379275);
        close(onset[31], 0.1144695);
        close(main[31 * FEATURES + 15], 0.5018132);
        close(main[31 * FEATURES + 18], 0.5264521);
        close(low[32], 0.5242016);
        s.synthesize(&logits, &mut output, false);
        let expected = [
            -0.00115662,
            0.00382795,
            -0.00758436,
            0.02525362,
            -0.01024601,
            0.05262696,
            0.01534757,
            0.00476876,
            0.01582991,
            0.00545398,
            -0.04584868,
            0.02831579,
        ];
        for (channel, value) in output.as_chunks::<HOP>().0.iter().zip(expected) {
            close(channel[87], value);
        }
    }

    #[test]
    fn quiet_stereo_band_matches_direct_fourier_sum() {
        // A loud tone far outside the first band must not dominate the
        // power imbalance of the much quieter signal in that band.
        let mut s = spectral(4);
        let mut main = [0.; BANDS * FEATURES];
        for hop in 0..FFT / HOP {
            let input = std::array::from_fn::<_, { 2 * HOP }, _>(|i| {
                let phase = std::f64::consts::TAU * (hop * HOP + i % HOP) as f64 / FFT as f64;
                let level = if i < HOP { 1e-6 } else { 2e-6 };
                (0.6 * (413. * phase).sin() + level * (2. * phase).cos()) as f32
            });
            s.analyze(&input, &mut main, &mut [0.; BANDS], &mut [0.; 96]);
        }
        let [l, r] = std::array::from_fn(|ear| {
            let samples = &s.history[(ear + 1) * LONG - FFT..(ear + 1) * LONG];
            (0..4)
                .map(|bin| {
                    let z = samples
                        .iter()
                        .zip(&s.carrier)
                        .enumerate()
                        .map(|(i, (x, w))| {
                            let angle = -std::f64::consts::TAU * (i * bin) as f64 / FFT as f64;
                            Complex64::from_polar(f64::from(x * w), angle)
                        })
                        .sum::<Complex64>();
                    z.norm_sqr() * f64::from(s.pool[bin])
                })
                .sum::<f64>()
        });
        let expected = (l - r).abs() / (l + r + 1e-8);
        assert!((f64::from(main[18]) - expected).abs() < 1e-6);
    }

    #[test]
    fn four_real_masks_reconstruct_the_previous_stereo_hop() {
        let mut s = spectral(4);
        let mut logits = vec![0.0; 4 * REGIONS * 4];
        let unity = 2.0 / 3.0f32.sqrt();
        for mask in logits.as_chunks_mut::<4>().0 {
            mask.copy_from_slice(&[unity, 0.0, -unity, 0.0]);
        }
        let mut main = [0.0; BANDS * FEATURES];
        let mut onset = [0.0; BANDS];
        let mut low = [0.0; 96];
        let mut output = [0.0; 4 * 2 * HOP];
        let mut previous = [0.0; 2 * HOP];
        for hop in 0..3 {
            let input = std::array::from_fn::<_, { 2 * HOP }, _>(|i| {
                ((i * 7 + hop * 19) % 37) as f32 / 37.0 - 0.5
            });
            s.analyze(&input, &mut main, &mut onset, &mut low);
            s.synthesize(&logits, &mut output, false);
            for stem in output.as_chunks::<{ 2 * HOP }>().0 {
                for i in 0..HOP {
                    close(stem[i], previous[i]);
                    close(stem[HOP + i], -previous[HOP + i]);
                }
            }
            previous = input;
        }
        s.reset();
        s.analyze(&[0.0; 2 * HOP], &mut main, &mut onset, &mut low);
        s.synthesize(&logits, &mut output, false);
        assert!(
            main.iter()
                .chain(&onset)
                .chain(&low)
                .chain(&output)
                .all(|&x| x == 0.0)
        );
    }
}
