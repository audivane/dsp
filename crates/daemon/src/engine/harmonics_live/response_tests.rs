//! Reproduce the stock SE triode's live reading with a repeatable signal.

use super::analyzer::{REFERENCE_RETRY, ReferenceState, db};
use super::tests::{Harness, harness, sines};
use super::*;
use crate::engine::processor::{ActiveChain, DaemonProcessor, MeterBank};
use audivane_dsp_core::Stage;
use audivane_dsp_core::chain::{Chain, ChainSpec};
use audivane_dsp_core::harmonics::Harmonics;
use audivane_io_core::driver::EngineAudioProcessor;
use audivane_protocol::circuit::{LINE_STAGE_REFERENCE, SeInputNetwork};
use audivane_protocol::ipc::SinkChoice;
use audivane_protocol::{
    CircuitModel, HarmonicsCircuitModel, HarmonicsConfig, HarmonicsDevice, RateRatio,
};
use rustfft::num_complex::Complex64;
use std::f64::consts::TAU;
use std::sync::atomic::AtomicU8;

const RATE: u32 = 96_000;
const QUIET: f64 = 1e-3;

/// The stock SET at the drive these checks were tuned at (a 1.75 V source
/// at full scale): the knob takes the system's hotter Source back down.
fn stock_set() -> HarmonicsConfig {
    let system = audivane_protocol::harmonics_system("set_amp")
        .unwrap()
        .to_config();
    let source_v = system.devices[0].outputs[0].nominal_peak_v;
    audivane_dsp_core::harmonics::at_wiring_volume(&system, 20.0 * (1.75 / source_v).log10())
}

fn render(config: &HarmonicsConfig, input: &[f64]) -> (Vec<f64>, usize) {
    let mut stage = Harmonics::try_new(config, f64::from(RATE), 1).unwrap();
    let mut output = input.to_vec();
    for chunk in output.chunks_mut(1024) {
        stage.process(&mut [chunk]);
    }
    (output, stage.latency_frames())
}

fn spec(harmonics: Option<&HarmonicsConfig>) -> ChainSpec {
    ChainSpec {
        config: ChainConfig {
            harmonics: harmonics.cloned(),
            ..ChainConfig::neutral()
        },
        sample_rate: RATE,
        channels: 2,
        max_block: 1024,
        irs: None,
    }
}

pub(super) fn render_playback(
    config: &HarmonicsConfig,
    input: &[f64],
    volume: Option<f64>,
) -> Analyzer {
    let chain = ActiveChain::Single(Box::new(Chain::new(spec(Some(config)))));
    render_chain(chain, input, volume.or(config.volume_db))
}

/// `input` through `chain` at the master volume `volume`, the live view on.
fn render_chain(chain: ActiveChain, input: &[f64], volume: Option<f64>) -> Analyzer {
    render_chain_with_master_update(chain, input, volume, None)
}

fn render_chain_with_master_update(
    chain: ActiveChain,
    input: &[f64],
    volume: Option<f64>,
    update: Option<(usize, f64)>,
) -> Analyzer {
    let Harness {
        rt, mut rx, mut an, ..
    } = harness();
    let (_cmd_tx, cmd_rx) = rtrb::RingBuffer::new(8);
    let (_swap_tx, swap_rx) = rtrb::RingBuffer::new(8);
    let (recycle_tx, _recycle_rx) = rtrb::RingBuffer::new(8);
    let mut processor = DaemonProcessor::new(
        chain,
        true,
        2,
        1024,
        1,
        RATE,
        Arc::new(AtomicU8::new(0)),
        MeterBank::new(2),
        cmd_rx,
        swap_rx,
        recycle_tx,
    )
    .with_harmonics_live(rt);
    let master = processor.volume_handle();
    let set_volume = |volume| {
        master.store(crate::engine::processor::VolumeTarget {
            volume_db: volume,
            knob_db: volume,
            ..Default::default()
        });
    };
    if let Some(volume) = volume {
        set_volume(volume);
    }
    let mut stereo = Vec::with_capacity(2048);
    let mut pcm = [0; 2048];
    for (i, block) in input.chunks(1024).enumerate() {
        if let Some((at, volume)) = update
            && i == at
        {
            finish_reference_probe(&mut an);
            assert!(matches!(an.reference, Some(ReferenceState::Ready(_))));
            set_volume(volume);
        }
        stereo.clear();
        stereo.extend(block.iter().flat_map(|&x| [x as f32; 2]));
        processor.process_block(
            SinkChoice::Dsp,
            &stereo,
            &stereo,
            &mut pcm[..stereo.len()],
            2,
            RateRatio::ONE,
            RATE,
            (i * 1024) as u64,
        );
        an.drain(&mut rx, Instant::now());
    }
    an
}

