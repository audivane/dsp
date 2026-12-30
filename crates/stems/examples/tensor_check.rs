//! Check real or synthetic PyTorch fixtures and time allocation-free stereo hops.
//! cargo run --release -p audivane-stems --example tensor_check -- DIR [DIR ...]
use audivane_protocol::ipc::StemsLayout;
use audivane_stems::{
    model::Stage1Engine,
    native::{kernels, worst_snr_db},
    tensor::{HOP, TensorEngine},
};
use std::{
    alloc::{GlobalAlloc, Layout, System},
    fs,
    path::Path,
    sync::atomic::{AtomicUsize, Ordering},
    time::Instant,
};

struct Count;
static ALLOCS: AtomicUsize = AtomicUsize::new(0);
#[global_allocator]
static ALLOCATOR: Count = Count;
unsafe impl GlobalAlloc for Count {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        // SAFETY: forward the original allocation request unchanged.
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        // SAFETY: every allocation uses the same system allocator.
        unsafe { System.dealloc(p, l) }
    }
}

fn samples(path: &Path) -> Vec<f32> {
    let raw = fs::read(path).unwrap();
    assert!(raw.len().is_multiple_of(4));
    let values: Vec<_> = raw
        .as_chunks::<4>()
        .0
        .iter()
        .copied()
        .map(f32::from_le_bytes)
        .collect();
    assert!(values.iter().all(|x| x.is_finite()));
    values
}

fn check(dir: &Path, scalar: bool) {
    let json = fs::read(dir.join("model.json")).unwrap();
    let weights = fs::read(dir.join("weights.bin")).unwrap();
    let input = samples(&dir.join("input.f32"));
    let expected = samples(&dir.join("expected.f32"));
    let (name, mut net) = if scalar {
        ("scalar", TensorEngine::scalar(&json, &weights).unwrap())
    } else {
        (
            kernels::best().unwrap_or(&kernels::SCALAR).name,
            TensorEngine::load(&json, &weights).unwrap(),
        )
    };
    let stems = net.stems();
    let n = 2 * HOP;
    assert!(!input.is_empty() && input.len().is_multiple_of(n));
    assert_eq!(expected.len(), input.len() * stems);
    let mut output = vec![0.; expected.len()];
    let mut replay = vec![0.; stems * n];
    let hops = input.len() / n;
    let mut times = Vec::with_capacity(hops);
    let before = ALLOCS.load(Ordering::Relaxed);
    for (x, y) in input
        .chunks_exact(n)
        .zip(output.chunks_exact_mut(n * stems))
    {
        let start = Instant::now();
        net.step(x, y).unwrap();
        times.push(start.elapsed().as_secs_f64() * 1e6);
    }
    assert_eq!(
        ALLOCS.load(Ordering::Relaxed) - before,
        0,
        "allocations during inference"
    );
    net.reset();
    assert!(net.step(&input[..n - 1], &mut replay).is_err());
    assert!(net.step(&[f32::NAN; 2 * HOP], &mut replay).is_err());
    for (x, y) in input.chunks_exact(n).zip(output.chunks_exact(n * stems)) {
        net.step(x, &mut replay).unwrap();
        assert_eq!(replay, y, "reset replay");
    }
    for batch in 2..=net.max_batch() {
        net.reset();
        let mut replay = vec![0.; batch * n * stems];
        let before = ALLOCS.load(Ordering::Relaxed);
        let start = Instant::now();
        for (x, y) in input
            .chunks(n * batch)
            .zip(output.chunks(n * batch * stems))
        {
            let dst = &mut replay[..y.len()];
            net.step_batch(x, dst).unwrap();
            assert_eq!(dst, y, "batched inference");
        }
        let elapsed = start.elapsed();
        assert_eq!(ALLOCS.load(Ordering::Relaxed), before);
        println!(
            "batch={batch} us/hop={:.1}",
            elapsed.as_secs_f64() * 1e6 / hops as f64
        );
    }
    if serde_json::from_slice::<serde_json::Value>(&json).unwrap()["version"] == 2 {
        // Switching the public layout must preserve all six overlap histories.
        net.reset();
        let before = ALLOCS.load(Ordering::Relaxed);
        for (i, (x, six)) in input
            .chunks_exact(n)
            .zip(output.chunks_exact(n * 6))
            .take(17)
            .enumerate()
        {
            if i % 2 == 0 {
                net.configure_layout(StemsLayout::Four).unwrap();
                net.step(x, &mut replay[..4 * n]).unwrap();
                assert_eq!(&replay[..3 * n], &six[..3 * n]);
                for j in 0..n {
                    assert_eq!(
                        replay[3 * n + j],
                        six[3 * n + j] + six[4 * n + j] + six[5 * n + j]
                    );
                }
            } else {
                net.configure_layout(StemsLayout::Six).unwrap();
                net.step(x, &mut replay).unwrap();
                assert_eq!(replay, six);
            }
        }
        assert_eq!(ALLOCS.load(Ordering::Relaxed), before);
    }
    let snr = worst_snr_db(&expected, &output, stems);
    let peak = expected
        .iter()
        .zip(&output)
        .map(|(x, y)| (x - y).abs())
        .fold(0f32, f32::max);
    times.sort_unstable_by(f64::total_cmp);
    println!(
        "{} {name} {stems} stems {hops} hops worst={snr:.2}dB peak={peak:.3e} p50={:.1}us p99={:.1}us",
        dir.display(),
        times[hops / 2],
        times[(99 * hops).div_ceil(100) - 1]
    );
    assert!(snr >= 90., "PyTorch parity failed");
}

fn main() {
    let mut paths = std::env::args_os().skip(1).peekable();
    assert!(
        paths.peek().is_some(),
        "supply one or more fixture directories"
    );
    for path in paths {
        check(Path::new(&path), false);
        if std::env::var_os("TENSOR_CHECK_SCALAR").is_some()
            || std::env::var_os("R45_CHECK_SCALAR").is_some()
        {
            check(Path::new(&path), true);
        }
    }
}
