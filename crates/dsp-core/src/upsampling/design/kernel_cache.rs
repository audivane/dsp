//! A small cache of designed kernels, so the response measurement and the
//! playback build of one design (the UI shows a filter, then it is applied,
//! or the active filter's response is asked for) design a long kernel once.
//!
//! Only the kernel builders are cached, each keyed by its tag and the
//! `Debug` form of every input it takes (the design, the evaluated recipe,
//! the grid or ratio). A builder is a pure function of those inputs, and
//! `Debug` prints each `f64` in full (shortest round-trip form), so a
//! changed design, length, cutoff, window or rate gives a different key and
//! can never hit a stale entry. Everything around a builder (feasibility,
//! the budgets for the context's channels and pipelines, the workspace
//! check, the safety gate) still runs on every build. Refusals are not
//! cached.
//!
//! Bounded: at most [`ENTRIES`] kernels and [`BYTES`] of taps, least
//! recently used first out. Kernels under [`MIN_TAPS`] are cheap to design
//! and not kept.

use std::sync::{Arc, Mutex, Weak};

use super::{DesignError, Kernel};

/// Most kernels kept.
pub const ENTRIES: usize = 4;
/// Most tap bytes kept (four 8M-tap kernels).
pub const BYTES: usize = 256 << 20;
/// Kernels shorter than this are designed again rather than kept (a
/// 9k-tap minimum phase already takes about 0.1 s to design).
pub const MIN_TAPS: usize = 1 << 10;

/// A cached kernel and, for a builder that also settles its recipe (a
/// `band` length grown until its promise holds), that recipe's length.
#[derive(Clone)]
pub(crate) struct Entry {
    pub kernel: Kernel,
    pub len: Option<usize>,
}

impl Entry {
    fn bytes(&self) -> usize {
        self.kernel.taps.len() * std::mem::size_of::<f64>()
    }
}

/// Most recently used last.
fn cache() -> &'static Mutex<Vec<(String, Arc<Entry>)>> {
    static CACHE: Mutex<Vec<(String, Arc<Entry>)>> = Mutex::new(Vec::new());
    &CACHE
}

type Pending = (String, Weak<Mutex<()>>);

/// A response request can arrive while playback is still designing the
/// same filter. Wait before looking in the cache so we see the published
/// result. Never hold the registry lock while waiting or building. If all
/// slots are busy, another distinct design can still build independently.
pub(super) struct Builds(Mutex<Vec<Pending>>);

impl Builds {
    pub(super) const fn new() -> Self {
        Self(Mutex::new(Vec::new()))
    }

    pub(super) fn gate(&self, key: &str) -> Arc<Mutex<()>> {
        let mut builds = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, gate)) = builds.iter().find(|(k, _)| k == key)
            && let Some(active) = gate.upgrade()
        {
            return active;
        }
        builds.retain(|(_, gate)| gate.strong_count() > 0);
        let gate = Arc::new(Mutex::new(()));
        if builds.len() < ENTRIES {
            builds.push((key.to_owned(), Arc::downgrade(&gate)));
        }
        gate
    }
}

/// The entry under `key`, or `build`'s result, kept when it succeeds and is
/// long enough. `key` is only formatted once per call.
pub(crate) fn get_or_build(
    key: String,
    build: impl FnOnce() -> Result<Entry, DesignError>,
) -> Result<Entry, DesignError> {
    static BUILDS: Builds = Builds::new();
    let gate = BUILDS.gate(&key);
    let _guard = gate.lock().unwrap_or_else(|e| e.into_inner());
    if let Ok(mut c) = cache().lock()
        && let Some(i) = c.iter().position(|(k, _)| *k == key)
    {
        let hit = c.remove(i);
        let entry = Entry::clone(&hit.1);
        c.push(hit);
        return Ok(entry);
    }
    let entry = build()?;
    if entry.kernel.taps.len() >= MIN_TAPS && entry.bytes() <= BYTES {
        let kept = Arc::new(entry.clone());
        if let Ok(mut c) = cache().lock() {
            c.retain(|(k, _)| *k != key);
            c.push((key, kept));
            let mut total: usize = c.iter().map(|(_, e)| e.bytes()).sum();
            while c.len() > ENTRIES || total > BYTES {
                total -= c.remove(0).1.bytes();
            }
        }
    }
    Ok(entry)
}

/// [`get_or_build`] for a builder that returns only the kernel.
pub(crate) fn kernel(
    key: String,
    build: impl FnOnce() -> Result<Kernel, DesignError>,
) -> Result<Kernel, DesignError> {
    get_or_build(key, || build().map(|kernel| Entry { kernel, len: None })).map(|e| e.kernel)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn k(n: usize, v: f64) -> Kernel {
        Kernel {
            taps: vec![v; n],
            delay: n / 2,
            delay_exact: (n / 2) as f64,
        }
    }

    #[test]
    fn only_overlapping_builds_of_the_same_design_wait() {
        let builds = Builds::new();
        let playback = builds.gate("a");
        let guard = playback.lock().unwrap();
        assert!(builds.gate("a").try_lock().is_err());
        assert!(builds.gate("b").try_lock().is_ok());
        drop(guard);
        assert!(builds.gate("a").try_lock().is_ok());
    }

    #[test]
    fn hits_by_key_and_evicts_the_least_recent() {
        // Keys unique to this test: other tests may share the cache.
        let key = |i: usize| format!("kernel_cache test {i}");
        let mut built = 0;
        for i in 0..ENTRIES {
            kernel(key(i), || {
                built += 1;
                Ok(k(MIN_TAPS, i as f64))
            })
            .unwrap();
        }
        assert_eq!(built, ENTRIES);
        // A hit returns the same kernel without building.
        let again = kernel(key(0), || panic!("rebuilt")).unwrap();
        assert_eq!(again, k(MIN_TAPS, 0.0));
        // One more pushes out the least recently used (1, since 0 was hit).
        kernel(key(ENTRIES), || Ok(k(MIN_TAPS, 9.0))).unwrap();
        let mut rebuilt = false;
        kernel(key(1), || {
            rebuilt = true;
            Ok(k(MIN_TAPS, 1.0))
        })
        .unwrap();
        assert!(rebuilt);
        // Refusals and short kernels are not kept.
        let e = kernel(key(100), || Err(DesignError::Failed("no".into())));
        assert!(e.is_err());
        let mut short = 0;
        for _ in 0..2 {
            kernel(key(101), || {
                short += 1;
                Ok(k(16, 0.0))
            })
            .unwrap();
        }
        assert_eq!(short, 2);
    }
}