fn render_live(config: &HarmonicsConfig, input: &[f64], volume: Option<f64>) -> HarmonicsLive {
    live_of(render_playback(config, input, volume))
}

fn live_of(mut analyzer: Analyzer) -> HarmonicsLive {
    frame_of(&mut analyzer)
}

fn finish_reference_probe(analyzer: &mut Analyzer) {
    let until = Instant::now() + Duration::from_secs(60);
    analyzer.advance_reference();
    while matches!(analyzer.reference, Some(ReferenceState::Measuring(_))) {
        assert!(
            Instant::now() < until,
            "the quiet reference probe did not finish"
        );
        analyzer.advance_reference();
    }
}

fn frame_of(analyzer: &mut Analyzer) -> HarmonicsLive {
    finish_reference_probe(analyzer);
    // Measure at the last audio block's time. The test feeds playback
    // faster than real time, so consecutive captures can fall within one
    // publication interval even when the audio contains a full new window.
    let captured_at = analyzer
        .last_header
        .expect("the analyzer received playback");
    analyzer.due = captured_at;
    analyzer
        .step(captured_at)
        .expect("the requested analysis frame")
}

// Input frequencies are integer Hz and we take exactly one second after
// settling. Integer bins separate the driven lines from new frequencies.
fn coefficient(signal: &[f64], hz: f64) -> Complex64 {
    let step = -TAU * hz / f64::from(RATE);
    signal
        .iter()
        .enumerate()
        .map(|(i, &sample)| Complex64::from_polar(1.0, step * i as f64) * sample)
        .sum::<Complex64>()
        * (2.0 / signal.len() as f64)
}

fn rms(signal: &[f64]) -> f64 {
    let n = signal.len() as f64;
    let mean = signal.iter().sum::<f64>() / n;
    (signal.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / n).sqrt()
}

fn difference_db(input: &[f64], output: &[f64]) -> f64 {
    let gain = output.iter().zip(input).map(|(y, x)| y * x).sum::<f64>()
        / input.iter().map(|x| x * x).sum::<f64>();
    let difference: Vec<_> = output
        .iter()
        .zip(input)
        .map(|(y, x)| y - gain * x)
        .collect();
    db(rms(&difference) / (rms(input) * gain.abs()))
}

fn band(live: &HarmonicsLive, bins: &[f32], hz: f64) -> f64 {
    let k = ((hz / live.f_min_hz).log2() * f64::from(live.bins_per_octave)).round() as usize;
    f64::from(
        bins[k - 1..=k + 1]
            .iter()
            .copied()
            .fold(f32::NEG_INFINITY, f32::max),
    )
}

/// Per-tone quiet transfers, live and oracle nonlinear residual (dB) and
/// latency of one loaded render.
type LoadedResponse = (Vec<Complex64>, f64, f64, usize);

