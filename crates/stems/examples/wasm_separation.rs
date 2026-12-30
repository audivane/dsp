//! WebAssembly check for the stems crate: import a model package through
//! the public API, build its tract separation stage for one thread, run one
//! block of deterministic input and write the ready stem frames as raw
//! little-endian `f32` for comparison with a native run.
//!
//! usage:
//!   wasm_separation fixture <work-dir> <out-f32>
//!   wasm_separation model <package-dir> <work-dir> <out-f32>
//!                    [four|six] [block-frames]
//!
//! `fixture` generates the split plus six-stem partition fixture model
//! (`fixtures` feature) into `<work-dir>`, then pushes 4096 noise frames at
//! 44.1 kHz. `model` imports an existing package folder, times the import,
//! the stage build and one block (default 1024 frames) of separation after
//! the worker's 8192-frame warm-up, and writes the frames that block made
//! ready. No worker thread is spawned, so the wasm build is a plain
//! `wasm32-wasip1` binary run under `node:wasi`.

use audivane_protocol::ipc::StemsLayout;
use audivane_stems::model::{Plan, Separator, Threads, check_model};
use audivane_stems::{fixtures, import};
use std::path::{Path, PathBuf};
use std::time::Instant;

fn write_f32(path: &Path, values: &[f32]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", path.display()))?;
    }
    let mut bytes = Vec::with_capacity(values.len() * 4);
    for v in values {
        bytes.extend_from_slice(&v.to_le_bytes());
    }
    std::fs::write(path, bytes).map_err(|e| format!("{}: {e}", path.display()))
}

fn fresh_dir(dir: &Path) -> Result<(), String> {
    if dir.exists() {
        std::fs::remove_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))
}

struct Run {
    tag: &'static str,
    layout: StemsLayout,
    import_ms: f64,
    load_ms: f64,
    block_ms: f64,
    block_frames: usize,
    out_values: usize,
    stems: usize,
}

impl Run {
    fn print(&self) {
        let out_frames = self.out_values / (self.stems * 2);
        println!(
            "{}: layout={:?} import_ms={:.3} load_ms={:.3} block_ms={:.3} \
             block_frames={} out_frames={out_frames} out_values={} stems={}",
            self.tag,
            self.layout,
            self.import_ms,
            self.load_ms,
            self.block_ms,
            self.block_frames,
            self.out_values,
            self.stems
        );
    }
}

fn fixture(args: &[String]) -> Result<(), String> {
    let work = PathBuf::from(args.first().ok_or("fixture needs <work-dir> <out-f32>")?);
    let out = PathBuf::from(args.get(1).ok_or("fixture needs <work-dir> <out-f32>")?);
    let src = work.join("fixture-src");
    let root = work.join("fixture-root");
    fresh_dir(&work)?;
    fresh_dir(&src)?;
    fixtures::write_package(&src, false, true, true, false);

    let t0 = Instant::now();
    let m = import::import_dir(&src, &root, &|_| {})?;
    let import_ms = t0.elapsed().as_secs_f64() * 1e3;

    let t1 = Instant::now();
    let dir = root.join(&m.id);
    let checked = check_model(&dir, &m, true)?;
    let mut sep = Separator::build(&checked, StemsLayout::Six, Plan::tract(Threads::One))?;
    let load_ms = t1.elapsed().as_secs_f64() * 1e3;

    let block_frames = 4096;
    let block = fixtures::noise(block_frames, 7);
    let t2 = Instant::now();
    sep.push(&block)?;
    let ready = sep.ready();
    let block_ms = t2.elapsed().as_secs_f64() * 1e3;
    write_f32(&out, ready)?;
    Run {
        tag: "fixture",
        layout: StemsLayout::Six,
        import_ms,
        load_ms,
        block_ms,
        block_frames,
        out_values: ready.len(),
        stems: sep.stems(),
    }
    .print();
    Ok(())
}

fn model(args: &[String]) -> Result<(), String> {
    let src = PathBuf::from(
        args.first()
            .ok_or("model needs <package-dir> <work-dir> <out-f32>")?,
    );
    let work = PathBuf::from(
        args.get(1)
            .ok_or("model needs <package-dir> <work-dir> <out-f32>")?,
    );
    let out = PathBuf::from(
        args.get(2)
            .ok_or("model needs <package-dir> <work-dir> <out-f32>")?,
    );
    let layout = match args.get(3).map(String::as_str).unwrap_or("four") {
        "four" | "Four" => StemsLayout::Four,
        "six" | "Six" => StemsLayout::Six,
        other => return Err(format!("unknown layout {other:?} (four or six)")),
    };
    let block_frames: usize = args.get(4).map_or(Ok(1024), |s| {
        s.parse().map_err(|_| format!("bad block {s:?}"))
    })?;
    let root = work.join("model-root");
    fresh_dir(&work)?;
    fresh_dir(&root)?;

    let t0 = Instant::now();
    let m = import::import_dir(&src, &root, &|_| {})?;
    let import_ms = t0.elapsed().as_secs_f64() * 1e3;

    let t1 = Instant::now();
    let dir = root.join(&m.id);
    let checked = check_model(&dir, &m, m.stage2.is_some())?;
    let mut sep = Separator::build(&checked, layout, Plan::tract(Threads::One))?;
    let load_ms = t1.elapsed().as_secs_f64() * 1e3;
    // The stage's warm-up before the worker starts, then a clean stream.
    sep.push(&vec![0.0f32; 2 * 8192])?;
    sep.reset();

    let block = fixtures::noise(block_frames, 11);
    let t2 = Instant::now();
    sep.push(&block)?;
    let ready = sep.ready();
    let block_ms = t2.elapsed().as_secs_f64() * 1e3;
    write_f32(&out, ready)?;
    Run {
        tag: "model",
        layout,
        import_ms,
        load_ms,
        block_ms,
        block_frames,
        out_values: ready.len(),
        stems: sep.stems(),
    }
    .print();
    Ok(())
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("fixture") => fixture(&args[1..]),
        Some("model") => model(&args[1..]),
        _ => Err("usage: wasm_separation fixture <work-dir> <out-f32> | \
             model <package-dir> <work-dir> <out-f32> [four|six] [block-frames]"
            .into()),
    }
}

fn main() {
    if let Err(e) = run() {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}
