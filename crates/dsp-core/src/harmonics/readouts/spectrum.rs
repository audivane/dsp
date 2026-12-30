//! The distortion spectrum of the harmonics stage for one sine, as a
//! measurement of the system would show it. Off the audio thread.
//!
//! # Tone and window
//!
//! The tone runs through the stage (or one of its [`HarmonicsSpectrumTrace`]
//! parts) at the real output rate, with nothing band-limited, so every order
//! lands where it really does, folded or not. It is made coherent with a
//! power-of-two frame of `n` samples on an odd bin `c`: the input repeats
//! every `n` samples, and as `c` is invertible modulo `n`, order `k`
//! lands on bin `±k c mod n` and every bin holds exactly one order (below
//! `n / 2`), so the readout names each peak exactly. The bin width is about
//! 0.7 Hz at common output rates. Every trace in a request uses that same
//! grid. Tape paths limit the frame duration to save simulation time,
//! retaining the old grid if a low tone needs a longer frame.
//!
//! The stage settles for at least [`READOUT_SETTLE_SECONDS`], with extra
//! settling on the wired path and on fitted layers without tape. Slow filter
//! poles get a smooth tone onset and a longer, bounded preroll before the
//! unwindowed FFT measures the coherent orders, THD and THD+N. Its DC
//! stays in bin 0, off the plot.
//!
//! Circuits, tape, slow input filters and supply or bias envelopes can
//! carry energy outside the coherent bins. Their traces always use a
//! 7-term Blackman-Harris window for the plot, with the frame's mean
//! removed first to keep DC from spreading to the lowest bins. Other traces
//! taper when the jump from the start to the matching samples after the frame
//! exceeds a fixed leakage threshold. Both decisions are independent of the
//! assumed output or source word. On the fine grid the window's main lobe
//! extends about 5 Hz to either side of a peak.
//!
//! # Output stage
//!
//! The whole stage's line (trace `stage`) includes the output stage: the
//! layers are simulated, then the window (one period of their steady
//! state) goes through the output stage's response bin by bin, the exact
//! steady state of the filter on a periodic input. The traces of one layer
//! or of the chain up to a layer leave its response out (they show what a
//! layer makes, or what the next layer receives), but keep the stage for
//! what the layers take from it: the load the load-following layers see,
//! the linked cores' fields and the caps their power stage sets, as in
//! playback.
//!
//! # Output word
//!
//! The simulation is in `f64`, so its own floor is near −300 dB. What the
//! engine plays is rounded to the output word after the fixed headroom
//! ([`HarmonicsSpectrumWord`]), and music in an integer word carries its
//! own (TPDF dither assumed) noise at the tone's input, so each line gives
//! both words' noise (rounding plus the dither's unshaped variance, flat)
//! per bin of the plotted window, and THD+N counts it over 20 Hz..=20 kHz.
//! The source's noise is taken at the fundamental's gain through the stage
//! (its small-signal gain and the output stage's tilt left out), and only
//! below the source's own Nyquist: upsampled, its power stays in its band.
//!
//! The plot draws that noise as an analyser shows it: each bin gets one
//! draw of the floor's mean power, averaged over [`NOISE_AVERAGES`] frames,
//! from a fixed seed, so the grass holds still between calls and lines
//! differ only where the signal does. [`wiring_spectrum_bins`] serves a
//! zoomed view's per-bin levels from the cached lines with the same draw
//! per bin, so zooming in never moves the floor.
//!
//! # Cost
//!
//! One render per line of its settling time plus `n / rate` of audio.
//! The FFT caps at [`MAX_N`] samples. The layer analyser runs independent
//! traces on up to [`max_threads`] threads. The cache keeps a single
//! spectrum per line, keyed by its configuration, FFT grid and tone.

use crate::Complex64;
use crate::Stage;
use crate::harmonics::readouts::sim::{Lru, max_threads, unlabeled};
use crate::harmonics::{
    Harmonics, HarmonicsAnalysisConfig, HarmonicsError, READOUT_SETTLE_SECONDS, VolumePosition,
};
use crate::math::db::power_to_db;
use audivane_protocol::ipc::{
    HarmonicsSpectrum, HarmonicsSpectrumBins, HarmonicsSpectrumLine, HarmonicsSpectrumPeak,
    HarmonicsSpectrumTrace, HarmonicsSpectrumWord,
};
use audivane_protocol::{HarmonicsConfig, HarmonicsDeviceKind, HarmonicsLayer, HarmonicsModelKind};
use std::f64::consts::PI;
use std::sync::{Arc, Mutex, MutexGuard};