/// The stock SET and a copy driven straight by a line circuit.
fn stock_and_coupled_sets() -> (HarmonicsConfig, HarmonicsConfig) {
    let stock = stock_set();
    let mut coupled = stock.clone();
    // The line circuit drives the SET itself: no input gain between them.
    for device in &mut coupled.devices {
        if let audivane_protocol::HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind {
            amp.input_gain_db = 0.0;
        }
    }
    let power = coupled.active_circuits_mut().next().unwrap();
    // Fit the test circuit's coupling transient within the quiet probe's
    // settling budget while retaining its input coupling and speaker load.
    power.input_network = Some(SeInputNetwork {
        cap_uf: 0.22,
        ..SeInputNetwork::default()
    });
    let line = HarmonicsCircuitModel {
        model: CircuitModel::LineStage(LINE_STAGE_REFERENCE),
        solver_rate: power.solver_rate,
        input_network: None,
    };
    assert!(line.can_couple_to(power));
    // No pad or volume boundary between the line circuit and the SET.
    let line = HarmonicsDevice::with_circuit("preamp", line, 1.75);
    crate::harmonics_test_wiring::insert_before(&mut coupled, "power", line, None);
    (stock, coupled)
}

/// Render `config` live and offline on four quiet tones and check the
/// live difference, nonlinear residual and residual H2 against the oracle.
fn loaded_response(name: &str, config: &HarmonicsConfig) -> LoadedResponse {
    let n = RATE as usize;
    let tones = [
        (73.0, 0.035),
        (223.0, 0.085),
        (997.0, 0.025),
        (4087.0, 0.02),
    ];
    let input = sines(2 * n, f64::from(RATE), &tones);
    let quiet_input = input.iter().map(|x| x * QUIET).collect::<Vec<_>>();
    let negative_input: Vec<f64> = quiet_input.iter().map(|x| -x).collect();
    // A central difference around rest recovers the quiet response while
    // cancelling fixed offsets and even-order terms.
    let live = render_live(config, &input, None);
    let (output, latency) = render(config, &input);
    let (positive, _) = render(config, &quiet_input);
    let (negative, _) = render(config, &negative_input);
    let quiet: Vec<f64> = positive[n..]
        .iter()
        .zip(&negative[n..])
        .map(|(a, b)| (a - b) / (2.0 * QUIET))
        .collect();
    let output = &output[n..];
    let aligned = &input[n - latency..2 * n - latency];
    let residual: Vec<f64> = output.iter().zip(&quiet).map(|(a, b)| a - b).collect();
    let nonlinear = db(rms(&residual) / rms(&quiet));
    let transfers: Vec<_> = tones
        .iter()
        .map(|&(hz, _)| coefficient(&quiet, hz) / coefficient(aligned, hz))
        .collect();
    for ((hz, _), h) in tones.iter().zip(&transfers) {
        eprintln!(
            "{name} {hz:4} Hz: {:+.2} dB, {:+.2}°",
            db(h.norm()),
            h.arg().to_degrees()
        );
    }
    let total = difference_db(aligned, output);
    eprintln!(
        "{name}: live difference {:.2} dB (oracle {total:.2}), live nonlinear {:?} dB (oracle {nonlinear:.2}), {latency} frames of delay",
        live.added_db, live.nonlinear_db
    );
    assert_eq!(live.state, HarmonicsLiveState::Playing);
    assert!((live.added_db - total).abs() < 1.0, "{name} total");
    let live_nonlinear = live.nonlinear_db.expect("matching quiet reference");
    assert!((live_nonlinear - nonlinear).abs() < 1.5, "{name} nonlinear");
    assert!(live_nonlinear < live.added_db - 15.0);
    let spectrum = live.nonlinear_spectrum.as_ref().expect("residual spectrum");
    assert_eq!(spectrum.len(), live.music.len());
    // The second harmonic survives the reference subtraction at its
    // absolute level. An input line whose difference is mostly phase
    // shift falls away from the residual spectrum.
    let h2 = band(&live, spectrum, 446.0);
    let expected_h2 = db(coefficient(&residual, 446.0).norm());
    assert!(
        (h2 - expected_h2).abs() < 2.0,
        "{name} H2 {h2:.1} dBFS, oracle {expected_h2:.1} dBFS"
    );
    assert!(
        band(&live, spectrum, 4087.0) < band(&live, &live.added, 4087.0) - 20.0,
        "{name} linear input line leaked into the residual spectrum"
    );
    assert!(db(transfers[3].norm() / transfers[1].norm()) > 1.0);
    (transfers, live_nonlinear, nonlinear, latency)
}

