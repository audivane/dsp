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
//!
//! Short immutable coefficient sets (a tunable cascade stage's sections or
//! taps and what its band scan measured, [`coefficients`]) have their own
//! cache of [`COEFFICIENT_ENTRIES`] sets and [`COEFFICIENT_BYTES`], keyed
//! the same way by the recipe, the factor, the resolved edges and the
//! arithmetic, behind the same in-flight gate: a preview and the apply
//! that follows design a stage once.
//!
//! Whole-design verdicts ([`verdict`], a tunable cascade checked from one
//! source rate) are kept with their refusals, [`VERDICT_ENTRIES`] of them:
//! the preflight that runs them on workers before an edit commits, the
//! config check, the rate masks, the admission and the build all read the
//! one verdict.

use std::sync::atomic::{AtomicUsize, Ordering};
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

/// Builders run (cache misses), for tests that a request reuses a design.
static DESIGNED: AtomicUsize = AtomicUsize::new(0);

/// How many kernels this process has designed through the cache.
#[doc(hidden)]
pub fn designed() -> usize {
    DESIGNED.load(Ordering::Relaxed)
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
pub(super) struct Builds(Mutex<Vec<Pending>>, usize);

impl Builds {
    pub(super) const fn new() -> Self {
        Self::with_capacity(ENTRIES)
    }

    /// Up to `slots` distinct builds tracked at once.
    pub(super) const fn with_capacity(slots: usize) -> Self {
        Self(Mutex::new(Vec::new()), slots)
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
        if builds.len() < self.1 {
            builds.push((key.to_owned(), Arc::downgrade(&gate)));
        }
        gate
    }
}

/// Most coefficient sets kept (a tunable cascade's stages): a six-stage
/// list whose pinned edges resolve differently at each of the ten source
/// rates takes sixty, so A/B with two of them, followers and previews fit.
pub const COEFFICIENT_ENTRIES: usize = 256;
/// Most coefficient bytes kept.
pub const COEFFICIENT_BYTES: usize = 8 << 20;

type Shared = Arc<dyn std::any::Any + Send + Sync>;

/// Most recently used last: key, value, bytes.
fn coefficient_cache() -> &'static Mutex<Vec<(String, Shared, usize)>> {
    static CACHE: Mutex<Vec<(String, Shared, usize)>> = Mutex::new(Vec::new());
    &CACHE
}

/// The coefficient set under `key`, or `build`'s result (with its size in
/// bytes), kept when it succeeds and fits. Refusals are not kept. A key
/// names one type: a hit of another type is designed again.
pub(crate) fn coefficients<T: Send + Sync + 'static>(
    key: String,
    build: impl FnOnce() -> Result<(T, usize), DesignError>,
) -> Result<Arc<T>, DesignError> {
    static BUILDS: Builds = Builds::new();
    let gate = BUILDS.gate(&key);
    let _guard = gate.lock().unwrap_or_else(|e| e.into_inner());
    if let Ok(mut c) = coefficient_cache().lock()
        && let Some(i) = c.iter().position(|(k, _, _)| *k == key)
    {
        let hit = c.remove(i);
        let value = hit.1.clone().downcast::<T>().ok();
        c.push(hit);
        if let Some(v) = value {
            return Ok(v);
        }
    }
    DESIGNED.fetch_add(1, Ordering::Relaxed);
    let (value, bytes) = build()?;
    let value = Arc::new(value);
    if bytes <= COEFFICIENT_BYTES
        && let Ok(mut c) = coefficient_cache().lock()
    {
        c.retain(|(k, _, _)| *k != key);
        c.push((key, value.clone() as Shared, bytes));
        let mut total: usize = c.iter().map(|e| e.2).sum();
        while c.len() > COEFFICIENT_ENTRIES || total > COEFFICIENT_BYTES {
            total -= c.remove(0).2;
        }
    }
    Ok(value)
}

/// Most verdicts kept ([`verdict`]): a list's verdict at each source rate
/// it can land at (ten at most) for A/B, followers and previews, with room
/// for the drafts an editing session tries.
pub const VERDICT_ENTRIES: usize = 256;

type Verdict = Result<Shared, DesignError>;

/// Most recently used last: key, verdict.
fn verdict_cache() -> &'static Mutex<Vec<(String, Verdict)>> {
    static CACHE: Mutex<Vec<(String, Verdict)>> = Mutex::new(Vec::new());
    &CACHE
}

/// The verdict under `key` if one is kept (refusals too), without building.
/// A hit counts as a use: it moves to the most recent end, so the lists a
/// preflight finds kept (the one playing) outlive the drafts after them.
pub(crate) fn kept_verdict<T: Send + Sync + 'static>(
    key: &str,
) -> Option<Result<Arc<T>, DesignError>> {
    let mut c = verdict_cache().lock().ok()?;
    let i = c.iter().position(|(k, _)| k == key)?;
    let hit = c.remove(i);
    c.push(hit);
    let (_, v) = c.last()?;
    match v {
        Ok(v) => v.clone().downcast::<T>().ok().map(Ok),
        Err(e) => Some(Err(e.clone())),
    }
}

/// The verdict under `key`, or `build`'s, kept either way (at most
/// [`VERDICT_ENTRIES`], least recently used first out), behind an
/// in-flight gate: a check that asks while a preflight designs the same
/// list waits for its verdict. For whole-design gates whose refusals are
/// as costly as their passes (a tunable cascade at one source rate), so a
/// rate mask, the admission and the build share one result.
pub(crate) fn verdict<T: Send + Sync + 'static>(
    key: String,
    build: impl FnOnce() -> Result<T, DesignError>,
) -> Result<Arc<T>, DesignError> {
    static BUILDS: Builds = Builds::with_capacity(VERDICT_ENTRIES);
    let gate = BUILDS.gate(&key);
    let _guard = gate.lock().unwrap_or_else(|e| e.into_inner());
    if let Ok(mut c) = verdict_cache().lock()
        && let Some(i) = c.iter().position(|(k, _)| *k == key)
    {
        let hit = c.remove(i);
        let value = match &hit.1 {
            Ok(v) => v.clone().downcast::<T>().ok().map(Ok),
            Err(e) => Some(Err(e.clone())),
        };
        c.push(hit);
        if let Some(v) = value {
            return v;
        }
    }
    DESIGNED.fetch_add(1, Ordering::Relaxed);
    let result = build().map(Arc::new);
    if let Ok(mut c) = verdict_cache().lock() {
        c.retain(|(k, _)| *k != key);
        let kept: Verdict = match &result {
            Ok(v) => Ok(v.clone() as Shared),
            Err(e) => Err(e.clone()),
        };
        c.push((key, kept));
        if c.len() > VERDICT_ENTRIES {
            drop(c.remove(0));
        }
    }
    result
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
    DESIGNED.fetch_add(1, Ordering::Relaxed);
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
}