/// Plotted points per line.
pub const SPECTRUM_POINTS: usize = 2048;
/// Most bins per line of [`wiring_spectrum_bins`].
pub const MAX_RANGE_BINS: usize = 8192;
/// Samples of a line's one-cycle wave.
pub const WAVE_POINTS: usize = 512;
/// Lowest plotted frequency, Hz.
const PLOT_LOW_HZ: f64 = 10.0;
/// Desired bin width, Hz, before rounding the frame to a power of two.
const TARGET_BIN_HZ: f64 = 0.75;
/// Usual frame duration limit for expensive tape paths, seconds. Low
/// tones may use the longer frame they already needed to separate orders.
const TAPE_FRAME_S: f64 = 0.7;
/// Longest window, samples.
const MAX_N: usize = 1 << 19;
/// Shortest window, samples.
const MIN_N: usize = 1 << 12;
/// Highest labelled order.
const MAX_LABEL_ORDER: usize = 64;
/// Orders quieter than this are not labelled, dB.
const LABEL_FLOOR_DB: f64 = -200.0;
/// Floor of the plotted levels, dB.
const PLOT_FLOOR_DB: f64 = -250.0;
/// Floor of THD and THD+N, dB.
const FLOOR_DB: f64 = -200.0;
/// The band THD+N counts, Hz.
const BAND_HZ: (f64, f64) = (20.0, 20_000.0);
/// Lowest and highest tone, Hz (the top as a fraction of the rate).
pub const MIN_TONE_HZ: f64 = 10.0;
pub const MAX_TONE_FRACTION: f64 = 0.45;
/// Lowest tone level, dBFS.
pub const MIN_LEVEL_DBFS: f64 = -120.0;
/// Most lines in one call.
pub const MAX_TRACES: usize = 16;
/// Lines the cache keeps (at most 24 MiB of FFT bins).
const CACHE_ENTRIES: usize = 24;
/// Extra settling in seconds. The layer analyser omits it for tape.
pub const EXTRA_SETTLE_S: f64 = 1.5;
/// Samples beyond the frame, compared with the same phase at its start.
const TAIL: usize = 256;
/// Taper if a frame-boundary jump could put leakage above the peak label
/// floor. The first bin of a step of height d is about d / pi in amplitude.
const LEAK_LIMIT: f64 = 1e-10;
/// Number of filter time constants to allow in the preroll. A pole decays
/// about 226 dB in 26 time constants.
const FILTER_TIME_CONSTANTS: f64 = 26.0;
const MAX_FILTER_SETTLE_S: f64 = 12.0;
/// Limit the extra preroll buffer at very high rates.
const MAX_FILTER_SETTLE_FRAMES: usize = 1 << 22;
const MAX_EXTRA_COSTLY_SETTLE_S: f64 = 2.0;
/// 7-term Blackman-Harris coefficients (sidelobes about −180 dB).
const BH7: [f64; 7] = [
    0.271_051_400_693_42,
    0.433_297_939_234_48,
    0.218_122_999_543_11,
    0.065_925_446_388_03,
    0.010_811_742_098_37,
    0.000_776_584_825_22,
    0.000_013_887_217_35,
];
/// Power averages of the plotted noise (an analyser's "Averages").
const NOISE_AVERAGES: u32 = 4;
/// Seed of the plotted noise.
const NOISE_SEED: u64 = 0x5eed_a0d1_0a5c_0001;

/// The coherent tone at a rate: window length, tone bin, frequency, peak.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Plan {
    n: usize,
    bin: usize,
    freq: f64,
    amp: f64,
}

impl Plan {
    fn at(rate: f64, freq: f64, level_dbfs: f64, tape: bool) -> Self {
        let size = |width: f64| {
            ((rate / width).ceil() as usize)
                .clamp(MIN_N, MAX_N)
                .next_power_of_two()
        };
        let mut n = size(TARGET_BIN_HZ);
        if tape {
            let budget = ((rate * TAPE_FRAME_S) as usize).clamp(MIN_N, MAX_N);
            let limit = 1 << budget.ilog2();
            let previous_size = size((freq / 16.0).clamp(1.0, 12.0));
            n = n.min(limit.max(previous_size));
        }
        // Round straight to the nearest odd bin, which is coprime to n.
        let exact = freq * n as f64 / rate;
        let bin = (2 * (exact / 2.0).floor() as usize + 1).min(n / 2 - 1);
        Self {
            n,
            bin,
            freq: bin as f64 * rate / n as f64,
            amp: crate::math::db::db_to_lin(level_dbfs),
        }
    }

    /// The bin order `k` lands on (folded into `0..=n/2`).
    fn bin_of(&self, k: usize) -> usize {
        let j = k.wrapping_mul(self.bin) % self.n;
        j.min(self.n - j)
    }

    /// One frame of the coherent tone, with enough preroll to settle the
    /// stage. Start the preroll at the phase that leaves the frame at cosine
    /// phase zero instead of rounding the settling time up to whole frames.
    fn signal(self, settle: usize) -> Vec<f64> {
        let start = (self.n - settle % self.n) % self.n;
        let period: Vec<_> = (start..start + self.n)
            .map(|i| {
                let phase = i.wrapping_mul(self.bin) % self.n;
                self.amp * (2.0 * PI * phase as f64 / self.n as f64).cos()
            })
            .collect();
        period
            .iter()
            .copied()
            .cycle()
            .take(settle + self.n + TAIL)
            .collect()
    }
}

/// The inverse of odd `c` modulo `n` (a power of two).
fn inverse_mod_pow2(c: usize, n: usize) -> usize {
    // Newton: x ← x (2 − c x), doubling the correct low bits each step.
    let (c, mask) = (c as u64, n as u64 - 1);
    let mut x: u64 = 1;
    for _ in 0..6 {
        x = x.wrapping_mul(2u64.wrapping_sub(c.wrapping_mul(x)));
    }
    (x & mask) as usize
}

/// One line before the output word is applied (cached).
#[derive(Clone, Debug)]
struct Raw {
    failure: Option<String>,
    gain_db: f64,
    /// Harmonics below Nyquist, power relative to the fundamental.
    thd: f64,
    /// Everything but the fundamental in the band, power relative to it.
    band: f64,
    /// Fundamental's peak out.
    out_amp: f64,
    /// Each plot bin's power relative to the fundamental, `0..=n/2`.
    bins: Vec<f32>,
    windowed: bool,
    peaks: Vec<HarmonicsSpectrumPeak>,
    wave: Vec<f32>,
}

impl Raw {
    fn failed(reason: String) -> Self {
        Self {
            failure: Some(reason),
            gain_db: FLOOR_DB,
            thd: 0.,
            band: 0.,
            out_amp: 0.,
            bins: Vec::new(),
            windowed: false,
            peaks: Vec::new(),
            wave: Vec::new(),
        }
    }
}