/// A loaded SET, alone and driven by a line circuit coupled into it (one
/// solver). The 4 ohm load runs under `qualification`.
#[test]
fn loaded_triode_live_difference_and_nonlinear_residual() {
    let (stock, coupled) = stock_and_coupled_sets();
    let (stock_h, _, _, stock_latency) = loaded_response("Stock SET", &stock);
    let (coupled_h, _, _, coupled_latency) = loaded_response("Coupled SET", &coupled);
    assert!(stock_latency > 0);
    assert_eq!(
        coupled_latency, stock_latency,
        "one solver for the coupled pair"
    );
    assert!((stock_h[3] / coupled_h[3]).arg().abs().to_degrees() > 5.0);

    let n = RATE as usize;
    let hz = 1000.0;
    let sine = sines(2 * n, f64::from(RATE), &[(hz, 1.0)]);
    for (name, config) in [("Stock SET", &stock), ("Coupled SET", &coupled)] {
        let (output, latency) = render(config, &sine);
        let output = &output[n..];
        // The full-scale output difference includes the phase shift of
        // the fundamental. Its H2 bin still isolates the harmonic.
        let expected = difference_db(&sine[n - latency..2 * n - latency], output);
        let live = render_playback(config, &sine, None)
            .step(Instant::now())
            .unwrap();
        assert!(
            (live.added_db - expected).abs() < 1.0,
            "{name} live {:.2} dB, oracle {expected:.2} dB",
            live.added_db
        );
        let h2 = band(&live, &live.added, 2.0 * hz);
        let expected_h2 = db(coefficient(output, 2.0 * hz).norm());
        assert!(
            (h2 - expected_h2).abs() < 2.0,
            "{name} full-scale H2 {h2:.1} dBFS, oracle {expected_h2:.1} dBFS"
        );
    }
}

/// The coupled SET into a 4 ohm speaker: more residual than on 8 ohm, by
/// what the oracle measures, and less treble.
#[cfg(feature = "qualification")]
#[test]
fn qualification_loaded_triode_residual_follows_a_4_ohm_speaker() {
    let (_, coupled) = stock_and_coupled_sets();
    let mut four_ohm = coupled.clone();
    crate::harmonics_test_wiring::load(&mut four_ohm).impedance =
        audivane_protocol::LoadRef::Archetype {
            id: "ported_3way_4".into(),
        };
    let (coupled_h, coupled_live, coupled_expected, coupled_latency) =
        loaded_response("Coupled SET", &coupled);
    let (four_ohm_h, four_ohm_live, four_ohm_expected, four_ohm_latency) =
        loaded_response("4 ohm", &four_ohm);
    assert_eq!(four_ohm_latency, coupled_latency);
    assert!(((four_ohm_live - coupled_live) - (four_ohm_expected - coupled_expected)).abs() < 2.0);
    assert!(four_ohm_live - coupled_live > 3.0);
    assert!(db((four_ohm_h[2] / coupled_h[2]).norm()) < -1.5);
}

