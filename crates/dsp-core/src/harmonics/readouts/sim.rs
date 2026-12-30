//! Fast simulated readouts of the harmonics stage: separable tones, a
//! process-wide cache and a few worker threads. Off the audio thread.
//!
//! # Separable tones
//!
//! Within a single layer, the bank and the layer's slow paths can be
//! evaluated separately. The readout takes the bank's closed form at the
//! output rate and adds the coherent DFT of each slow path ([`SimUnit`]):
//! tape, sag/bias, or crossover. A chain of layers is simulated whole.
//! A load core with crossover also runs whole for its tones, so folds
//! from both paths are measured together at the output rate.
//!
//! The A/B level change ([`crate::harmonics::Harmonics::loudness_change_db`])
//! separates the same way: the reference through the stage without its slow
//! units, plus `s ×` each unit's path on the reference (exact up to the
//! order of the additions).
//!
//! # Cache
//!
//! A unit's tones and level-change path depend only on its own layers' parameters,
//! the stage's `dc_block`, the drive follow that moves them, the simulation
//! rate and the tone, so they are cached process-wide by those
//! ([`unit_key`] plus the rate bits). Each slow layer's built core
//! (its calibration and probes, ~80 ms for a tape layer) is cached the same
//! way ([`cached_core`]). A tape layer's `amount` is not a pure gain on its
//! path (the `|x_c + p| <= Q` clamp does not scale with it), so it is part of
//! the key like every other parameter. Memory is bounded: at most
//! [`TONE_UNITS`] units' tones, with row and size limits (about 15 MiB
//! for the cached rows and their folded bins),
//! [`LEVEL_UNITS`] level-change paths (4.5 s at
//! 48 kHz, 1.7 MB each: 10.4 MB) and [`CORE_ENTRIES`] built cores (under
//! 1 KB each); the least recently used entry goes first.
//!
//! # Threads
//!
//! A readout uses at most [`max_threads`] scoped threads, its caller's
//! included (playback keeps its cores; the daemon runs one readout at a
//! time, latest wins): first for the slow layers' cores at the readout's
//! three rates, then one measures the aliasing and one runs the level
//! change (its paths one after the other) while the others simulate the
//! tones.

use crate::harmonics::HarmonicsAnalysisConfig;
use crate::harmonics::layer::SlowCore;
use crate::harmonics::layer::dispatch::LayerGroup;
use crate::harmonics::{
    READOUT_FREQS_HZ, READOUT_LEVELS_DBFS, READOUT_SWEEP_FREQS_HZ, SWEEP_STEPS, SimTone,
};
use audivane_protocol::HarmonicsLayer;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

/// Most worker threads a readout uses: half the machine's cores, at least
/// 4 (a tape layer's oversampled tones cost 4 to 16 times a plain step).
pub(crate) fn max_threads() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        std::thread::available_parallelism()
            .map_or(1, |n| n.get() / 2)
            .max(4)
    })
}
/// Units whose tones the cache keeps.
pub(crate) const TONE_UNITS: usize = 32;
/// Room for two complete sets of fixed tones, level and frequency sweeps.
const TONE_ROWS: usize = 2
    * (READOUT_FREQS_HZ.len() * READOUT_LEVELS_DBFS.len()
        + (*SWEEP_STEPS.end() - *SWEEP_STEPS.start() + 1) as usize
        + READOUT_SWEEP_FREQS_HZ.len());
const TONE_ROW_BYTES: usize = (15 * 1024 * 1024) / (TONE_UNITS * TONE_ROWS);
/// Units whose level-change path the cache keeps.
pub(crate) const LEVEL_UNITS: usize = 6;
/// Built slow-layer cores the cache keeps.
pub(crate) const CORE_ENTRIES: usize = 32;

/// A slow part of the stage a readout simulates on its own: one tape layer,
/// or the sag/bias supply (single channel, at rest).
#[derive(Clone, Debug)]
pub(crate) struct SimUnit {
    /// Its layers' indices in the config.
    pub(crate) indices: Vec<usize>,
    pub(crate) group: LayerGroup,
}

impl SimUnit {
    /// Its cache key: [`unit_key`] and its kind (a layer's crossover runs
    /// as a unit of its own beside its sag/bias or load core).
    pub(crate) fn key(&self, config: &HarmonicsAnalysisConfig) -> String {
        let kind = match &self.group {
            LayerGroup::Clip(_) => " clip",
            _ => "",
        };
        format!("{}{kind}", unit_key(config, &self.indices))
    }
}