/// The config a trace runs, and whether its line goes through the output
/// stage's response (only the whole stage's).
fn trace_config(
    config: &HarmonicsAnalysisConfig,
    trace: HarmonicsSpectrumTrace,
) -> Result<(HarmonicsAnalysisConfig, bool), HarmonicsError> {
    // Linked flux layers keep the fields they derive from the output stage
    // the traces below leave out, the caps their power stage sets and the
    // volume position.
    let config = &*crate::harmonics::follow::resolved(config);
    let get = |layer: u32| {
        config
            .layers
            .get(layer as usize)
            .ok_or_else(|| HarmonicsError::InvalidLevel(format!("trace: no layer {layer}")))
    };
    match trace {
        HarmonicsSpectrumTrace::Stage => Ok((config.clone(), true)),
        HarmonicsSpectrumTrace::Layer { layer } => {
            let mut l = get(layer)?.clone();
            match &mut l {
                HarmonicsLayer::Chebyshev(c) => {
                    c.enabled = true;
                    c.shared_supply = None;
                }
                HarmonicsLayer::Flux(f) => f.enabled = true,
                HarmonicsLayer::Hysteresis(h) => h.enabled = true,
                HarmonicsLayer::RectifiedSet(r) => r.enabled = true,
            }
            // The layer moves to index 0: so does its place relative to the
            // volume (in the original chain, before reindexing), or the
            // layers after it in the list would land on the wrong side.
            let follows = crate::harmonics::follow::follows_volume(config, layer as usize);
            Ok((
                HarmonicsAnalysisConfig {
                    enabled: true,
                    layers: vec![l],
                    volume_position: config.drive_follows_volume.map(|_| VolumePosition {
                        first_following: u32::from(!follows),
                    }),
                    ..config.clone()
                },
                false,
            ))
        }
        HarmonicsSpectrumTrace::After { layer } => {
            get(layer)?;
            Ok((
                HarmonicsAnalysisConfig {
                    layers: config.layers[..=layer as usize].to_vec(),
                    ..config.clone()
                },
                false,
            ))
        }
        HarmonicsSpectrumTrace::Device { .. } => Err(HarmonicsError::InvalidLevel(
            "trace: device traces require a wired HarmonicsConfig".into(),
        )),
    }
}

#[derive(Clone, Debug)]
enum Tap {
    SharedPrefix(usize),
}

fn contains_tape(layers: &[HarmonicsLayer]) -> bool {
    layers.iter().any(|layer| {
        matches!(layer, HarmonicsLayer::Hysteresis(tape) if tape.enabled && tape.amount > 0.0)
    })
}

/// Allow the filter poles to decay towards the measurement floor, while
/// bounding renders of exceptionally slow filters and expensive stages.
fn preroll(stage: &Harmonics, through_output: bool, wired: bool, rate: f64) -> (usize, usize) {
    let tape = stage.has_tape();
    let mut seconds = stage.readout_settle_s().max(READOUT_SETTLE_SECONDS);
    if wired || !tape {
        seconds += EXTRA_SETTLE_S;
    }
    let filter_seconds = FILTER_TIME_CONSTANTS * stage.spectrum_filter_decay_s(through_output);
    let fade = if filter_seconds > seconds {
        // A smooth onset excites slow poles far less than starting a
        // full-amplitude cosine from rest. Leave time at the full level.
        let limit = if tape || stage.last_circuit().is_some() {
            seconds + MAX_EXTRA_COSTLY_SETTLE_S
        } else {
            MAX_FILTER_SETTLE_S
        };
        let limit = limit.min(MAX_FILTER_SETTLE_FRAMES as f64 / rate);
        let fade = (1.5 * rate).ceil() as usize;
        seconds = seconds.max(filter_seconds.min(limit)).max(2.0);
        fade
    } else {
        0
    };
    ((seconds * rate).ceil() as usize, fade)
}

fn fade_in(signal: &mut [f64]) {
    let n = signal.len();
    let mut weights = bh7(2 * n);
    if let Some(first) = weights.next() {
        // Normalize the small nonzero endpoint to start at silence.
        signal[0] = 0.0;
        let scale = (1.0 - first).recip();
        for (sample, weight) in signal[1..].iter_mut().zip(weights) {
            *sample *= (weight - first) * scale;
        }
    }
}

/// An analysis frame for one layer trace, with its selected plot mode.
fn simulate(
    config: &HarmonicsAnalysisConfig,
    through_output: bool,
    tap: Option<Tap>,
    rate: f64,
    plan: Plan,
) -> Result<Raw, HarmonicsError> {
    let mut stage = Harmonics::try_analysis(config, rate, 1)?;
    // The top-level output filter is applied in periodic steady state below.
    let (settle, fade) = preroll(&stage, false, false, rate);
    let mut buf = plan.signal(settle);
    if stage.dynamic_layers() > 0 {
        stage.presettle(&buf[..plan.n]);
    }
    fade_in(&mut buf[..fade]);
    if let Some(Tap::SharedPrefix(after)) = tap {
        let mut trace = vec![0.0; buf.len()];
        stage.process_trace_after(&mut buf, after, &mut trace);
        buf = trace;
    } else {
        stage.process_layers(&mut [buf.as_mut_slice()]);
    }
    let measured = &mut buf[settle..];
    if let Some(filter) = stage.output_filter().filter(|_| through_output) {
        let (frame, tail) = measured.split_at_mut(plan.n);
        // Keep the measured jump of the layers while applying the periodic
        // filter response to the frame.
        for (sample, head) in tail.iter_mut().zip(frame.iter()) {
            *sample -= head;
        }
        periodic_through(frame, rate, |f| filter.response(f));
        for (sample, head) in tail.iter_mut().zip(frame.iter()) {
            *sample += head;
        }
    }
    Ok(analyse(measured, rate, plan, stage.spectrum_needs_window()))
}

