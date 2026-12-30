//! Native golden output for the full [`Chain`] and [`AbChain`] over a fixed
//! block schedule, rendered inline and with channel workers attached.
//!
//! The point is to prove that a later change (wasm32 target gating in
//! `dsp-core`) leaves native full-chain output bit for bit unchanged. The
//! fixture holds only SHA-256 digests of the rendered output samples (the
//! chain's interleaved left-justified i32 samples converted exactly to f64
//! and divided by 2^31, written little endian), one per config, rate,
//! variant and A/B side.
//!
//! The digests depend on the CPU (runtime AVX2/FMA dispatch), the compiler and
//! the flags, so the fixture is not checked in. Point `AUDIVANE_GOLDEN_FIXTURE`
//! at a file: bless it at the base revision, then compare at the change on the
//! same machine and toolchain. Without the variable the test does nothing.
//! Write the fixture with `AUDIVANE_BLESS_GOLDEN=1`; a mismatch otherwise
//! names the config, variant, side, rate and both digests. `AUDIVANE_CPUS`
//! bounds the configs rendered side by side.
//!
//! For example, from `dsp/`:
//!
//! ```text
//! AUDIVANE_GOLDEN_FIXTURE=/path/to/chain-base-026ed156.json \
//!   cargo test -p audivane-dsp-core --test chain chain_golden
//!
//! AUDIVANE_GOLDEN_FIXTURE=/path/to/chain-base-026ed156.json \
//! AUDIVANE_BLESS_GOLDEN=1 \
//!   cargo test -p audivane-dsp-core --test chain chain_golden
//! ```
//!
//! Every single chain uses `Chain::with_seed` with an explicit dither seed.
//! `AbChain::new` has no seed parameter and uses the crate's fixed default
//! seed; the A/B config runs with dither off, so its digests do not depend on
//! it.
//!
//! The fixed schedule repeats `1024, 300, 1, 0, 511, 128, 1023, 37` input
//! frames (the last block is partial at both rates) and calls `reset()` once,
//! after the first block boundary at or past 8,000 input frames. Each config
//! runs 0.5 s at its rate. The dither and full configs use 16-bit shaped
//! dither and 24-bit shaped dither respectively; all other configs use exact
//! 32-bit output with dither off so the hash sees the chain's f64 signal to
//! the last bit the i32 container carries.

use audivane_dsp_core::chain::workers::LanePool;
use audivane_dsp_core::chain::{AbChain, Chain, ChainSpec, Side};
use audivane_dsp_core::convolution::matrix::ConvIrs;
use audivane_dsp_core::level::ab_level::AbLevel;
use audivane_dsp_core::level::gain::StereoGainRamp;
use audivane_protocol::{
    Band, ChainConfig, ChannelEq, ConvolutionConfig, CrossfeedConfig, CrossfeedMode, DitherKind,
    EqProfile, FilterType, LimiterConfig, LimiterMode, OutputConfig, RateTarget, TiltConfig,
    TiltPivot, ToneConfig, UpsamplerConfig, harmonics_system,
};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::f64::consts::TAU;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

/// Largest input block in the schedule.
const MAX_BLOCK: usize = 1024;
/// Render length, seconds.
const SECONDS: f64 = 0.5;
/// Input frame count after which one block boundary resets the chain.
const RESET_AT: usize = 8_000;
/// Explicit dither seed for every single chain.
const DITHER_SEED: u64 = 0x0D1E_7A11_5EED_0042;
/// Fixed schedule pattern; repeated until the render length is covered.
const SCHEDULE_PATTERN: [usize; 8] = [1024, 300, 1, 0, 511, 128, 1023, 37];

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Variant {
    Inline,
    Workers,
}

impl Variant {
    fn id(self) -> &'static str {
        match self {
            Self::Inline => "inline",
            Self::Workers => "workers",
        }
    }
}

struct Entry {
    config: &'static str,
    variant: Variant,
    side: Option<&'static str>,
    rate: u32,
    sha256: String,
    /// Whether the workers variant actually split onto workers.
    attached: Option<bool>,
}

struct AbCase {
    a: ChainConfig,
    b: ChainConfig,
    irs_a: Option<ConvIrs>,
    irs_b: Option<ConvIrs>,
    level: AbLevel,
}