/// The cache key of the unit made of `config.layers[i]` for `indices`: the
/// layers' parameters (without their preset label, which changes nothing)
/// and the stage's `dc_block`.
pub(crate) fn unit_key(config: &HarmonicsAnalysisConfig, indices: &[usize]) -> String {
    let layers: Vec<HarmonicsLayer> = indices
        .iter()
        .filter_map(|&i| config.layers.get(i))
        .map(unlabeled)
        .collect();
    // The drive follow moves the layers: its reference and the volume the
    // stage is built at, its pinned top and which layers it moves (the
    // volume position).
    let follow = crate::harmonics::follow::cache_key(config);
    if crate::harmonics::layer::load::any_applies(config, indices) {
        // A load-following layer's emphasis comes from the output stage.
        return format!(
            "{layers:?} dc_block={} output={} {follow}",
            config.dc_block,
            crate::harmonics::output_stage::config_key(config)
        );
    }
    format!("{layers:?} dc_block={} {follow}", config.dc_block)
}

/// `layer` without its preset label.
pub(crate) fn unlabeled(layer: &HarmonicsLayer) -> HarmonicsLayer {
    let mut l = layer.clone();
    match &mut l {
        HarmonicsLayer::Chebyshev(c) => c.preset = None,
        HarmonicsLayer::Flux(f) => f.preset = None,
        HarmonicsLayer::Hysteresis(h) => h.preset = None,
        HarmonicsLayer::RectifiedSet(_) => {}
    }
    l
}

/// One simulated tone: its frequency, peak and plan lengths (bits).
pub(crate) type ToneKey = [u64; 4];

pub(crate) fn tone_key(freq: f64, amp: f64, settle_s: f64, measure_s: f64) -> ToneKey {
    [
        freq.to_bits(),
        amp.to_bits(),
        settle_s.to_bits(),
        measure_s.to_bits(),
    ]
}

/// A unit at a simulation rate.
type UnitKey = (String, u64);

/// A small least-recently-used map (linear scans: a few dozen entries).
#[derive(Debug)]
pub(crate) struct Lru<K, V> {
    cap: usize,
    clock: u64,
    entries: Vec<(K, V, u64)>,
}

impl<K: PartialEq, V> Lru<K, V> {
    pub(crate) const fn new(cap: usize) -> Self {
        Self {
            cap,
            clock: 0,
            entries: Vec::new(),
        }
    }

    /// The entry for `key`, marked as just used.
    pub(crate) fn get_mut(&mut self, key: &K) -> Option<&mut V> {
        self.clock += 1;
        let clock = self.clock;
        self.entries.iter_mut().find(|e| e.0 == *key).map(|e| {
            e.2 = clock;
            &mut e.1
        })
    }

    /// The entry for `key`, inserted with `make` (evicting the least
    /// recently used at capacity) when absent.
    pub(crate) fn get_or_insert_with(&mut self, key: K, make: impl FnOnce() -> V) -> &mut V {
        self.clock += 1;
        let clock = self.clock;
        let at = match self.entries.iter().position(|e| e.0 == key) {
            Some(i) => i,
            None => {
                if self.entries.len() >= self.cap
                    && let Some(lru) = (0..self.entries.len()).min_by_key(|&i| self.entries[i].2)
                {
                    self.entries.swap_remove(lru);
                }
                self.entries.push((key, make(), clock));
                self.entries.len() - 1
            }
        };
        let e = &mut self.entries[at];
        e.2 = clock;
        &mut e.1
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
    }
}