/// One period `x` of a periodic signal at `rate` through a filter of
/// response `h`, in steady state (each DFT bin times `h` at its frequency).
fn periodic_through(x: &mut [f64], rate: f64, h: impl Fn(f64) -> Complex64) {
    use realfft::RealFftPlanner;
    let n = x.len();
    let mut planner = RealFftPlanner::<f64>::new();
    let fwd = planner.plan_fft_forward(n);
    let inv = planner.plan_fft_inverse(n);
    let mut spec = fwd.make_output_vec();
    fwd.process(x, &mut spec)
        .expect("FFT lengths match the plan");
    let last = spec.len() - 1;
    for (j, v) in spec.iter_mut().enumerate() {
        *v *= h(j as f64 * rate / n as f64);
        // A real filter is real at DC and Nyquist.
        if j == 0 || (j == last && n.is_multiple_of(2)) {
            v.im = 0.0;
        }
    }
    inv.process(&mut spec, x)
        .expect("FFT lengths match the plan");
    for v in x.iter_mut() {
        *v /= n as f64;
    }
}

fn bh7(n: usize) -> impl Iterator<Item = f64> {
    (0..n).map(move |i| {
        let t = 2.0 * PI * i as f64 / n as f64;
        BH7.iter()
            .enumerate()
            .map(|(m, &a)| if m % 2 == 0 { a } else { -a } * (m as f64 * t).cos())
            .sum()
    })
}

/// The window's noise per bin over a coherent partial's, against no window
/// (its equivalent noise bandwidth in bins).
fn bh7_noise_bins() -> f64 {
    (BH7[0] * BH7[0] + 0.5 * BH7[1..].iter().map(|a| a * a).sum::<f64>()) / (BH7[0] * BH7[0])
}

/// The plotted points' frequencies at `rate`.
fn plot_freqs(rate: f64) -> Vec<f64> {
    let (lo, hi) = (PLOT_LOW_HZ, 0.5 * rate);
    (0..SPECTRUM_POINTS)
        .map(|i| lo * (hi / lo).powf(i as f64 / (SPECTRUM_POINTS - 1) as f64))
        .collect()
}

/// The plotted points from per-bin levels `bin_db`: the highest and lowest
/// bin over each point's span; where a span holds no bin, both `fill_db`
/// interpolated in dB between the bins around it.
fn plot_points(bin_db: &[f64], fill_db: &[f64], rate: f64, bin_hz: f64) -> (Vec<f32>, Vec<f32>) {
    let half = bin_db.len() - 1;
    let freqs = plot_freqs(rate);
    let ratio = (freqs[1] / freqs[0]).sqrt();
    let round = |v: f64| ((v * 100.0).round() / 100.0) as f32;
    freqs
        .iter()
        .map(|&f| {
            let lo = ((f / ratio) / bin_hz).ceil() as usize;
            let hi = (((f * ratio) / bin_hz).ceil() as usize).min(half + 1);
            // Spans tile the axis ([f / r, f r) each): a bin lands on one point.
            if lo < hi {
                let span = &bin_db[lo..hi];
                let top = span.iter().copied().fold(f64::NEG_INFINITY, f64::max);
                let bottom = span.iter().copied().fold(f64::INFINITY, f64::min);
                (round(top), round(bottom))
            } else {
                let x = (f / bin_hz).min(half as f64);
                let j = (x.floor() as usize).min(half - 1);
                let t = x - j as f64;
                let v = round(fill_db[j] * (1.0 - t) + fill_db[j + 1] * t);
                (v, v)
            }
        })
        .unzip()
}

/// SplitMix64: the plotted noise's generator.
struct Rng(u64);

/// SplitMix64's state step.
const GOLDEN_GAMMA: u64 = 0x9e37_79b9_7f4a_7c15;

impl Rng {
    /// The generator as it stands when drawing bin `j`'s noise: each bin
    /// takes [`NOISE_AVERAGES`] steps, and the state only adds a constant.
    fn at_bin(j: usize) -> Self {
        let steps = (j as u64).wrapping_mul(u64::from(NOISE_AVERAGES));
        Self(NOISE_SEED.wrapping_add(steps.wrapping_mul(GOLDEN_GAMMA)))
    }

    /// Uniform in (0, 1].
    fn unit(&mut self) -> f64 {
        self.0 = self.0.wrapping_add(GOLDEN_GAMMA);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        ((z >> 11) as f64 + 1.0) / (1u64 << 53) as f64
    }

    /// One bin's noise power over [`NOISE_AVERAGES`] frames, mean 1: each
    /// frame's |X|² of complex Gaussian noise is exponential, and the sum of
    /// `m` exponentials is `−ln` of the product of `m` uniforms.
    fn averaged_power(&mut self) -> f64 {
        let product: f64 = (0..NOISE_AVERAGES).map(|_| self.unit()).product();
        -product.ln() / f64::from(NOISE_AVERAGES)
    }
}

/// Bin `j` as plotted, dB: its signal (unwindowed, or windowed) plus the
/// noise power `p` drawn for it, DC left out.
fn bin_db(raw: &Raw, j: usize, p: f64) -> f64 {
    let signal = if j == 0 { 0.0 } else { f64::from(raw.bins[j]) };
    power_to_db(signal + p, PLOT_FLOOR_DB)
}