#[test]
fn quiet_reference_uses_the_volume_now() {
    use audivane_dsp_core::harmonics::at_wiring_volume;

    let config = at_wiring_volume(&stock_set(), -12.0);
    let n = RATE as usize;
    let input = sines(2 * n, f64::from(RATE), &[(997.0, 0.8), (223.0, 0.1)]);
    let mut levels = Vec::new();
    for volume in [-36.0, -12.0] {
        let chain = ActiveChain::Single(Box::new(Chain::new(spec(Some(&config)))));
        let update = (volume != -36.0).then_some((n.div_ceil(1024), volume));
        let analyzer = render_chain_with_master_update(chain, &input, Some(-36.0), update);
        assert_eq!(analyzer.reference_volume_db, Some(volume));
        let live = live_of(analyzer);
        let settled = at_wiring_volume(&config, volume);
        let (output, _) = render(&settled, &input);
        let quiet = |scale: f64| {
            let input: Vec<f64> = input.iter().map(|v| v * scale).collect();
            render(&settled, &input).0
        };
        let prediction: Vec<f64> = quiet(QUIET)[n..]
            .iter()
            .zip(&quiet(-QUIET)[n..])
            .map(|(a, b)| (a - b) / (2.0 * QUIET))
            .collect();
        let residual: Vec<f64> = output[n..]
            .iter()
            .zip(&prediction)
            .map(|(a, b)| a - b)
            .collect();
        let expected = db(rms(&residual) / rms(&prediction));
        let observed = live
            .nonlinear_db
            .expect("a reference at the applied master volume");
        eprintln!(
            "Master volume {volume} dB: live nonlinear {observed:.2} dB (oracle {expected:.2})"
        );
        assert!((observed - expected).abs() < 1.5);
        levels.push(observed);
    }
    assert!(levels[1] > levels[0] + 10.0);
}

/// With A/B on, the tapped side's level offset sits in its stage's volume
/// (its knob is in the amp): Live's quiet reference is built at that level,
/// so a level-match cut does not read as distortion. The A/B side cut 5 dB
/// reads as the same amp alone 5 dB down.
#[test]
fn the_quiet_reference_follows_an_ab_cut() {
    use audivane_dsp_core::chain::{AbChain, Side};
    use audivane_dsp_core::level::ab_level::AbLevel;

    let config = stock_set();
    let volume = config.volume_db.unwrap();
    let n = RATE as usize;
    let input = sines(2 * n, f64::from(RATE), &[(997.0, 0.8), (223.0, 0.1)]);
    let mut ab = AbChain::new(spec(None), spec(Some(&config)), AbLevel::fixed(-5.0)).unwrap();
    ab.select(Side::B, 0);
    let analyzer = render_chain(ActiveChain::Ab(Box::new(ab)), &input, Some(volume));
    let reference = analyzer.reference_volume_db;
    let live = live_of(analyzer);
    // The readout sweeps play at the master knob: a live Gm off them
    // would use the wrong drive.
    assert!((live.drive_vs_sweep_db + 5.0).abs() < 1e-6);
    assert!(live.level_change_db.expect("a prediction").abs() < 0.1);
    let cut = live.nonlinear_db.expect("a reading");
    let alone = render_live(&config, &input, Some(volume - 5.0))
        .nonlinear_db
        .expect("a reading");
    eprintln!(
        "A/B side cut 5 dB: reference at {reference:?} dB, live {cut:.2} dB; alone {alone:.2}"
    );
    assert!(reference.is_some_and(|r| (r - (volume - 5.0)).abs() < 1e-6));
    assert!((cut - alone).abs() < 1.0, "{cut} vs {alone}");
}

