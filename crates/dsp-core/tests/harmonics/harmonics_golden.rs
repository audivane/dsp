//! Native golden output for the stock Harmonics systems: the isolated stage
//! and the full chain on channel workers, rendered from one deterministic
//! signal at 44.1 and 48 kHz.
//!
//! The point is to prove that a later change (wasm32 target gating in
//! `dsp-core`) leaves native Harmonics output bit for bit unchanged. The
//! fixture holds only SHA-256 digests of the rendered f64 output bytes (little
//! endian), one per system, rate and variant.
//!
//! The digests depend on the CPU (runtime AVX2/FMA dispatch), the compiler and
//! the flags, so the fixture is not checked in. Point `AUDIVANE_GOLDEN_FIXTURE`
//! at a file: bless it at the base revision, then compare at the change on the
//! same machine and toolchain. Without the variable the test does nothing.
//!
//! The isolated stage is built the way `chain/pipeline/build.rs` builds it in
//! playback: `Harmonics::try_new` from the stock config, then
//! `set_source_clip(true)`. Its load is the wiring's own terminal load and the
//! volume its `volume_db` (the default, 0 dB, when unset). The second variant
//! runs the same config through a full [`Chain`] with channel workers attached,
//! because an isolated `Harmonics` stage has no public way to attach workers.
//! The chain's last stage is its quantizer: with 32-bit output and dither off
//! it is exact up to the f64 value of each i32 sample, which is what that
//! variant hashes.
//!
//! Write the fixture with `AUDIVANE_BLESS_GOLDEN=1`; a mismatch otherwise
//! names the variant, system id, rate and both digests. `AUDIVANE_CPUS` bounds
//! the renders that run side by side.

use audivane_dsp_core::Stage;
use audivane_dsp_core::chain::workers::LanePool;
use audivane_dsp_core::chain::{Chain, ChainSpec};
use audivane_dsp_core::harmonics::Harmonics;
use audivane_protocol::{ChainConfig, DitherKind, HarmonicsConfig, harmonics_systems};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::f64::consts::TAU;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

/// Frames per block. The final block is partial (0.5 s is never a whole
/// number of 1024-frame blocks at either rate).
const BLOCK: usize = 1024;
/// Render length, seconds.
const SECONDS: f64 = 0.5;
const RATES: [u32; 2] = [44_100, 48_000];

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Variant {
    Isolated,
    Workers,
}

impl Variant {
    fn id(self) -> &'static str {
        match self {
            Self::Isolated => "isolated",
            Self::Workers => "workers",
        }
    }
}

struct Entry {
    variant: Variant,
    system: String,
    rate: u32,
    sha256: String,
    /// Whether the chain variant actually split onto workers.
    attached: Option<bool>,
}

/// One deterministic, music-like stereo signal: three tones, a seeded noise
/// burst at 0.16-0.26 s, and one loud passage at 0.34-0.42 s peaking just
/// under 0 dBFS.
fn signal(rate: u32) -> [Vec<f64>; 2] {
    let rate_f = f64::from(rate);
    let n = (rate_f * SECONDS).round() as usize;
    let mut left = Vec::with_capacity(n);
    let mut right = Vec::with_capacity(n);
    let mut seed_left = 0x5eed_1234_u64;
    let mut seed_right = 0x0bad_c0de_u64;
    let edge = 0.005; // crossfade, seconds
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
        // The loud passage: a 220 Hz tone just under full scale, crossfaded
        // in and out over 5 ms.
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
        left.push(l);
        right.push(r);
    }
    [left, right]
}