/// The plot: each bin ([`bin_db`]) with a draw of `floor(j)` (bin `j`'s
/// mean noise power relative to the fundamental, including the window's
/// noise bandwidth).
fn plotted(raw: &Raw, plan: Plan, rate: f64, floor: impl Fn(usize) -> f64) -> (Vec<f32>, Vec<f32>) {
    let mut rng = Rng(NOISE_SEED);
    let mut total = Vec::with_capacity(raw.bins.len());
    let mut noise = if raw.windowed {
        Vec::new()
    } else {
        Vec::with_capacity(raw.bins.len())
    };
    for j in 0..raw.bins.len() {
        let p = floor(j) * rng.averaged_power();
        total.push(bin_db(raw, j, p));
        if !raw.windowed {
            noise.push(power_to_db(p, PLOT_FLOOR_DB));
        }
    }
    let fill = if raw.windowed { &total } else { &noise };
    plot_points(&total, fill, rate, rate / plan.n as f64)
}

/// Bins `first..first + count` as [`plotted`] draws them, rounded as the
/// plotted points are.
fn range_db(raw: &Raw, first: usize, count: usize, floor: impl Fn(usize) -> f64) -> Vec<f32> {
    let mut rng = Rng::at_bin(first);
    (first..first + count)
        .map(|j| {
            let p = floor(j) * rng.averaged_power();
            ((bin_db(raw, j, p) * 100.0).round() / 100.0) as f32
        })
        .collect()
}

/// Use the coherent bins for measurements and the trace's chosen mode
/// for the plot.
fn analyse(measured: &[f64], rate: f64, plan: Plan, windowed: bool) -> Raw {
    let n = plan.n;
    let (out, tail) = measured.split_at(n);
    let half = n / 2;
    let bin_hz = rate / n as f64;
    let fft = realfft::RealFftPlanner::<f64>::new().plan_fft_forward(n);
    let mut scratch = fft.make_scratch_vec();
    let mut transform = |mut x: Vec<f64>| {
        let mut spec = fft.make_output_vec();
        fft.process_with_scratch(&mut x, &mut spec, &mut scratch)
            .expect("FFT lengths match the plan");
        spec
    };
    let rect = transform(out.to_vec());
    let h1 = rect[plan.bin].norm_sqr();
    if !h1.is_finite() || measured.iter().any(|v| !v.is_finite()) {
        return Raw::failed("Non-finite spectrum".into());
    }
    if h1 == 0.0 {
        return Raw::failed("No measurable fundamental".into());
    }
    let out_amp = 2.0 * h1.sqrt() / n as f64;
    let gain_db = 20.0 * (out_amp / plan.amp).log10();
    // Every bin is one order (module docs): sum by where it lands.
    let cinv = inverse_mod_pow2(plan.bin, n);
    let (mut thd, mut band) = (0.0, 0.0);
    for (j, x) in rect.iter().enumerate().take(half + 1).skip(1) {
        if j == plan.bin {
            continue;
        }
        let p = x.norm_sqr() / h1;
        let f = j as f64 * bin_hz;
        if (BAND_HZ.0..=BAND_HZ.1).contains(&f) {
            band += p;
        }
        let k = j.wrapping_mul(cinv) % n;
        let k = k.min(n - k);
        if k <= half / plan.bin {
            thd += p;
        }
    }
    let peaks = (2..=MAX_LABEL_ORDER)
        .filter_map(|k| {
            let j = plan.bin_of(k);
            let level_db = power_to_db(rect[j].norm_sqr() / h1, f64::NEG_INFINITY);
            (level_db > LABEL_FLOOR_DB).then_some(HarmonicsSpectrumPeak {
                order: k as u32,
                freq_hz: j as f64 * bin_hz,
                level_db,
                aliased: k * plan.bin > half,
            })
        })
        .collect();
    let windowed = windowed
        || tail
            .iter()
            .zip(out)
            .any(|(a, b)| (a - b).abs() > PI * out_amp * LEAK_LIMIT);
    let (spec, reference) = if windowed {
        let mean = out.iter().sum::<f64>() / n as f64;
        let tapered = out.iter().zip(bh7(n)).map(|(x, w)| (x - mean) * w);
        let spec = transform(tapered.collect());
        let reference = spec[plan.bin].norm_sqr();
        (spec, reference)
    } else {
        (rect, h1)
    };
    let bins = spec
        .iter()
        .map(|x| (x.norm_sqr() / reference) as f32)
        .collect();
    // Output sample i has phase (i c mod n) / n. Use the inverse to get
    // just the samples needed for the one-cycle readout.
    let wave = (0..WAVE_POINTS)
        .map(|m| out[(m * (n / WAVE_POINTS)).wrapping_mul(cinv) % n] as f32)
        .collect();
    if !gain_db.is_finite()
        || !thd.is_finite()
        || !band.is_finite()
        || !reference.is_finite()
        || reference <= 0.0
    {
        return Raw::failed("Non-finite spectrum".into());
    }
    Raw {
        failure: None,
        gain_db,
        thd,
        band,
        out_amp,
        bins,
        windowed,
        peaks,
        wave,
    }
}

/// A line by its config's parameters, the rate and the tone.
type Key = (String, [u64; 3], usize);
static CACHE: Mutex<Lru<Key, Arc<Raw>>> = Mutex::new(Lru::new(CACHE_ENTRIES));

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn key(
    config: &HarmonicsAnalysisConfig,
    through_output: bool,
    after: Option<Tap>,
    rate: f64,
    plan: Plan,
) -> Key {
    let layers: Vec<_> = config.layers.iter().map(unlabeled).collect();
    (
        format!(
            // With the follow, the volume it is built at and the layers it
            // moves (not serialized, so named here).
            "{} dc_block={} {layers:?} output={} through={through_output} after={after:?} {}",
            config.enabled,
            config.dc_block,
            crate::harmonics::output_stage::config_key(config),
            crate::harmonics::follow::cache_key(config)
        ),
        [rate.to_bits(), plan.freq.to_bits(), plan.amp.to_bits()],
        plan.n,
    )
}

