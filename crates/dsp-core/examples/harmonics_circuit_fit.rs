//! Regenerate the catalog with tools/fit-harmonics-catalog.py.
//! Build this example with the `qualification` feature.

use audivane_dsp_core::harmonics::fit::{
    CircuitFit, FIT_RATE_HZ, FitRecovery, FitResiduals, check_fit_playback, circuit_fit_hash,
    fit_circuit, qualify_network, verify_fit_volume,
};
use audivane_protocol::{HarmonicsDeviceKind, HarmonicsSystem, harmonics_systems};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    env,
    process::ExitCode,
    sync::atomic::{AtomicUsize, Ordering},
    time::Instant,
};

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let mut selected: Vec<_> = env::args().skip(1).collect();
    let mode = match selected.first().map(String::as_str) {
        Some("--verify-volume" | "--refit-network" | "--measure-network") => selected.remove(0),
        _ => String::new(),
    };
    let catalog: Vec<HarmonicsSystem>;
    let systems = if selected.first().is_some_and(|arg| arg == "--catalog") {
        if selected.len() < 2 {
            return Err("--catalog requires a path".into());
        }
        let path = selected.remove(1);
        selected.remove(0);
        let contents =
            std::fs::read_to_string(&path).map_err(|error| format!("{path}: {error}"))?;
        catalog = serde_json::from_str(&contents).map_err(|error| format!("{path}: {error}"))?;
        catalog.as_slice()
    } else {
        harmonics_systems()
    };
    let mut by_source = BTreeMap::new();
    for system in systems {
        for device in &system.config.devices {
            let HarmonicsDeviceKind::Amplifier(amp) = &device.kind else {
                continue;
            };
            if amp.circuit.is_none() || (!selected.is_empty() && !selected.contains(&system.id)) {
                continue;
            }
            let source = circuit_fit_hash(&system.config, &device.id)?;
            let manual = amp
                .approximation
                .as_ref()
                .filter(|fit| fit.circuit_fit.is_none());
            let comparison = serde_json::to_string(&manual).map_err(|error| error.to_string())?;
            by_source
                .entry((source, comparison))
                .or_insert_with(Vec::new)
                .push((system, &device.id));
        }
    }
    if by_source.is_empty() {
        return Err("no matching catalog circuit devices".into());
    }
    let devices: Vec<_> = by_source.into_values().collect();
    let cpus = std::thread::available_parallelism().map_or(1, usize::from);
    let workers = env::var("AUDIVANE_CPUS")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(cpus)
        .clamp(1, cpus)
        .min(devices.len());
    let next = AtomicUsize::new(0);
    let results = std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for _ in 0..workers {
            handles.push(scope.spawn(|| {
                let mut results = Vec::new();
                while let Some(group) = devices.get(next.fetch_add(1, Ordering::Relaxed)) {
                    if !mode.is_empty() {
                        for &(system, id) in group {
                            let result = if mode == "--verify-volume" {
                                verify_device_volume(system, id)?
                            } else {
                                qualify_device_network(system, id, mode == "--refit-network")?
                            };
                            results.push(result);
                        }
                        continue;
                    }
                    let (first, first_id) = group[0];
                    let fitted = fit_device(first, first_id)?;
                    for &(system, id) in &group[1..] {
                        // The isolated measurements match exactly. The
                        // whole graph still needs its own playback check.
                        if check_fit_playback(&system.config, id, &fitted.approximation).is_ok() {
                            results.push(device_report(&system.id, id, &fitted));
                        } else {
                            results.push(device_report(&system.id, id, &fit_device(system, id)?));
                        }
                    }
                    results.push(device_report(&first.id, first_id, &fitted));
                }
                Ok::<_, String>(results)
            }));
        }
        handles
            .into_iter()
            .map(|handle| handle.join().expect("fit worker"))
            .collect::<Result<Vec<_>, _>>()
    })?;
    let mut output: Vec<_> = results.into_iter().flatten().collect();
    output.sort_by(|a, b| {
        (a["system"].as_str(), a["device"].as_str())
            .cmp(&(b["system"].as_str(), b["device"].as_str()))
    });
    println!("{}", json!({ "rate_hz": FIT_RATE_HZ, "devices": output }));
    Ok(())
}