/// SHA-256 of the interleaved f64 samples, little endian.
fn digest(iter: impl Iterator<Item = f64>) -> String {
    let mut hash = Sha256::new();
    for sample in iter {
        hash.update(sample.to_le_bytes());
    }
    hex(&hash.finalize())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The stage as playback builds it: the stock config, the Source point
/// clipping at the virtual DAC, its own load and volume.
fn isolated(config: &HarmonicsConfig, rate: u32) -> String {
    let [mut left, mut right] = signal(rate);
    let mut stage = Harmonics::try_new(config, f64::from(rate), 2)
        .unwrap_or_else(|e| panic!("isolated stage at {rate} Hz: {e}"));
    stage.set_source_clip(true);
    for (l, r) in left.chunks_mut(BLOCK).zip(right.chunks_mut(BLOCK)) {
        stage.process(&mut [l, r]);
    }
    digest(left.iter().zip(&right).flat_map(|(&l, &r)| [l, r]))
}

/// The same config in a full chain with channel workers attached.
fn workers(config: &HarmonicsConfig, rate: u32) -> (String, bool) {
    let [left, right] = signal(rate);
    let frames = left.len();
    let mut chain_config = ChainConfig::neutral();
    chain_config.harmonics = Some(config.clone());
    chain_config.output.bits = 32;
    chain_config.output.dither = DitherKind::None;
    let mut chain = Chain::try_new(ChainSpec {
        config: chain_config,
        sample_rate: rate,
        channels: 2,
        max_block: BLOCK,
        irs: None,
    })
    .unwrap_or_else(|e| panic!("chain at {rate} Hz: {e}"));

    let pool = LanePool::spawn(1, |_| ()).unwrap();
    assert!(pool.wait_started(Duration::from_secs(10)), "workers start");
    pool.set_min_wait(Duration::from_secs(60));
    #[cfg(feature = "test-worker-sync")]
    pool.synchronize_test_workers();
    let attached = chain.attach_workers(&pool);

    let mut hash = Sha256::new();
    for start in (0..frames).step_by(BLOCK) {
        let end = (start + BLOCK).min(frames);
        let mut input = Vec::with_capacity((end - start) * 2);
        for i in start..end {
            input.push(left[i] as f32);
            input.push(right[i] as f32);
        }
        let mut out = vec![0i32; (end - start) * 2];
        chain.process_f32(&input, &mut out);
        for sample in out {
            hash.update((f64::from(sample) / 2f64.powi(31)).to_le_bytes());
        }
    }
    (hex(&hash.finalize()), attached)
}

fn fixture_path() -> Option<PathBuf> {
    std::env::var_os("AUDIVANE_GOLDEN_FIXTURE").map(PathBuf::from)
}

/// Every entry, rendered in parallel across systems (`AUDIVANE_CPUS` bounds
/// the threads, at most one per system).
fn rendered() -> Vec<Entry> {
    let systems = harmonics_systems();
    let threads = std::env::var("AUDIVANE_CPUS")
        .ok()
        .and_then(|n| n.parse::<usize>().ok())
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(4, |n| n.get()))
        .clamp(1, systems.len());
    let next = AtomicUsize::new(0);
    let results = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(system) = systems.get(i) else {
                        break;
                    };
                    let mut entries = Vec::with_capacity(RATES.len() * 2);
                    for rate in RATES {
                        entries.push(Entry {
                            variant: Variant::Isolated,
                            system: system.id.clone(),
                            rate,
                            sha256: isolated(&system.config, rate),
                            attached: None,
                        });
                        let (sha256, attached) = workers(&system.config, rate);
                        entries.push(Entry {
                            variant: Variant::Workers,
                            system: system.id.clone(),
                            rate,
                            sha256,
                            attached: Some(attached),
                        });
                    }
                    results.lock().unwrap().extend(entries);
                }
            });
        }
    });
    let mut entries = results.into_inner().unwrap();
    entries.sort_by(|a, b| (a.variant, &a.system, a.rate).cmp(&(b.variant, &b.system, b.rate)));
    entries
}

fn json_entry(entry: &Entry) -> serde_json::Value {
    let mut value = serde_json::json!({
        "variant": entry.variant.id(),
        "system": entry.system,
        "rate": entry.rate,
        "sha256": entry.sha256,
    });
    if let Some(attached) = entry.attached {
        value["workers_attached"] = serde_json::Value::Bool(attached);
    }
    value
}

static RENDERED: OnceLock<Vec<Entry>> = OnceLock::new();

fn golden_test() {
    let Some(path) = fixture_path() else {
        eprintln!("AUDIVANE_GOLDEN_FIXTURE unset; skipping the Harmonics golden comparison");
        return;
    };
    let entries = RENDERED.get_or_init(rendered);
    if std::env::var("AUDIVANE_BLESS_GOLDEN").is_ok_and(|v| v == "1") {
        let json = serde_json::json!({
            "format": 1,
            "note": "Generated by AUDIVANE_BLESS_GOLDEN=1 from \
                     crates/dsp-core/tests/harmonics/harmonics_golden.rs. \
                     SHA-256 of little-endian f64 output bytes.",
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
    let mut expected: BTreeMap<(&str, &str, u32), &serde_json::Value> = BTreeMap::new();
    for entry in fixture["entries"].as_array().expect("entries array") {
        let key = (
            entry["variant"].as_str().expect("variant"),
            entry["system"].as_str().expect("system"),
            entry["rate"].as_u64().expect("rate") as u32,
        );
        assert!(
            expected.insert(key, entry).is_none(),
            "duplicate fixture entry {key:?}"
        );
    }
    let mut seen = BTreeMap::new();
    for entry in entries {
        let key = (entry.variant.id(), entry.system.as_str(), entry.rate);
        let want = expected.get(&key).unwrap_or_else(|| {
            panic!(
                "no fixture entry for {} {} at {} Hz; regenerate with \
                 AUDIVANE_BLESS_GOLDEN=1",
                entry.variant.id(),
                entry.system,
                entry.rate
            )
        });
        let want_hash = want["sha256"].as_str().expect("sha256");
        assert_eq!(
            entry.sha256,
            want_hash,
            "{} {} at {} Hz: fixture sha256 {want_hash}, render sha256 {}",
            entry.variant.id(),
            entry.system,
            entry.rate,
            entry.sha256
        );
        if let Some(attached) = entry.attached {
            assert_eq!(
                Some(attached),
                want["workers_attached"].as_bool(),
                "{} {} at {} Hz: worker attachment changed",
                entry.variant.id(),
                entry.system,
                entry.rate
            );
        }
        seen.insert(key, ());
    }
    for (variant, system, rate) in expected.keys() {
        assert!(
            seen.contains_key(&(*variant, *system, *rate)),
            "stale fixture entry {variant} {system} at {rate} Hz; regenerate with \
             AUDIVANE_BLESS_GOLDEN=1"
        );
    }
}

#[test]
fn stock_systems_render_the_golden_output() {
    golden_test();
}