/// The output word's noise power (rounding plus the dither's unshaped
/// variance), full scale ±1.
fn word_noise(word: &HarmonicsSpectrumWord) -> f64 {
    bits_noise(word.bits, word.dither)
}

/// The noise power of a `bits` word rounded with `dither`, full scale ±1.
fn bits_noise(bits: u32, dither: audivane_protocol::DitherKind) -> f64 {
    let lsb = 2f64.powi(1 - bits.clamp(1, 64) as i32);
    lsb * lsb * (1.0 / 12.0 + audivane_protocol::dither_variance_lsb2(dither))
}

/// The source word's noise power (TPDF dither assumed), full scale ±1;
/// zero when its depth is unknown.
fn source_noise(word: &HarmonicsSpectrumWord) -> f64 {
    word.source_bits.map_or(0.0, |bits| {
        bits_noise(bits, audivane_protocol::DitherKind::Tpdf)
    })
}

/// The words' noise relative to the fundamental's power: the output's
/// against the fundamental out, the source's against the tone in (it rides
/// the tone through the stage), and the source's Nyquist, Hz.
fn word_rel(raw: &Raw, rate: f64, plan: Plan, word: &HarmonicsSpectrumWord) -> (f64, f64, f64) {
    let fund = raw.out_amp;
    let nyq = 0.5 * rate;
    // The source's noise fills up to its own Nyquist (upsampled, the rest
    // is the upsampler's stopband).
    let src_nyq = word
        .source_rate_hz
        .map_or(nyq, |r| (0.5 * f64::from(r)).clamp(1.0, nyq));
    let out_rel = word_noise(word) / (0.5 * fund * fund);
    let src_rel = source_noise(word) / (0.5 * plan.amp * plan.amp);
    (out_rel, src_rel, src_nyq)
}

/// Bin `j`'s mean noise power relative to the fundamental.
fn noise_floor(
    raw: &Raw,
    rate: f64,
    plan: Plan,
    word: &HarmonicsSpectrumWord,
) -> impl Fn(usize) -> f64 {
    let (out_rel, src_rel, src_nyq) = word_rel(raw, rate, plan, word);
    let nyq = 0.5 * rate;
    // A partial of peak A gives |X| = A n / 2 unwindowed and white noise of
    // variance σ² gives E|X|² = σ² n, so per bin σ² n / (A n / 2)² =
    // (σ² / (A² / 2)) · 2 / n; the source's σ² over a narrower band is
    // denser by nyq / src_nyq. A taper adds its equivalent noise bandwidth.
    let bandwidth = if raw.windowed { bh7_noise_bins() } else { 1.0 };
    let per_bin = bandwidth * 2.0 / plan.n as f64;
    let out_floor = out_rel * per_bin;
    let src_floor = src_rel * per_bin * nyq / src_nyq;
    let src_top = (src_nyq * plan.n as f64 / rate).floor() as usize;
    move |j: usize| out_floor + if j <= src_top { src_floor } else { 0.0 }
}

/// The line with the output word applied.
fn finish(
    raw: &Raw,
    trace: HarmonicsSpectrumTrace,
    rate: f64,
    plan: Plan,
    word: &HarmonicsSpectrumWord,
) -> HarmonicsSpectrumLine {
    if let Some(reason) = &raw.failure {
        return HarmonicsSpectrumLine {
            failure: Some(reason.clone()),
            trace,
            gain_db: FLOOR_DB,
            thd_db: FLOOR_DB,
            thd_n_db: FLOOR_DB,
            floor_db: PLOT_FLOOR_DB,
            windowed: false,
            levels_db: vec![PLOT_FLOOR_DB as f32; SPECTRUM_POINTS],
            levels_lo_db: vec![PLOT_FLOOR_DB as f32; SPECTRUM_POINTS],
            peaks: Vec::new(),
            wave: vec![0.; WAVE_POINTS],
        };
    }
    let nyq = 0.5 * rate;
    let (out_rel, src_rel, src_nyq) = word_rel(raw, rate, plan, word);
    let in_band = |top: f64, width: f64| ((BAND_HZ.1.min(top) - BAND_HZ.0) / width).max(0.0);
    let floor = noise_floor(raw, rate, plan, word);
    let floor_db = power_to_db(floor(0), PLOT_FLOOR_DB);
    let (levels_db, levels_lo_db) = plotted(raw, plan, rate, floor);
    let noise_in_band = out_rel * in_band(nyq, nyq) + src_rel * in_band(src_nyq, src_nyq);
    HarmonicsSpectrumLine {
        failure: None,
        trace,
        gain_db: raw.gain_db,
        thd_db: power_to_db(raw.thd, FLOOR_DB),
        thd_n_db: power_to_db(raw.band + noise_in_band, FLOOR_DB),
        floor_db,
        windowed: raw.windowed,
        levels_db,
        levels_lo_db,
        peaks: raw.peaks.clone(),
        wave: raw.wave.clone(),
    }
}