/// Every stock system reads a nonlinear residual (the owner saw it
/// Unavailable on many presets: the quiet response of an amp with a DC
/// servo or a large feedback capacitor kept a sub-audio tail of about 3%
/// after the probe, 150 times the allowance). The response and the output
/// are high-passed alike before the tail check and the residual.
#[test]
fn stock_amp_circuit_and_recording_paths_report_a_nonlinear_residual() {
    assert_stock_residuals(
        &["set_amp", "class_ab_ss_amp", "tape_mastering"],
        RATE as usize,
    );
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_every_stock_system_gets_a_nonlinear_residual() {
    let ids = audivane_protocol::harmonics_systems()
        .iter()
        .map(|system| system.id.as_str())
        .collect::<Vec<_>>();
    assert_stock_residuals(&ids, 2 * RATE as usize);
}

fn assert_stock_residuals(ids: &[&str], frames: usize) {
    let input = sines(frames, f64::from(RATE), &[(997.0, 0.3), (223.0, 0.1)]);
    let residuals = in_parallel(ids.len(), |i| {
        let mut config = audivane_protocol::harmonics_system(ids[i])
            .unwrap()
            .to_config();
        config.enabled = true;
        render_live(&config, &input, None).nonlinear_db
    });
    for (id, residual) in ids.iter().zip(residuals) {
        assert!(
            residual.is_some_and(f64::is_finite),
            "{id}: no nonlinear residual"
        );
    }
}

/// A quiet reference that could not be built is tried again after
/// [`REFERENCE_RETRY`], not left Unavailable until the analyser resets.
#[test]
fn an_unavailable_reference_is_retried() {
    let n = RATE as usize;
    let input = sines(n, f64::from(RATE), &[(997.0, 0.3)]);
    let mut an = render_playback(&stock_set(), &input, None);
    an.reference = Some(ReferenceState::Unavailable(Instant::now()));
    an.advance_reference();
    assert!(
        matches!(an.reference, Some(ReferenceState::Unavailable(_))),
        "retried at once"
    );
    an.reference = Some(ReferenceState::Unavailable(
        Instant::now() - REFERENCE_RETRY - Duration::from_millis(1),
    ));
    an.advance_reference();
    assert!(
        matches!(
            an.reference,
            Some(ReferenceState::Measuring(_) | ReferenceState::Ready(_))
        ),
        "never retried"
    );
}

/// The stock SET into a flat 32 ohm load on `model` (`approximation` or
/// `circuit`), its knob `pot` or digital, as the analysis audit probed it.
fn set_into_flat_32(model: &str, pot: bool) -> HarmonicsConfig {
    let system = audivane_protocol::harmonics_system("set_amp")
        .unwrap()
        .to_config();
    let mut json = serde_json::to_value(system).unwrap();
    json["devices"][1]["active_model"] = serde_json::json!(model);
    json["devices"][2]["inputs"][0]["impedance"] =
        serde_json::json!({"kind": "resistor", "ohm": 32.0});
    let mut config: HarmonicsConfig = serde_json::from_value(json).unwrap();
    if pot {
        config.volume_position = audivane_protocol::HarmonicsVolumePosition::pot();
    }
    config
}

/// A load calibration of the size the stock SET takes into 32 ohm.
const CALIBRATION_DB: f64 = -1.8;

/// Music-like tones at about -16 dBFS RMS.
fn music(n: usize) -> Vec<f64> {
    sines(
        n,
        f64::from(RATE),
        &[(73.0, 0.1), (223.0, 0.15), (997.0, 0.1), (4087.0, 0.05)],
    )
}

/// `input` through a single chain of `config` at the master volume
/// `volume`, with the load calibration `cal_db` inside its tap.
fn render_calibrated(
    config: &HarmonicsConfig,
    input: &[f64],
    volume: f64,
    cal_db: f64,
) -> HarmonicsLive {
    let mut chain = Chain::new(spec(Some(config)));
    chain.set_load_calibration(1, cal_db);
    live_of(render_chain(
        ActiveChain::Single(Box::new(chain)),
        input,
        Some(volume),
    ))
}

/// The jobs `f(i)` for `i < n` on the cores the test may use, in order.
fn in_parallel<T: Send>(n: usize, f: impl Fn(usize) -> T + Sync) -> Vec<T> {
    let threads = std::env::var("AUDIVANE_CPUS")
        .ok()
        .and_then(|n| n.parse::<usize>().ok())
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(1, usize::from))
        .clamp(1, n.max(1));
    let next = std::sync::atomic::AtomicUsize::new(0);
    let mut out: Vec<(usize, T)> = std::thread::scope(|scope| {
        let tasks: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(|| {
                    let mut done = Vec::new();
                    loop {
                        let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if i >= n {
                            break done;
                        }
                        done.push((i, f(i)));
                    }
                })
            })
            .collect();
        tasks.into_iter().flat_map(|t| t.join().unwrap()).collect()
    });
    out.sort_by_key(|(i, _)| *i);
    out.into_iter().map(|(_, v)| v).collect()
}