#[allow(clippy::large_enum_variant)]
enum CaseKind {
    Single {
        config: ChainConfig,
        irs: Option<ConvIrs>,
    },
    Ab(Box<AbCase>),
}

struct Case {
    name: &'static str,
    rate: u32,
    kind: CaseKind,
}

/// Deterministic, music-like stereo input: three tones, a seeded noise burst
/// at 0.16-0.26 s, and one loud passage at 0.34-0.42 s peaking just under
/// 0 dBFS (so the limiter and quantizer clips engage), interleaved as f32.
fn input(rate: u32) -> Vec<f32> {
    let rate_f = f64::from(rate);
    let n = (rate_f * SECONDS).round() as usize;
    let mut out = Vec::with_capacity(n * 2);
    let mut seed_left = 0x5eed_1234_u64;
    let mut seed_right = 0x0bad_c0de_u64;
    let edge = 0.005;
    for i in 0..n {
        let t = i as f64 / rate_f;
        let tones = |a: [f64; 3], phase: [f64; 3]| {
            a[0] * (TAU * 110.0 * t + phase[0]).sin()
                + a[1] * (TAU * 440.0 * t + phase[1]).sin()
                + a[2] * (TAU * 1_870.0 * t + phase[2]).sin()
        };
        let noise = |seed: &mut u64| {
            *seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((*seed >> 11) as f64 / (1u64 << 53) as f64) * 2.0 - 1.0
        };
        let burst = if (0.16..0.26).contains(&t) {
            let w = 0.5 - 0.5 * (TAU * (t - 0.16) / 0.1).cos();
            0.30 * w
        } else {
            0.0
        };
        let mut l = tones([0.30, 0.18, 0.10], [0.0, 0.3, 1.1]) + burst * noise(&mut seed_left);
        let mut r = tones([0.28, 0.20, 0.09], [0.2, -0.4, 2.0]) + burst * noise(&mut seed_right);
        let w = {
            let fade = |x: f64| (x / edge).clamp(0.0, 1.0);
            if !(0.34..0.42).contains(&t) {
                0.0
            } else {
                fade(t - 0.34).min(fade(0.42 - t))
            }
        };
        if w > 0.0 {
            let loud_l = 0.98 * (TAU * 220.0 * t).sin();
            let loud_r = 0.96 * (TAU * 220.0 * t + 0.7).sin();
            l = l * (1.0 - w) + loud_l * w;
            r = r * (1.0 - w) + loud_r * w;
        }
        out.push(l as f32);
        out.push(r as f32);
    }
    out
}