fn qualify_device_network(
    system: &HarmonicsSystem,
    id: &str,
    stock: bool,
) -> Result<Value, String> {
    let device = system
        .config
        .devices
        .iter()
        .find(|device| device.id == id)
        .unwrap();
    let HarmonicsDeviceKind::Amplifier(amp) = &device.kind else {
        unreachable!()
    };
    let approximation = if stock {
        Some(
            amp.approximation
                .as_ref()
                .ok_or_else(|| format!("{}/{id}: no stock fit", system.id))?,
        )
    } else {
        None
    };
    let mut result = qualify_network(&system.config, id, approximation)
        .map_err(|error| format!("{}/{id}: {error}", system.id))?;
    result["system"] = json!(system.id);
    result["device"] = json!(id);
    Ok(result)
}

fn verify_device_volume(system: &HarmonicsSystem, id: &str) -> Result<Value, String> {
    let device = system
        .config
        .devices
        .iter()
        .find(|device| device.id == id)
        .unwrap();
    let HarmonicsDeviceKind::Amplifier(amp) = &device.kind else {
        unreachable!()
    };
    let fit = amp
        .approximation
        .as_ref()
        .ok_or_else(|| format!("{}/{id}: no fit to verify", system.id))?;
    let approximation = verify_fit_volume(&system.config, id, fit)
        .map_err(|error| format!("{}/{id}: {error}", system.id))?;
    Ok(json!({ "system": system.id, "device": id, "approximation": approximation }))
}

fn fit_device(system: &HarmonicsSystem, device: &str) -> Result<CircuitFit, String> {
    let start = Instant::now();
    let result = fit_circuit(&system.config, device, |phase| {
        eprintln!(
            "{}/{device} {phase:?} at {:.2} s",
            system.id,
            start.elapsed().as_secs_f64()
        );
    });
    eprintln!(
        "{}/{device} {:.2} s",
        system.id,
        start.elapsed().as_secs_f64()
    );
    result.map_err(|error| format!("{}/{device}: {error}", system.id))
}

fn device_report(system: &str, device: &str, fit: &CircuitFit) -> Value {
    json!({
        "system": system, "device": device, "approximation": fit.approximation,
        "overdrive_db": fit.overdrive_db, "residuals": residual(fit.residuals),
        "previous": fit.previous.map(residual),
        "circuit_recovery": recovery(fit.circuit_recovery),
        "approximation_recovery": recovery(fit.approximation_recovery),
        "grid": fit.points.iter().map(|point| {
            let tone = |tone: audivane_dsp_core::harmonics::fit::FitTone| json!({
                "settled": tone.settled, "gain_db": tone.gain_db, "thd_db": tone.thd_db,
                "h2_h5": tone.harmonics[..4].iter().map(|h| json!([h.norm(), h.arg().to_degrees()])).collect::<Vec<_>>()
            });
            json!([point.hz, point.level_db, tone(point.circuit), tone(point.approximation)])
        }).collect::<Vec<_>>()
    })
}

fn residual(r: FitResiduals) -> Value {
    json!({
        "response_db": r.response_db, "h2_h5_db": r.h2_h5_db, "h2_h5_deg": r.h2_h5_deg,
        "thd_db": r.thd_db, "thd_trend_db": r.thd_trend_db, "harmonics_compared": r.harmonics_compared
    })
}

fn recovery(r: FitRecovery) -> Value {
    json!({
        "disturbed_gain_db": r.disturbed_gain_db, "output_recovery_ms": r.output_recovery_ms,
        "rail_drop_db": r.rail_drop_db, "rail_attack_ms": r.rail_attack_ms,
        "rail_recovery_ms": r.rail_recovery_ms
    })
}