/// Simulated readout results by unit: tones and level-change paths.
#[derive(Debug)]
pub(crate) struct ReadoutCache {
    tones: Mutex<Lru<UnitKey, Lru<ToneKey, SimTone>>>,
    levels: Mutex<Lru<UnitKey, Arc<Vec<f64>>>>,
    /// Tones and paths found / simulated (for tests).
    hits: AtomicUsize,
    misses: AtomicUsize,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl ReadoutCache {
    pub(crate) const fn new() -> Self {
        Self {
            tones: Mutex::new(Lru::new(TONE_UNITS)),
            levels: Mutex::new(Lru::new(LEVEL_UNITS)),
            hits: AtomicUsize::new(0),
            misses: AtomicUsize::new(0),
        }
    }

    pub(crate) fn clear(&self) {
        lock(&self.tones).clear();
        lock(&self.levels).clear();
    }

    /// `requests[i] = (unit, tone)`: each unit's tone (its path alone, no
    /// output scale) from the cache, the missing ones simulated with
    /// `simulate` on the worker threads and cached. `keys[u]` is unit `u`'s
    /// key at `rate`.
    pub(crate) fn tones(
        &self,
        keys: &[String],
        rate: f64,
        threads: usize,
        requests: &[(usize, ToneKey)],
        simulate: impl Fn(usize, ToneKey) -> SimTone + Sync,
    ) -> Vec<SimTone> {
        let rate_bits = rate.to_bits();
        let unit = |u: usize| (keys[u].clone(), rate_bits);
        let mut out: Vec<Option<SimTone>> = vec![None; requests.len()];
        let mut missing: Vec<(usize, ToneKey)> = Vec::new();
        {
            let mut cache = lock(&self.tones);
            for (slot, &(u, tone)) in out.iter_mut().zip(requests) {
                *slot = cache
                    .get_mut(&unit(u))
                    .and_then(|m| m.get_mut(&tone).cloned());
                if slot.is_none() && !missing.contains(&(u, tone)) {
                    missing.push((u, tone));
                }
            }
        }
        let found = out.iter().filter(|s| s.is_some()).count();
        self.hits.fetch_add(found, Ordering::Relaxed);
        self.misses.fetch_add(missing.len(), Ordering::Relaxed);
        let simulated = par_map(&missing, threads, |&(u, tone)| simulate(u, tone));
        let mut cache = lock(&self.tones);
        for (&(u, tone), h) in missing.iter().zip(&simulated) {
            let bytes = size_of::<(ToneKey, SimTone, u64)>()
                + h.extra.len() * size_of::<crate::harmonics::layer::load::ExtraAlias>();
            // Large results are still returned. Avoid retaining every bin
            // of a dense spectrum while the user moves the sweep.
            if bytes <= TONE_ROW_BYTES {
                cache
                    .get_or_insert_with(unit(u), || Lru::new(TONE_ROWS))
                    .get_or_insert_with(tone, || h.clone());
            }
        }
        out.into_iter()
            .zip(requests)
            .map(|(slot, req)| {
                slot.unwrap_or_else(|| {
                    let i = missing.iter().position(|m| m == req).expect("simulated");
                    simulated[i].clone()
                })
            })
            .collect()
    }

    /// Each unit's level-change path (`keys[u]` at `rate`), from the cache
    /// or simulated with `simulate` on the worker threads and cached.
    pub(crate) fn paths(
        &self,
        keys: &[String],
        rate: f64,
        threads: usize,
        simulate: impl Fn(usize) -> Vec<f64> + Sync,
    ) -> Vec<Arc<Vec<f64>>> {
        let rate_bits = rate.to_bits();
        let mut out: Vec<Option<Arc<Vec<f64>>>> = {
            let mut cache = lock(&self.levels);
            keys.iter()
                .map(|k| cache.get_mut(&(k.clone(), rate_bits)).cloned())
                .collect()
        };
        let missing: Vec<usize> = (0..keys.len()).filter(|&u| out[u].is_none()).collect();
        self.hits
            .fetch_add(keys.len() - missing.len(), Ordering::Relaxed);
        self.misses.fetch_add(missing.len(), Ordering::Relaxed);
        let simulated = par_map(&missing, threads, |&u| Arc::new(simulate(u)));
        let mut cache = lock(&self.levels);
        for (&u, p) in missing.iter().zip(simulated) {
            *cache.get_or_insert_with((keys[u].clone(), rate_bits), || p.clone()) = p.clone();
            out[u] = Some(p);
        }
        out.into_iter().map(|p| p.expect("simulated")).collect()
    }
}

/// The process-wide readout cache.
pub(crate) static READOUT_CACHE: ReadoutCache = ReadoutCache::new();

/// A built slow-layer core (what [`crate::harmonics::layer::build_layer_scaled`]
/// calibrates), by layer, rate and `dc_block`.
type CoreKey = (String, u64, bool);
static CORES: Mutex<Lru<CoreKey, SlowCore>> = Mutex::new(Lru::new(CORE_ENTRIES));

/// The layer's built core from the core cache, or built with `build` and
/// cached (errors are not cached). Building is deterministic, so a cached
/// core is the one `build` would make.
pub(crate) fn cached_core<E>(
    layer: &HarmonicsLayer,
    rate: f64,
    dc_block: bool,
    build: impl FnOnce() -> Result<SlowCore, E>,
) -> Result<SlowCore, E> {
    cached_scaled_core(layer, 1.0, rate, dc_block, build)
}

/// [`cached_core`] for a core built at `scale` times its drive (the drive
/// follow's top, [`crate::harmonics::follow`]; 1: as configured).
pub(crate) fn cached_scaled_core<E>(
    layer: &HarmonicsLayer,
    scale: f64,
    rate: f64,
    dc_block: bool,
    build: impl FnOnce() -> Result<SlowCore, E>,
) -> Result<SlowCore, E> {
    let key = (
        format!("{:?} scale={:?}", unlabeled(layer), scale),
        rate.to_bits(),
        dc_block,
    );
    if let Some(core) = lock(&CORES).get_mut(&key) {
        return Ok(core.clone());
    }
    let core = build()?;
    lock(&CORES).get_or_insert_with(key, || core.clone());
    Ok(core)
}

/// Empty every readout cache (the tones, paths, aliasing measurements,
/// spectra and built cores).
pub fn clear_readout_caches() {
    READOUT_CACHE.clear();
    crate::harmonics::readouts::alias::clear_cache();
    crate::harmonics::readouts::spectrum::clear_cache();
    crate::harmonics::output_stage::clear_cache();
    crate::harmonics::follow::build::clear_cache();
    crate::harmonics::layer::load::clear_cache();
    crate::harmonics::layer::flux::transformer::clear_cache();
    lock(&CORES).clear();
}

/// Entries in the core cache (for tests).
#[cfg(test)]
pub(crate) fn cached_cores() -> usize {
    lock(&CORES).len()
}

/// `f` over `items` on up to `threads` scoped threads, the caller's included
/// (at most the machine's cores; results in order).
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub(crate) fn par_map<T: Sync, R: Send>(
    items: &[T],
    threads: usize,
    f: impl Fn(&T) -> R + Sync,
) -> Vec<R> {
    let threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(threads)
        .min(items.len());
    if threads <= 1 {
        return items.iter().map(f).collect();
    }
    let next = AtomicUsize::new(0);
    let work = || {
        let mut done = Vec::new();
        loop {
            let i = next.fetch_add(1, Ordering::Relaxed);
            let Some(item) = items.get(i) else {
                return done;
            };
            done.push((i, f(item)));
        }
    };
    let mut out: Vec<Option<R>> = (0..items.len()).map(|_| None).collect();
    std::thread::scope(|s| {
        let handles: Vec<_> = (0..threads).map(|_| s.spawn(work)).collect();
        for h in handles {
            match h.join() {
                Ok(done) => {
                    for (i, r) in done {
                        out[i] = Some(r);
                    }
                }
                Err(panic) => std::panic::resume_unwind(panic),
            }
        }
    });
    out.into_iter()
        .map(|r| r.expect("every item is mapped"))
        .collect()
}

/// [`par_map`] in the browser build, which has no threads: `f` over `items`
/// on the caller's thread, in order (the threaded version's results).
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
pub(crate) fn par_map<T: Sync, R: Send>(
    items: &[T],
    _threads: usize,
    f: impl Fn(&T) -> R + Sync,
) -> Vec<R> {
    items.iter().map(f).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Complex64;

    #[test]
    fn a_unit_cache_caps_tones_and_skips_oversize_rows() {
        let cache = ReadoutCache::new();
        let keys = ["unit".into()];
        let tone = |i| [i as u64, 0, 0, 0];
        let requests: Vec<_> = (0..=TONE_ROWS).map(|i| (0, tone(i))).collect();
        let simulate = |_, _| SimTone {
            h: Default::default(),
            extra: Vec::new(),
        };
        cache.tones(&keys, 48_000.0, 1, &requests, simulate);
        let unit = (keys[0].clone(), 48_000.0_f64.to_bits());
        assert_eq!(lock(&cache.tones).get_mut(&unit).unwrap().len(), TONE_ROWS);
        cache.tones(&keys, 48_000.0, 1, &[(0, tone(TONE_ROWS))], |_, _| {
            panic!("the most recent tone must be cached")
        });
        assert!(
            lock(&cache.tones)
                .get_mut(&unit)
                .unwrap()
                .get_mut(&tone(0))
                .is_none()
        );
        let key = tone(TONE_ROWS + 1);
        let aliases = 1_000;
        let got = cache.tones(&keys, 48_000.0, 1, &[(0, key)], |_, _| SimTone {
            h: Default::default(),
            extra: vec![(69, 9_000.0, Complex64::new(0.1, 0.0)); aliases],
        });
        assert_eq!(got[0].extra.len(), aliases);
        assert!(
            lock(&cache.tones)
                .get_mut(&unit)
                .unwrap()
                .get_mut(&key)
                .is_none()
        );
    }
}