fn schedule(total: usize) -> Vec<usize> {
    let mut out = Vec::new();
    let mut sum = 0;
    let mut i = 0;
    while sum < total {
        let n = SCHEDULE_PATTERN[i % SCHEDULE_PATTERN.len()].min(total - sum);
        out.push(n);
        sum += n;
        i += 1;
    }
    out
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn hash_samples(hash: &mut Sha256, out: &[i32], frames: usize, channels: usize) {
    for &sample in &out[..frames * channels] {
        hash.update((f64::from(sample) / 2f64.powi(31)).to_le_bytes());
    }
}

fn pool() -> std::sync::Arc<LanePool> {
    let pool = LanePool::spawn(1, |_| ()).unwrap();
    assert!(pool.wait_started(Duration::from_secs(10)), "workers start");
    pool.set_min_wait(Duration::from_secs(60));
    #[cfg(feature = "test-worker-sync")]
    pool.synchronize_test_workers();
    pool
}

fn render_chain(
    config: &ChainConfig,
    irs: Option<&ConvIrs>,
    rate: u32,
    workers: bool,
) -> (String, bool) {
    let spec = ChainSpec {
        config: config.clone(),
        sample_rate: rate,
        channels: 2,
        max_block: MAX_BLOCK,
        irs: irs.cloned(),
    };
    let mut chain = Chain::with_seed(spec, DITHER_SEED);
    let pool = workers.then(pool);
    let attached = pool.as_ref().is_some_and(|pool| chain.attach_workers(pool));
    let input = input(rate);
    let blocks = schedule(input.len() / 2);
    let mut hash = Sha256::new();
    let mut out = vec![0i32; chain.max_output_frames() * 2];
    let mut gain = StereoGainRamp::unity(chain.output_rate());
    let mut pos = 0;
    let mut reset_done = false;
    for n in blocks {
        let block = &input[pos * 2..(pos + n) * 2];
        chain.process_f32_with_gain(block, &mut out, &mut gain);
        let k = chain.output_frames(n);
        hash_samples(&mut hash, &out, k, 2);
        pos += n;
        if !reset_done && pos >= RESET_AT {
            chain.reset();
            reset_done = true;
        }
    }
    assert!(reset_done, "the schedule crossed the reset point");
    assert_eq!(pos, input.len() / 2);
    if attached {
        assert_eq!(
            chain.worker_late_blocks(),
            0,
            "a worker missed its deadline"
        );
    }
    // Keep the pool alive until the chain is dropped, matching playback.
    drop(chain);
    (hex(&hash.finalize()), attached)
}

#[allow(clippy::too_many_arguments)]
fn render_ab(
    a: &ChainConfig,
    b: &ChainConfig,
    irs_a: Option<&ConvIrs>,
    irs_b: Option<&ConvIrs>,
    level: AbLevel,
    rate: u32,
    workers: bool,
    side: Side,
) -> (String, bool) {
    let spec = |config: &ChainConfig, irs: Option<&ConvIrs>| ChainSpec {
        config: config.clone(),
        sample_rate: rate,
        channels: 2,
        max_block: MAX_BLOCK,
        irs: irs.cloned(),
    };
    let mut ab = AbChain::new(spec(a, irs_a), spec(b, irs_b), level).expect("A/B chain builds");
    let pool = workers.then(pool);
    let attached = pool.as_ref().is_some_and(|pool| ab.attach_workers(pool));
    ab.select(side, 0);
    let input = input(rate);
    let blocks = schedule(input.len() / 2);
    let mut hash = Sha256::new();
    let mut out = vec![0i32; ab.max_output_frames() * 2];
    let mut gain = StereoGainRamp::unity(ab.output_rate());
    let mut pos = 0;
    let mut reset_done = false;
    for n in blocks {
        let block = &input[pos * 2..(pos + n) * 2];
        ab.process_f32_with_gain(block, &mut out, &mut gain);
        let k = ab.output_frames(n);
        hash_samples(&mut hash, &out, k, 2);
        pos += n;
        if !reset_done && pos >= RESET_AT {
            ab.reset();
            reset_done = true;
        }
    }
    assert!(reset_done, "the schedule crossed the reset point");
    assert_eq!(pos, input.len() / 2);
    assert_eq!(ab.current(), side, "reset keeps the selected A/B side");
    if attached {
        assert_eq!(ab.worker_late_blocks(), 0, "a worker missed its deadline");
    }
    drop(ab);
    (hex(&hash.finalize()), attached)
}

fn unit_output(bits: u32, dither: DitherKind) -> OutputConfig {
    OutputConfig { bits, dither }
}

fn base_config() -> ChainConfig {
    ChainConfig {
        output: unit_output(32, DitherKind::None),
        ..ChainConfig::neutral()
    }
}

fn band(kind: FilterType, freq_hz: f64, gain_db: f64, q: f64) -> Band {
    Band {
        kind,
        freq_hz,
        gain_db,
        q,
        enabled: true,
    }
}

/// A minimal per-channel EQ stage so a config can still split onto workers
/// when the stage under test stays on the audio thread (crossfeed, limiter,
/// dither).
fn lane_eq() -> EqProfile {
    EqProfile {
        name: "lane-eq".into(),
        preamp_db: -1.0,
        bands: vec![band(FilterType::Peaking, 1_200.0, 1.5, 1.0)],
        ..Default::default()
    }
}

fn eq_profile(name: &str, shift: f64) -> EqProfile {
    EqProfile {
        name: name.into(),
        preamp_db: -3.0,
        bands: vec![
            band(FilterType::Peaking, 1_000.0, 3.0 - shift, 1.0),
            band(FilterType::LowShelf, 100.0, -2.0, 0.7),
            band(FilterType::HighShelf, 8_000.0, 1.5, 0.7),
            band(FilterType::LowPass, 18_000.0, 0.0, 0.707),
        ],
        left: Some(ChannelEq {
            enabled: true,
            preamp_db: -1.0,
            bands: vec![band(FilterType::Peaking, 250.0, -1.5, 1.5)],
        }),
        right: Some(ChannelEq {
            enabled: true,
            preamp_db: -2.0,
            bands: vec![band(FilterType::Peaking, 500.0, 2.0 + shift, 1.0)],
        }),
        tilt: Some(TiltConfig {
            enabled: true,
            slope_db_per_oct: Some(-0.7),
            total_db: None,
            start_hz: 20.0,
            end_hz: 1_000.0,
            pivot: TiltPivot::End,
        }),
        tone: Some(ToneConfig {
            bass_db: 1.5,
            treble_db: -1.0,
        }),
        ..Default::default()
    }
}

fn irs(channels: usize, taps: usize, seed: u64) -> Vec<Vec<f64>> {
    let mut seed = seed;
    let mut lcg = || {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((seed >> 11) as f64 / (1u64 << 53) as f64) * 2.0 - 1.0
    };
    (0..channels)
        .map(|_| {
            (0..taps)
                .map(|i| lcg() * (-(i as f64) / 8_000.0).exp() * 0.02)
                .collect()
        })
        .collect()
}

fn convolution_config(name: &str, gain_db: f64) -> ConvolutionConfig {
    ConvolutionConfig {
        name: Some(name.into()),
        enabled: true,
        ir_path: "unused.wav".into(),
        gain_db,
        matrix: None,
        calibration: false,
        ir_lead: None,
    }
}

fn crossfeed_config() -> CrossfeedConfig {
    CrossfeedConfig {
        enabled: true,
        mode: CrossfeedMode::Bs2bCustom,
        cutoff_hz: 700.0,
        feed_db: 4.5,
        width: 0.85,
        mono_bass: true,
        mono_bass_hz: 90.0,
        ..Default::default()
    }
}

fn upsampler_config(ratio: u32) -> UpsamplerConfig {
    UpsamplerConfig {
        target: RateTarget::Ratio(ratio),
        preset: Some("kaiser_steep".into()),
        design: None,
    }
}

fn limiter_config(mode: LimiterMode) -> LimiterConfig {
    LimiterConfig {
        mode,
        ceiling_dbfs: -0.5,
        lookahead_ms: 5.0,
        release_ms: 100.0,
    }
}

fn harmonics_config() -> audivane_protocol::HarmonicsConfig {
    harmonics_system("tape_mastering")
        .expect("tape_mastering stock system")
        .to_config()
}

fn cases() -> Vec<Case> {
    let mut out = Vec::new();

    // 1. EQ: linked bands, per-channel overrides, a tilt section and tone.
    let mut eq = base_config();
    eq.eq = Some(eq_profile("chain-golden-eq", 0.0));
    out.push(Case {
        name: "eq",
        rate: 44_100,
        kind: CaseKind::Single {
            config: eq,
            irs: None,
        },
    });

    // 2. Crossfeed: BS2B custom, width and mono bass, plus a lane EQ so the
    // tail splits onto workers.
    let mut crossfeed = base_config();
    crossfeed.crossfeed = Some(crossfeed_config());
    crossfeed.eq = Some(lane_eq());
    out.push(Case {
        name: "crossfeed",
        rate: 44_100,
        kind: CaseKind::Single {
            config: crossfeed,
            irs: None,
        },
    });

    // 3. Convolution: different IR per channel and gain.
    let mut convolution = base_config();
    convolution.convolution = vec![convolution_config("stereo-ir", -1.5)];
    out.push(Case {
        name: "convolution",
        rate: 44_100,
        kind: CaseKind::Single {
            config: convolution,
            irs: Some(ConvIrs::from(irs(2, 2_048, 11))),
        },
    });

    // 4-7. Upsampler: 2x and 4x at 44.1 and 48 kHz.
    for (name, ratio, rate) in [
        ("upsampler_2x_44100", 2, 44_100),
        ("upsampler_2x_48000", 2, 48_000),
        ("upsampler_4x_44100", 4, 44_100),
        ("upsampler_4x_48000", 4, 48_000),
    ] {
        let mut config = base_config();
        config.upsampler = upsampler_config(ratio);
        out.push(Case {
            name,
            rate,
            kind: CaseKind::Single { config, irs: None },
        });
    }

    // 8. Limiter: the output limiter, with a lane EQ so the tail splits.
    let mut limiter = base_config();
    limiter.limiter = limiter_config(LimiterMode::Limit);
    limiter.eq = Some(lane_eq());
    out.push(Case {
        name: "limiter",
        rate: 48_000,
        kind: CaseKind::Single {
            config: limiter,
            irs: None,
        },
    });

    // 9. Dither: 16-bit shaped dither with the explicit seed, with a lane EQ
    // so the tail splits.
    let mut dither = ChainConfig {
        output: unit_output(16, DitherKind::Shaped),
        ..ChainConfig::neutral()
    };
    dither.limiter = limiter_config(LimiterMode::Off);
    dither.eq = Some(lane_eq());
    out.push(Case {
        name: "dither",
        rate: 44_100,
        kind: CaseKind::Single {
            config: dither,
            irs: None,
        },
    });

    // 10. One stock Harmonics system.
    let mut harmonics = base_config();
    harmonics.harmonics = Some(harmonics_config());
    out.push(Case {
        name: "harmonics",
        rate: 44_100,
        kind: CaseKind::Single {
            config: harmonics,
            irs: None,
        },
    });

    // 11. A/B: both sides, different EQ, convolution on B only, fixed offset.
    let mut ab_a = base_config();
    ab_a.eq = Some(eq_profile("chain-golden-ab-a", 0.0));
    ab_a.limiter = limiter_config(LimiterMode::Limit);
    let mut ab_b = base_config();
    ab_b.eq = Some(eq_profile("chain-golden-ab-b", 2.5));
    ab_b.convolution = vec![convolution_config("ab-b-ir", -2.0)];
    ab_b.limiter = limiter_config(LimiterMode::Limit);
    out.push(Case {
        name: "ab",
        rate: 44_100,
        kind: CaseKind::Ab(Box::new(AbCase {
            a: ab_a,
            b: ab_b,
            irs_a: None,
            irs_b: Some(ConvIrs::from(irs(2, 1_024, 17))),
            level: AbLevel::fixed(1.5),
        })),
    });

    // 12. Full chain: all stages together at 48 kHz, 2x upsample and shaped
    // 24-bit dither, limiter with auto headroom, one Harmonics system.
    let mut full = base_config();
    full.eq = Some(eq_profile("chain-golden-full", 0.5));
    full.crossfeed = Some(crossfeed_config());
    full.convolution = vec![convolution_config("full-ir", -1.0)];
    full.upsampler = upsampler_config(2);
    full.limiter = limiter_config(LimiterMode::AutoHeadroom);
    full.harmonics = Some(harmonics_config());
    full.output = unit_output(24, DitherKind::Shaped);
    out.push(Case {
        name: "full",
        rate: 48_000,
        kind: CaseKind::Single {
            config: full,
            irs: Some(ConvIrs::from(irs(2, 1_536, 23))),
        },
    });

    out
}

fn fixture_path() -> Option<PathBuf> {
    std::env::var_os("AUDIVANE_GOLDEN_FIXTURE").map(PathBuf::from)
}

fn rendered() -> Vec<Entry> {
    let cases = cases();
    let threads = std::env::var("AUDIVANE_CPUS")
        .ok()
        .and_then(|n| n.parse::<usize>().ok())
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(4, |n| n.get()))
        .clamp(1, cases.len());
    let next = AtomicUsize::new(0);
    let results = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(case) = cases.get(i) else {
                        break;
                    };
                    let mut entries = Vec::new();
                    for variant in [Variant::Inline, Variant::Workers] {
                        let workers = variant == Variant::Workers;
                        match &case.kind {
                            CaseKind::Single { config, irs } => {
                                let (sha256, attached) =
                                    render_chain(config, irs.as_ref(), case.rate, workers);
                                entries.push(Entry {
                                    config: case.name,
                                    variant,
                                    side: None,
                                    rate: case.rate,
                                    sha256,
                                    attached: workers.then_some(attached),
                                });
                            }
                            CaseKind::Ab(ab) => {
                                for (side, label) in [(Side::A, "a"), (Side::B, "b")] {
                                    let (sha256, attached) = render_ab(
                                        &ab.a,
                                        &ab.b,
                                        ab.irs_a.as_ref(),
                                        ab.irs_b.as_ref(),
                                        ab.level,
                                        case.rate,
                                        workers,
                                        side,
                                    );
                                    entries.push(Entry {
                                        config: case.name,
                                        variant,
                                        side: Some(label),
                                        rate: case.rate,
                                        sha256,
                                        attached: workers.then_some(attached),
                                    });
                                }
                            }
                        }
                    }
                    results.lock().unwrap().extend(entries);
                }
            });
        }
    });
    let mut entries = results.into_inner().unwrap();
    entries.sort_by(|a, b| {
        (a.config, a.variant, a.side, a.rate).cmp(&(b.config, b.variant, b.side, b.rate))
    });
    entries
}

