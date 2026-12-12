//! Optional real-program playback test. Input audio stays outside the repo.

use crate::{Stage, chain::workers::LanePool, harmonics::Harmonics};
use audivane_protocol::{
    CircuitSolverRate, HarmonicsDeviceKind, HarmonicsModelKind, harmonics_system,
};
use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

const RATE: u32 = 48_000;
const BLOCK: usize = 128;
const FRAME_BYTES: usize = 16;

#[derive(Clone, Copy, Debug)]
struct Case {
    preset: &'static str,
    tier: CircuitSolverRate,
    drive_db: u32,
    worker: bool,
}

fn decode(path: &Path, ffmpeg: &Path) -> Vec<u8> {
    let decoded = Command::new(ffmpeg)
        .args(["-nostdin", "-v", "error", "-threads", "1", "-i"])
        .arg(path)
        .args(["-vn", "-ac", "2", "-ar"])
        .arg(RATE.to_string())
        .args(["-c:a", "pcm_f64le", "-f", "f64le", "pipe:1"])
        .output()
        .expect("start ffmpeg");
    assert!(
        decoded.status.success(),
        "{}: {}",
        path.display(),
        String::from_utf8_lossy(&decoded.stderr)
    );
    assert!(!decoded.stdout.is_empty() && decoded.stdout.len().is_multiple_of(FRAME_BYTES));
    decoded.stdout
}

fn clear_fallback(stage: &mut Harmonics) {
    if let Some(circuit) = stage.circuit.as_deref_mut() {
        circuit.clear_feedback_fallback_counts();
    }
    for child in &mut stage.series {
        clear_fallback(child);
    }
}

fn render(track: &str, pcm: &[u8], source_peak: f64, case: Case) -> bool {
    let mut config = harmonics_system(case.preset).unwrap().to_config();
    for device in &mut config.devices {
        if let HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind
            && let Some(circuit) = &mut amp.circuit
        {
            amp.active_model = HarmonicsModelKind::Circuit;
            circuit.solver_rate = case.tier;
        }
    }
    let mut stage = Harmonics::try_new(&config, f64::from(RATE), 2).unwrap();
    stage.set_master_volume_db(0.0);
    let pool = case.worker.then(|| {
        let pool = LanePool::spawn(1, |_| ()).unwrap();
        assert!(pool.wait_started(Duration::from_secs(1)));
        stage.attach_feedback_workers(&pool, BLOCK);
        pool
    });
    clear_fallback(&mut stage);
    let gain = 10_f64.powf(f64::from(case.drive_db) / 20.0);
    let mut left = [0.0; BLOCK];
    let mut right = [0.0; BLOCK];
    let mut peak = 0.0_f64;
    let mut finite = true;
    for block in pcm.chunks(BLOCK * FRAME_BYTES) {
        let frames = block.len() / FRAME_BYTES;
        for (i, frame) in block.as_chunks::<FRAME_BYTES>().0.iter().enumerate() {
            left[i] = gain * f64::from_le_bytes(frame[..8].try_into().unwrap());
            right[i] = gain * f64::from_le_bytes(frame[8..].try_into().unwrap());
        }
        stage.process(&mut [&mut left[..frames], &mut right[..frames]]);
        for &sample in left[..frames].iter().chain(&right[..frames]) {
            finite &= sample.is_finite();
            peak = peak.max(sample.abs());
        }
    }

    let circuit = stage.last_circuit().expect("feedback output circuit");
    let stats = circuit.solve_stats();
    let (fallback, longest) = circuit.feedback_fallback_counts();
    let bound =
        super::super::peak_reach(&stage.peak_bounds(), source_peak * gain) * stage.output_l1();
    let pass = finite && peak <= bound * 1.001 && (case.drive_db != 0 || stats.failed == 0);
    eprintln!(
        "{track}\t{}\t{:?}\t{}\t{}\t{}\t{}\t{fallback}\t{longest}\t{peak:.6}\t{}",
        case.preset,
        case.tier,
        case.drive_db,
        if pool.is_some() { "worker" } else { "inline" },
        stats.failed,
        stats.skipped,
        if pass { "ok" } else { "FAIL" },
    );
    pass
}

