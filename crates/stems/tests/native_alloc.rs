//! The native engine allocates nothing per hop, on one thread or split,
//! on micro-R3, the R9 hybrid and the R9 package (its own binary: the counting allocator
//! sees every thread).

mod common;

use audivane_protocol::ipc::StemsPrecision;
use audivane_stems::model::{Stage1Engine, Threads, check_model};
use audivane_stems::native::{HOP, NativeEngine};
use common::*;
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Counting;
static ALLOCS: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        // SAFETY: forwarded unchanged.
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        // SAFETY: forwarded unchanged.
        unsafe { System.dealloc(p, l) }
    }
}

#[global_allocator]
static A: Counting = Counting;

#[test]
fn no_allocation_per_hop() {
    if audivane_stems::native::kernels().is_err() {
        eprintln!("no AVX2 and FMA here");
        return;
    }
    // micro-R3, and the R9 hybrid (the pair makes two stems).
    let r3 = TempDir::new("micro-alloc");
    micro_r3(r3.path());
    let hybrid = TempDir::new("micro-alloc-hybrid");
    micro_n(
        hybrid.path(),
        &[
            ("drums", "drums"),
            ("bass", "bass"),
            ("vocals", "vocals"),
            ("guitar+piano", "pair"),
        ],
    );
    // The R9 package: the 2048-point pair with the base context.
    let r9b = TempDir::new("micro-alloc-r9b");
    micro_n_merge(
        r9b.path(),
        &[
            ("drums", "drums"),
            ("bass", "bass"),
            ("vocals", "vocals"),
            ("guitar+piano", "pair"),
        ],
        &micro_pair_2048_graph(),
        true,
    );
    let x = noise(64 * HOP, 5);
    for dir in [&r3, &hybrid, &r9b] {
        let m = audivane_stems::bundled::describe(dir.path()).unwrap();
        let c = check_model(dir.path(), &m, false).unwrap();
        for prec in [StemsPrecision::Full, StemsPrecision::Efficient] {
            for threads in [Threads::One, Threads::Split] {
                let mut e = NativeEngine::build(&c, prec, threads).unwrap();
                let mut planar = vec![0.0f32; 2 * HOP];
                let mut out = vec![0.0f32; e.stems() * 2 * HOP];
                let mut hops = x.as_chunks::<{ 2 * HOP }>().0.iter();
                let mut run = |e: &mut NativeEngine, n: usize| {
                    for hop in hops.by_ref().take(n) {
                        for t in 0..HOP {
                            planar[t] = hop[2 * t];
                            planar[HOP + t] = hop[2 * t + 1];
                        }
                        e.step(&planar, &mut out).unwrap();
                    }
                };
                run(&mut e, 4);
                let before = ALLOCS.load(Ordering::SeqCst);
                run(&mut e, 48);
                let n = ALLOCS.load(Ordering::SeqCst) - before;
                assert_eq!(n, 0, "{prec:?} {threads:?}: {n} allocations in 48 hops");
            }
        }
    }
}