fn json_entry(entry: &Entry) -> serde_json::Value {
    let mut value = serde_json::json!({
        "config": entry.config,
        "variant": entry.variant.id(),
        "rate": entry.rate,
        "sha256": entry.sha256,
    });
    if let Some(side) = entry.side {
        value["side"] = serde_json::Value::String(side.into());
    }
    if let Some(attached) = entry.attached {
        value["workers_attached"] = serde_json::Value::Bool(attached);
    }
    value
}

static RENDERED: OnceLock<Vec<Entry>> = OnceLock::new();

fn golden_test() {
    let Some(path) = fixture_path() else {
        eprintln!("AUDIVANE_GOLDEN_FIXTURE unset; skipping the full-chain golden comparison");
        return;
    };
    let entries = RENDERED.get_or_init(rendered);
    if std::env::var("AUDIVANE_BLESS_GOLDEN").is_ok_and(|v| v == "1") {
        let json = serde_json::json!({
            "format": 1,
            "note": "Generated by AUDIVANE_BLESS_GOLDEN=1 from \
                     crates/dsp-core/tests/chain/chain_golden.rs. \
                     SHA-256 of little-endian f64 output bytes \
                     (interleaved i32 / 2^31).",
            "entries": entries.iter().map(json_entry).collect::<Vec<_>>(),
        });
        std::fs::write(&path, serde_json::to_string_pretty(&json).unwrap() + "\n").unwrap();
        eprintln!("wrote {} entries to {}", entries.len(), path.display());
        return;
    }

    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!(
            "cannot read {}: {e}; regenerate it with AUDIVANE_BLESS_GOLDEN=1",
            path.display()
        )
    });
    let fixture: serde_json::Value = serde_json::from_str(&text).unwrap();
    let mut expected: BTreeMap<(&str, &str, &str, u32), &serde_json::Value> = BTreeMap::new();
    for entry in fixture["entries"].as_array().expect("entries array") {
        let key = (
            entry["config"].as_str().expect("config"),
            entry["variant"].as_str().expect("variant"),
            entry["side"].as_str().unwrap_or(""),
            entry["rate"].as_u64().expect("rate") as u32,
        );
        assert!(
            expected.insert(key, entry).is_none(),
            "duplicate fixture entry {key:?}"
        );
    }
    let mut seen = BTreeMap::new();
    for entry in entries {
        let key = (
            entry.config,
            entry.variant.id(),
            entry.side.unwrap_or(""),
            entry.rate,
        );
        let want = expected.get(&key).unwrap_or_else(|| {
            panic!(
                "no fixture entry for {} {} side {:?} at {} Hz; regenerate with \
                 AUDIVANE_BLESS_GOLDEN=1",
                entry.config,
                entry.variant.id(),
                entry.side,
                entry.rate
            )
        });
        let want_hash = want["sha256"].as_str().expect("sha256");
        assert_eq!(
            entry.sha256,
            want_hash,
            "{} {} side {:?} at {} Hz: fixture sha256 {want_hash}, render sha256 {}",
            entry.config,
            entry.variant.id(),
            entry.side,
            entry.rate,
            entry.sha256
        );
        if let Some(attached) = entry.attached {
            assert_eq!(
                Some(attached),
                want["workers_attached"].as_bool(),
                "{} {} side {:?} at {} Hz: worker attachment changed",
                entry.config,
                entry.variant.id(),
                entry.side,
                entry.rate
            );
        }
        seen.insert(key, ());
    }
    for (config, variant, side, rate) in expected.keys() {
        assert!(
            seen.contains_key(&(*config, *variant, *side, *rate)),
            "stale fixture entry {config} {variant} side {side:?} at {rate} Hz; regenerate \
             with AUDIVANE_BLESS_GOLDEN=1"
        );
    }
}

#[test]
fn full_chain_renders_the_golden_output() {
    golden_test();
}