/// The distortion spectrum of `config` at `output_rate` for a sine at
/// `freq_hz` and `level_dbfs`, one line per trace (empty: the whole stage),
/// with the floor and THD+N of `word` (module docs; cached per line).
/// Off the audio thread. Each uncached line renders its settling time and
/// one analysis frame.
pub fn spectrum(
    config: &HarmonicsAnalysisConfig,
    output_rate: f64,
    freq_hz: f64,
    level_dbfs: f64,
    traces: &[HarmonicsSpectrumTrace],
    word: HarmonicsSpectrumWord,
) -> Result<HarmonicsSpectrum, HarmonicsError> {
    validate_request(output_rate, freq_hz, level_dbfs, traces)?;
    let traces = if traces.is_empty() {
        &[HarmonicsSpectrumTrace::Stage][..]
    } else {
        traces
    };
    crate::harmonics::validate_supply_links(config).map_err(HarmonicsError::InvalidLevel)?;
    let shared = config.enabled
        && crate::harmonics::supply::resolve(config)
            .active_layers()
            .any(|l| {
                matches!(l, HarmonicsLayer::Chebyshev(c)
                if c.amount > 0.0 && c.shared_plate_depth().is_some())
            });
    let configs = traces
        .iter()
        .cloned()
        .map(|t| {
            if let HarmonicsSpectrumTrace::After { layer } = t
                && let Some(prefix) = config.layers.get(..=layer as usize)
            {
                let n = prefix
                    .iter()
                    .filter(|l| l.enabled() && l.amount() > 0.0)
                    .count();
                if shared && n > 0 {
                    return Ok((config.clone(), false, Some(Tap::SharedPrefix(n))));
                }
                // An inactive receiver's link may point past this prefix.
                let (mut c, through) = trace_config(config, t)?;
                let len = c.layers.len();
                for l in &mut c.layers {
                    if let HarmonicsLayer::Chebyshev(l) = l
                        && l.shared_supply
                            .is_some_and(|link| link.donor_layer as usize >= len)
                    {
                        l.shared_supply = None;
                    }
                }
                return Ok((c, through, None));
            }
            trace_config(config, t).map(|(c, through)| (c, through, None))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let tape = configs
        .iter()
        .any(|(config, _, _)| config.enabled && contains_tape(&config.layers));
    let plan = Plan::at(output_rate, freq_hz, level_dbfs, tape);
    let keys: Vec<Key> = configs
        .iter()
        .map(|(c, through, after)| key(c, *through, after.clone(), output_rate, plan))
        .collect();
    let mut raws: Vec<Option<Arc<Raw>>> = keys
        .iter()
        .map(|k| lock(&CACHE).get_mut(k).cloned())
        .collect();
    // The missing lines (each config once), on up to `max_threads()` threads.
    let mut todo: Vec<usize> = Vec::new();
    for (i, r) in raws.iter().enumerate() {
        if r.is_none() && !todo.iter().any(|&j| keys[j] == keys[i]) {
            todo.push(i);
        }
    }
    for chunk in todo.chunks(max_threads()) {
        let done: Vec<Result<Raw, HarmonicsError>> = std::thread::scope(|s| {
            let handles: Vec<_> = chunk
                .iter()
                .map(|&i| {
                    let (cfg, through, after) = &configs[i];
                    s.spawn(move || simulate(cfg, *through, after.clone(), output_rate, plan))
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap_or_else(|p| std::panic::resume_unwind(p)))
                .collect()
        });
        for (&i, raw) in chunk.iter().zip(done) {
            let raw = Arc::new(raw?);
            lock(&CACHE).get_or_insert_with(keys[i].clone(), || raw.clone());
            raws[i] = Some(raw);
        }
    }
    let lines = traces
        .iter()
        .zip(&keys)
        .enumerate()
        .map(|(i, (t, k))| {
            let raw = raws[i].clone().unwrap_or_else(|| {
                let j = keys.iter().position(|kj| kj == k).expect("own key");
                raws[j].clone().expect("simulated above")
            });
            finish(&raw, t.clone(), output_rate, plan, &word)
        })
        .collect();
    Ok(HarmonicsSpectrum {
        rate_hz: output_rate,
        freq_hz: plan.freq,
        level_dbfs,
        bin_hz: output_rate / plan.n as f64,
        word,
        freqs_hz: plot_freqs(output_rate)
            .into_iter()
            .map(|f| f as f32)
            .collect(),
        lines,
    })
}

/// Empty the cache.
pub(crate) fn clear_cache() {
    lock(&CACHE).clear();
}

fn validate_request(
    output_rate: f64,
    freq_hz: f64,
    level_dbfs: f64,
    traces: &[HarmonicsSpectrumTrace],
) -> Result<(), HarmonicsError> {
    if !output_rate.is_finite() || output_rate <= 0.0 {
        return Err(HarmonicsError::InvalidSampleRate);
    }
    let top = MAX_TONE_FRACTION * output_rate;
    if !(MIN_TONE_HZ..=top).contains(&freq_hz) {
        return Err(HarmonicsError::InvalidLevel(format!(
            "freq_hz must be in {MIN_TONE_HZ}..={top} (got {freq_hz})"
        )));
    }
    if !(MIN_LEVEL_DBFS..=0.0).contains(&level_dbfs) {
        return Err(HarmonicsError::InvalidLevel(format!(
            "level_dbfs must be in {MIN_LEVEL_DBFS}..=0 (got {level_dbfs})"
        )));
    }
    if traces.len() > MAX_TRACES {
        return Err(HarmonicsError::InvalidLevel(format!(
            "at most {MAX_TRACES} traces"
        )));
    }
    Ok(())
}

/// The coherent tone of a wiring's spectrum.
fn wiring_plan(config: &HarmonicsConfig, output_rate: f64, freq_hz: f64, level_dbfs: f64) -> Plan {
    // Reserve the tape budget for the whole wiring, so comparing another
    // device never changes its tone or the common bin width.
    let tape = config.enabled
        && config.devices.iter().any(|device| {
            matches!(&device.kind, HarmonicsDeviceKind::Amplifier(amp)
            if amp.active_model == HarmonicsModelKind::Approximation
                && amp.approximation.as_ref().is_some_and(|fit| contains_tape(&fit.layers)))
        });
    Plan::at(output_rate, freq_hz, level_dbfs, tape)
}

/// A wiring line's cache key.
fn wiring_key(
    config: &HarmonicsConfig,
    trace: &HarmonicsSpectrumTrace,
    output_rate: f64,
    plan: Plan,
) -> Key {
    (
        format!("wiring {config:?} {trace:?}"),
        [
            output_rate.to_bits(),
            plan.freq.to_bits(),
            plan.amp.to_bits(),
        ],
        plan.n,
    )
}

pub fn wiring_spectrum(
    config: &HarmonicsConfig,
    output_rate: f64,
    freq_hz: f64,
    level_dbfs: f64,
    traces: &[HarmonicsSpectrumTrace],
    word: HarmonicsSpectrumWord,
) -> Result<HarmonicsSpectrum, HarmonicsError> {
    validate_request(output_rate, freq_hz, level_dbfs, traces)?;
    let traces = if traces.is_empty() {
        &[HarmonicsSpectrumTrace::Stage][..]
    } else {
        traces
    };
    let plan = wiring_plan(config, output_rate, freq_hz, level_dbfs);
    let mut lines = Vec::with_capacity(traces.len());
    for trace in traces {
        let key = wiring_key(config, trace, output_rate, plan);
        let cached = lock(&CACHE).get_mut(&key).cloned();
        let raw = if let Some(cached) = cached {
            cached
        } else {
            let mut stage = match trace {
                HarmonicsSpectrumTrace::Stage => Harmonics::try_new(config, output_rate, 1)?,
                HarmonicsSpectrumTrace::Device { device, isolated } => {
                    Harmonics::trace_wiring(config, output_rate, device, *isolated)?
                }
                _ => {
                    return Err(HarmonicsError::InvalidLevel(
                        "Harmonics wiring traces use device IDs".into(),
                    ));
                }
            };
            stage.detach_measurement();
            let (settle, fade) = preroll(&stage, true, true, output_rate);
            let mut signal = plan.signal(settle);
            fade_in(&mut signal[..fade]);
            stage.process(&mut [&mut signal]);
            let raw = Arc::new(if let Some(reason) = stage.measurement_failure(&signal) {
                Raw::failed(reason)
            } else {
                analyse(
                    &signal[settle..],
                    output_rate,
                    plan,
                    stage.spectrum_needs_window(),
                )
            });
            lock(&CACHE).get_or_insert_with(key, || raw.clone());
            raw
        };
        lines.push(finish(&raw, trace.clone(), output_rate, plan, &word));
    }
    Ok(HarmonicsSpectrum {
        rate_hz: output_rate,
        freq_hz: plan.freq,
        level_dbfs,
        bin_hz: output_rate / plan.n as f64,
        word,
        freqs_hz: plot_freqs(output_rate)
            .into_iter()
            .map(|f| f as f32)
            .collect(),
        lines,
    })
}

/// The bins `range_hz` covers (DC left out, at most [`MAX_RANGE_BINS`] from
/// its low end) on a grid of `n` points.
fn range_bins(range_hz: [f64; 2], rate: f64, n: usize) -> Result<(usize, usize), HarmonicsError> {
    let [lo, hi] = range_hz;
    if !(lo.is_finite() && hi.is_finite() && lo <= hi) {
        return Err(HarmonicsError::InvalidLevel(format!(
            "range_hz must be finite and ascending (got {lo}..{hi})"
        )));
    }
    let bin_hz = rate / n as f64;
    let first = ((lo / bin_hz).ceil().max(1.0) as usize).min(n / 2 + 1);
    let last = ((hi / bin_hz).floor().max(0.0) as usize).min(n / 2);
    Ok((first, (last + 1).saturating_sub(first).min(MAX_RANGE_BINS)))
}

/// The per-bin levels of [`wiring_spectrum`]'s lines over `range_hz`, for a
/// zoomed plot: each bin as its plotted points take it (the same noise draw),
/// from the cache only. A line that is not cached is `None` (the plotted
/// points stand). Off the audio thread; never simulates.
pub fn wiring_spectrum_bins(
    config: &HarmonicsConfig,
    output_rate: f64,
    freq_hz: f64,
    level_dbfs: f64,
    traces: &[HarmonicsSpectrumTrace],
    word: HarmonicsSpectrumWord,
    range_hz: [f64; 2],
) -> Result<HarmonicsSpectrumBins, HarmonicsError> {
    validate_request(output_rate, freq_hz, level_dbfs, traces)?;
    let traces = if traces.is_empty() {
        &[HarmonicsSpectrumTrace::Stage][..]
    } else {
        traces
    };
    let plan = wiring_plan(config, output_rate, freq_hz, level_dbfs);
    let (first, count) = range_bins(range_hz, output_rate, plan.n)?;
    let lines = traces
        .iter()
        .map(|trace| {
            let key = wiring_key(config, trace, output_rate, plan);
            let raw = lock(&CACHE).get_mut(&key).cloned()?;
            if raw.failure.is_some() {
                return None;
            }
            let floor = noise_floor(&raw, output_rate, plan, &word);
            Some(range_db(&raw, first, count, floor))
        })
        .collect();
    Ok(HarmonicsSpectrumBins {
        rate_hz: output_rate,
        freq_hz: plan.freq,
        bin_hz: output_rate / plan.n as f64,
        first_bin: first as u32,
        lines,
    })
}

#[cfg(test)]
mod tests;
