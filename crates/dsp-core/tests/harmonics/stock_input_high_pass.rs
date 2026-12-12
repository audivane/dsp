//! Every stock Approximation fitted from a circuit carries that circuit's
//! sub-sonic input high-pass ([`audivane_protocol::HarmonicsInputHighPass`]),
//! measured from the circuit without refitting anything else.
//!
//! `cargo test -p audivane-dsp-core --test harmonics -- --ignored --exact
//! stock_input_high_pass::measure` measures them and writes the corners, with the tones they match,
//! to `target/stock_input_high_pass.json` for the stock data
//! (`crates/protocol/catalog/harmonics_systems.json`). `AUDIVANE_SYSTEMS`
//! (comma separated) limits it to some systems.

use audivane_dsp_core::harmonics::fit::measure_input_high_pass;
use audivane_protocol::{HarmonicsDeviceKind, harmonics_systems};

/// The stock Approximations with a circuit fit: `(system, device)`.
fn fitted() -> Vec<(String, String)> {
    harmonics_systems()
        .iter()
        .flat_map(|system| {
            system.config.devices.iter().filter_map(|device| {
                let HarmonicsDeviceKind::Amplifier(amp) = &device.kind else {
                    return None;
                };
                let fit = amp.approximation.as_ref()?;
                (amp.circuit.is_some() && fit.circuit_fit.is_some())
                    .then(|| (system.id.clone(), device.id.clone()))
            })
        })
        .collect()
}

#[test]
fn every_fitted_stock_approximation_has_its_input_high_pass() {
    let mut missing = Vec::new();
    for (system, device) in fitted() {
        let system = harmonics_systems().iter().find(|s| s.id == system).unwrap();
        let device = system
            .config
            .devices
            .iter()
            .find(|d| d.id == device)
            .unwrap();
        let HarmonicsDeviceKind::Amplifier(amp) = &device.kind else {
            unreachable!()
        };
        let fit = amp.approximation.as_ref().unwrap();
        if fit
            .input_high_pass
            .as_ref()
            .is_none_or(|hp| hp.corners_hz.is_empty())
        {
            missing.push(format!("{}.{}", system.id, device.id));
        }
    }
    assert!(missing.is_empty(), "no input high-pass: {missing:?}");
}

#[test]
#[ignore = "measures the stock input high-passes (minutes of renders)"]
fn measure() {
    let only: Option<Vec<String>> = std::env::var("AUDIVANE_SYSTEMS")
        .ok()
        .map(|s| s.split(',').map(str::to_string).collect());
    let jobs: Vec<_> = fitted()
        .into_iter()
        .filter(|(system, _)| only.as_ref().is_none_or(|only| only.contains(system)))
        .collect();
    let workers = std::env::var("AUDIVANE_CPUS")
        .ok()
        .and_then(|n| n.parse::<usize>().ok())
        .unwrap_or(4)
        .clamp(1, jobs.len().max(1));
    let next = std::sync::atomic::AtomicUsize::new(0);
    let results = std::sync::Mutex::new(Vec::new());
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some((system, device)) = jobs.get(i) else {
                        break;
                    };
                    let start = std::time::Instant::now();
                    let mut config = harmonics_systems()
                        .iter()
                        .find(|s| &s.id == system)
                        .unwrap()
                        .to_config();
                    config.enabled = true;
                    let fit = measure_input_high_pass(&config, device, None);
                    eprintln!(
                        "{system}.{device}: {:?} in {:.1} s",
                        fit.as_ref().map(|f| (&f.high_pass.corners_hz, f.error_db)),
                        start.elapsed().as_secs_f64()
                    );
                    results.lock().unwrap().push((i, fit));
                }
            });
        }
    });
    let mut results = results.into_inner().unwrap();
    results.sort_by_key(|(i, _)| *i);
    let mut out = Vec::new();
    for (i, fit) in results {
        let (system, device) = &jobs[i];
        let fit = fit.unwrap_or_else(|e| panic!("{system}.{device}: {e}"));
        out.push(serde_json::json!({
            "system": system,
            "device": device,
            "corners_hz": fit.high_pass.corners_hz,
            "error_db": fit.error_db,
            "tones": fit.tones.iter().map(|t| serde_json::json!({
                "hz": t.hz,
                "circuit_db": t.circuit_db,
                "approximation_db": t.approximation_db,
                "fitted_db": t.fitted_db,
                "circuit_deg": t.circuit_deg,
                "fitted_deg": t.fitted_deg,
            })).collect::<Vec<_>>(),
        }));
    }
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../target/stock_input_high_pass.json"
    );
    std::fs::write(path, serde_json::to_string_pretty(&out).unwrap()).unwrap();
}