/// The owner's case (analysis audit, defects 1 and 3): the stock SET into
/// a flat 32 ohm load with its load calibration inside the tap. The
/// calibration is a pure gain, so the residual falls with the drive (a
/// SET's distortion about 1 dB per dB) instead of sitting at the
/// calibration's -14.6 dB, and the level change against the quiet
/// prediction stays near 0 dB at any volume, digital or pot.
fn residual_follows_the_drive(model: &str, volumes: &[f64], frames: usize) {
    let input = music(frames);
    let quiet: Vec<f64> = input.iter().map(|x| x * 0.01).collect();
    let jobs: Vec<(bool, f64)> = [false, true]
        .into_iter()
        .flat_map(|pot| volumes.iter().map(move |&v| (pot, v)))
        .collect();
    let lives = in_parallel(jobs.len() * 2, |i| {
        let (pot, volume) = jobs[i / 2];
        let signal = if i % 2 == 0 { &input } else { &quiet };
        render_calibrated(
            &set_into_flat_32(model, pot),
            signal,
            volume,
            CALIBRATION_DB,
        )
    });
    for (k, &(pot, volume)) in jobs.iter().enumerate() {
        let (live, quiet) = (&lives[2 * k], &lives[2 * k + 1]);
        eprintln!(
            "{model} pot={pot} {volume:+} dB: nonlinear {:?} dB, level change {:?} dB; quiet music level change {:?} dB",
            live.nonlinear_db, live.level_change_db, quiet.level_change_db
        );
        let change = quiet.level_change_db.expect("a prediction");
        assert!(
            change.abs() < 0.05,
            "{model} pot={pot} {volume}: quiet level change {change}"
        );
        let change = live.level_change_db.expect("a prediction");
        assert!(
            change.abs() < 0.5,
            "{model} pot={pot} {volume}: level change {change}"
        );
        assert!(live.drive_vs_sweep_db.abs() < 1e-9);
    }
    for knob in jobs
        .chunks(volumes.len())
        .zip(lives.chunks(2 * volumes.len()))
    {
        let residual: Vec<f64> = knob
            .1
            .iter()
            .step_by(2)
            .map(|l| l.nonlinear_db.expect("a residual"))
            .collect();
        // About 18 dB per 18 dB of knob; never a floor near the
        // calibration's -14.6 dB.
        assert!(residual[0] < -30.0, "{model} {:?}: {residual:?}", knob.0);
        for (pair, volume) in residual.windows(2).zip(volumes.windows(2)) {
            let min_drop = (volume[0] - volume[1]) * 2.0 / 3.0;
            assert!(
                pair[1] < pair[0] - min_drop,
                "{model} {:?}: {residual:?}",
                knob.0
            );
        }
    }
}

#[test]
fn approximation_residual_follows_the_drive() {
    residual_follows_the_drive("approximation", &[0.0, -36.0], RATE as usize);
}