/// ffmpeg and the corpus's FLAC tracks (`AUDIVANE_MUSIC_TRACK` picks
/// one).
fn corpus() -> (PathBuf, Vec<PathBuf>) {
    let ffmpeg = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join(".local/bin/ffmpeg");
    let dir =
        PathBuf::from(std::env::var_os("AUDIVANE_MUSIC_CORPUS").expect("AUDIVANE_MUSIC_CORPUS"));
    let only_track = std::env::var_os("AUDIVANE_MUSIC_TRACK");
    let mut tracks: Vec<_> = dir
        .read_dir()
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "flac"))
        .filter(|path| {
            only_track
                .as_deref()
                .is_none_or(|name| path.file_name() == Some(name))
        })
        .collect();
    tracks.sort();
    assert!(!tracks.is_empty(), "no FLAC tracks selected");
    (ffmpeg, tracks)
}

fn cores() -> usize {
    std::env::var("AUDIVANE_CPUS")
        .ok()
        .and_then(|n| n.parse::<usize>().ok())
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(1, usize::from))
}

/// The realism bar on music (the regular test plays tones and a program
/// excerpt: `chain::tests::class_ab::feedback_amp_solves_cleanly_to_2_db_over_its_clip`):
/// the stock class AB amp at Standard, its gain switch at +3 and the knob
/// 2 dB over its measured clip, each track scaled to a full-scale peak.
/// The solver's work cap (sized for real time on the reference laptop) lets
/// the crests of every track fall back briefly: most tracks skip at most
/// [`MOST_SKIPPED`] of their samples (isolated crests), and loud masters'
/// bursts at most [`MAX_SKIPPED`]. Failed solves are reported apart: the
/// solver misses some on the loudest masters whatever the cap.
#[test]
#[ignore = "requires AUDIVANE_MUSIC_CORPUS and ffmpeg; renders a private music corpus"]
fn class_ab_solves_cleanly_2_db_over_its_clip() {
    /// Skipped solver samples most tracks stay under, as a fraction.
    const MOST_SKIPPED: f64 = 0.002;
    /// Skipped solver samples any track stays under, as a fraction.
    const MAX_SKIPPED: f64 = 0.015;
    use audivane_protocol::AmpGain;
    let (ffmpeg, tracks) = corpus();
    let mut config = harmonics_system("class_ab_ss_amp").unwrap().to_config();
    for device in &mut config.devices {
        if let HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind
            && let Some(circuit) = &mut amp.circuit
        {
            amp.active_model = HarmonicsModelKind::Circuit;
            circuit.solver_rate = CircuitSolverRate::Standard;
        }
    }
    config.amp_gain = AmpGain::Plus3;
    let clip = Harmonics::try_new(&config, f64::from(RATE), 2)
        .unwrap()
        .measure_amp_clip_db()
        .expect("the class AB amp clips");
    let knob = clip + 2.0;
    assert!(knob <= 0.0, "clip at {clip:.2} dB on the knob");
    let next = AtomicUsize::new(0);
    let results: Vec<(bool, bool)> = std::thread::scope(|scope| {
        let tasks: Vec<_> = (0..cores().min(tracks.len()))
            .map(|_| {
                scope.spawn(|| {
                    let mut results = Vec::new();
                    while let Some(path) = tracks.get(next.fetch_add(1, Ordering::Relaxed)) {
                        let pcm = decode(path, &ffmpeg);
                        let samples = pcm.as_chunks::<8>().0;
                        let peak = samples
                            .iter()
                            .map(|&bytes| f64::from_le_bytes(bytes).abs())
                            .fold(0.0, f64::max);
                        let mut stage = Harmonics::try_new(&config, f64::from(RATE), 2).unwrap();
                        stage.set_master_volume_db(knob);
                        let (mut left, mut right) = ([0.0; BLOCK], [0.0; BLOCK]);
                        let mut limited = 0;
                        for block in pcm.chunks(BLOCK * FRAME_BYTES) {
                            let frames = block.len() / FRAME_BYTES;
                            for (i, frame) in block.as_chunks::<FRAME_BYTES>().0.iter().enumerate()
                            {
                                left[i] = f64::from_le_bytes(frame[..8].try_into().unwrap()) / peak;
                                right[i] =
                                    f64::from_le_bytes(frame[8..].try_into().unwrap()) / peak;
                            }
                            stage.process(&mut [&mut left[..frames], &mut right[..frames]]);
                            let circuit = stage.last_circuit().unwrap();
                            limited += usize::from(circuit.feedback_overload_rendering());
                        }
                        let circuit = stage.last_circuit().unwrap();
                        let stats = circuit.solve_stats();
                        // Two lanes at the solver's rate.
                        let solved = 2.0 * (samples.len() / 2) as f64 * circuit.circuit_rate()
                            / f64::from(RATE);
                        let skipped = stats.skipped as f64 / solved;
                        let quiet = skipped <= MOST_SKIPPED;
                        let pass = skipped <= MAX_SKIPPED;
                        eprintln!(
                            "{}\tknob {knob:.2}\tskipped {} ({:.3}%)\tfailed {}\tlimited {limited}\t{}",
                            path.file_name().unwrap().to_string_lossy(),
                            stats.skipped,
                            100.0 * skipped,
                            stats.failed,
                            if !pass {
                                "FAIL"
                            } else if stats.skipped == 0 && limited == 0 {
                                "clean"
                            } else if quiet {
                                "crests"
                            } else {
                                "bursts"
                            },
                        );
                        results.push((pass, quiet));
                    }
                    results
                })
            })
            .collect();
        tasks
            .into_iter()
            .flat_map(|task| task.join().unwrap())
            .collect()
    });
    let quiet = results.iter().filter(|(_, quiet)| *quiet).count();
    assert!(
        results.iter().all(|(pass, _)| *pass),
        "a track skipped more than {MAX_SKIPPED} of its samples 2 dB over the clip"
    );
    assert!(
        2 * quiet > results.len(),
        "{quiet} of {} tracks skipped at most {MOST_SKIPPED} of their samples",
        results.len()
    );
}