#[test]
fn circuit_residual_follows_the_drive() {
    residual_follows_the_drive("circuit", &[0.0, -36.0], RATE as usize);
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_calibrated_residuals_follow_all_drives() {
    for model in ["approximation", "circuit"] {
        residual_follows_the_drive(model, &[0.0, -18.0, -36.0], 2 * RATE as usize);
    }
}

/// Defects 1 and 2 of the analysis audit: a settled learned Source cut and
/// a load calibration landing mid-stream are gains inside the tap. The
/// residual pauses over the calibration's ramp, then reads as the same
/// drive without either; the level change stays near 0 dB.
#[test]
fn a_source_cut_and_a_landing_calibration_read_as_gains() {
    use audivane_dsp_core::harmonics::at_wiring_volume;

    const CUT_DB: f64 = 2.0;
    let base = set_into_flat_32("approximation", false);
    let n = RATE as usize;
    // A second covers the full quiet response and FFT window. End both
    // measurements at the same phase of the integer-Hz tone mixture.
    let ramp_frames = n / 5;
    let input = music(3 * n);
    let rate = f64::from(RATE);
    // The same drive with no cut: the knob 2 dB further down.
    let chain = |config: &HarmonicsConfig| {
        Some(Arc::new(ChainConfig {
            harmonics: Some(config.clone()),
            ..ChainConfig::neutral()
        }))
    };
    let quieter = at_wiring_volume(&base, -18.0 - CUT_DB);
    let mut plain = Harmonics::try_new(&quieter, rate, 1).unwrap();
    let mut h = harness();
    h.config = chain(&quieter);
    h.feed(&mut plain, &[&input[..n]], RATE);
    let expected = frame_of(&mut h.an).nonlinear_db.expect("a residual");

    let config = at_wiring_volume(&base, -18.0);
    let mut stage = Harmonics::try_new(&config, rate, 1).unwrap();
    stage.set_source_headroom_db(CUT_DB);
    let mut h = harness();
    h.config = chain(&config);
    h.feed(&mut stage, &[&input[..n]], RATE);
    let cut = frame_of(&mut h.an);
    eprintln!(
        "Source cut {CUT_DB} dB: nonlinear {:?} dB (same drive without it {expected:.2}), level change {:?}, drive vs sweep {}",
        cut.nonlinear_db, cut.level_change_db, cut.drive_vs_sweep_db
    );
    let before = cut.nonlinear_db.expect("a residual at a settled cut");
    assert!((before - expected).abs() < 1.0);
    assert!(cut.level_change_db.expect("a prediction").abs() < 0.1);
    assert!((cut.drive_vs_sweep_db + CUT_DB).abs() < 0.01);

    // A calibration lands: its ramp (0.1 s) is never read.
    stage.set_load_calibration_db(CALIBRATION_DB, rate);
    h.feed(&mut stage, &[&input[n..n + ramp_frames]], RATE);
    let ramp = frame_of(&mut h.an);
    assert_eq!(ramp.nonlinear_db, None, "a window across the ramp");
    assert_eq!(ramp.level_change_db, None);
    h.feed(&mut stage, &[&input[n + ramp_frames..]], RATE);
    let landed = frame_of(&mut h.an);
    eprintln!(
        "Calibration landed: nonlinear {:?} dB, level change {:?}",
        landed.nonlinear_db, landed.level_change_db
    );
    let after = landed.nonlinear_db.expect("a residual after the ramp");
    assert!((after - before).abs() < 0.5, "{after} vs {before}");
    assert!(landed.level_change_db.expect("a prediction").abs() < 0.1);
}

/// Re-check of the analysis fix: with the volume after Harmonics the path
/// plays at 0 dB and so do the readout sweeps, so the live drive matches
/// them at any master level (live Gm stays shown).
#[test]
fn after_harmonics_drive_matches_the_sweeps() {
    let mut config = set_into_flat_32("approximation", false);
    config.volume_position = audivane_protocol::HarmonicsVolumePosition::AfterHarmonics;
    let input = music(RATE as usize);
    let live = render_calibrated(&config, &input, -18.0, CALIBRATION_DB);
    assert!(
        live.drive_vs_sweep_db.abs() < 1e-9,
        "drive vs sweep {}",
        live.drive_vs_sweep_db
    );
}