#[test]
#[ignore = "requires AUDIVANE_MUSIC_CORPUS and ffmpeg; renders a private music corpus"]
fn feedback_music_corpus() {
    let (ffmpeg, tracks) = corpus();
    let only_drive = std::env::var("AUDIVANE_MUSIC_DRIVE_DB").ok().map(|db| {
        assert!(
            db == "0" || db == "3",
            "AUDIVANE_MUSIC_DRIVE_DB must be 0 or 3"
        );
        db == "3"
    });
    let mut cases = Vec::new();
    for preset in ["class_ab_ss_amp", "tube_pre_ss_power"] {
        for tier in [CircuitSolverRate::Standard, CircuitSolverRate::High] {
            for drive_db in [0, 3] {
                if only_drive.is_some_and(|boosted| boosted != (drive_db == 3)) {
                    continue;
                }
                for worker in [false, true] {
                    cases.push(Case {
                        preset,
                        tier,
                        drive_db,
                        worker,
                    });
                }
            }
        }
    }
    // Every other case can start a dedicated lane worker.
    let threads = (cores() * 2 / 3).max(1).min(cases.len());
    let mut failures = 0;
    eprintln!(
        "track\tpreset\ttier\tdrive_db\tmode\tfailed\tskipped\tfallback\tlongest\tpeak\tresult"
    );
    for path in tracks {
        let track = path.file_name().unwrap().to_string_lossy();
        let pcm = decode(&path, &ffmpeg);
        let source_peak = pcm
            .as_chunks::<8>()
            .0
            .iter()
            .map(|&bytes| f64::from_le_bytes(bytes).abs())
            .fold(0.0, f64::max);
        let next = AtomicUsize::new(0);
        failures += std::thread::scope(|scope| {
            let tasks: Vec<_> = (0..threads)
                .map(|_| {
                    scope.spawn(|| {
                        let mut failures = 0;
                        while let Some(&case) = cases.get(next.fetch_add(1, Ordering::Relaxed)) {
                            failures += usize::from(!render(&track, &pcm, source_peak, case));
                        }
                        failures
                    })
                })
                .collect();
            tasks
                .into_iter()
                .map(|task| task.join().unwrap())
                .sum::<usize>()
        });
    }
    assert_eq!(failures, 0, "music corpus playback failures");
}
