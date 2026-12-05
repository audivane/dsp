//! One offline Harmonics fit at a time, independent of playback and edits.

use super::helpers::{invalid_params, to_value};
use super::*;
use audivane_dsp_core::harmonics::fit::{check_fit_playback, circuit_fit_hash, fit_circuit_until};
use audivane_protocol::ipc::{HarmonicsFitPhase, HarmonicsFitStatus};
use audivane_protocol::{HarmonicsAmplifier, HarmonicsApproximation, HarmonicsDeviceKind};
use std::collections::{BTreeMap, VecDeque};

const RETAINED_FITS: usize = 4;

#[derive(Default)]
pub(super) struct FitJobs {
    next: AtomicU64,
    entries: Mutex<VecDeque<FitJob>>,
}

#[derive(Clone)]
struct FitJob {
    id: String,
    device_id: String,
    previous: Option<HarmonicsApproximation>,
    status: Arc<Mutex<HarmonicsFitStatus>>,
    cancelled: Arc<AtomicBool>,
}

impl FitJob {
    fn cancel(&self) {
        let mut status = self.status.lock().unwrap_or_else(|err| err.into_inner());
        self.cancelled.store(true, Ordering::Relaxed);
        *status = HarmonicsFitStatus::Failed {
            message: "The Harmonics fit was cancelled.".into(),
        };
    }
}

fn amplifier<'a>(wiring: &'a HarmonicsConfig, id: &str) -> Option<(usize, &'a HarmonicsAmplifier)> {
    wiring
        .devices
        .iter()
        .enumerate()
        .find_map(|(index, device)| match &device.kind {
            HarmonicsDeviceKind::Amplifier(amp) if device.id == id => Some((index, amp.as_ref())),
            _ => None,
        })
}

fn changed_source() -> RpcError {
    RpcError {
        code: RpcError::BAD_STATE,
        message: "The circuit, its load, or its approximation changed during the fit. Fit again to use the current settings.".into(),
    }
}

impl Service {
    pub(super) fn harmonics_fit_sources(&self, wiring: HarmonicsConfig) -> Result<Value, RpcError> {
        wiring.validate().map_err(invalid_params)?;
        let mut hashes = BTreeMap::new();
        for device in &wiring.devices {
            if matches!(&device.kind, HarmonicsDeviceKind::Amplifier(amp) if amp.circuit.is_some())
            {
                let hash = circuit_fit_hash(&wiring, &device.id).map_err(invalid_params)?;
                hashes.insert(&device.id, hash);
            }
        }
        to_value(&hashes)
    }

    pub(super) fn start_harmonics_fit(
        &self,
        wiring: HarmonicsConfig,
        device_id: String,
    ) -> Result<Value, RpcError> {
        circuit_fit_hash(&wiring, &device_id).map_err(invalid_params)?;
        let previous = amplifier(&wiring, &device_id)
            .expect("validated amplifier")
            .1
            .approximation
            .clone();
        let jobs = &self.harmonics_fits;
        let mut entries = jobs.entries.lock().unwrap_or_else(|err| err.into_inner());
        let job = format!(
            "{}-{}",
            self.instance,
            jobs.next.fetch_add(1, Ordering::Relaxed)
        );
        let status = Arc::new(Mutex::new(HarmonicsFitStatus::Running {
            phase: HarmonicsFitPhase::Reference,
        }));
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancelled = Arc::clone(&cancelled);
        let worker_status = Arc::clone(&status);
        let worker_device = device_id.clone();
        std::thread::Builder::new()
            .name("avdsp-harmonics-fit".into())
            .spawn(move || {
                let cancelled = || worker_cancelled.load(Ordering::Relaxed);
                let publish = |next| {
                    let mut status = worker_status.lock().unwrap_or_else(|err| err.into_inner());
                    if !cancelled() {
                        *status = next;
                    }
                };
                let fit = std::panic::catch_unwind(|| {
                    fit_circuit_until(
                        &wiring,
                        &worker_device,
                        |phase| publish(HarmonicsFitStatus::Running { phase }),
                        cancelled,
                    )
                });
                publish(match fit {
                    Ok(Ok(fit)) => HarmonicsFitStatus::Complete {
                        approximation: Box::new(fit.approximation),
                        residuals: fit.residuals,
                    },
                    Ok(Err(message)) => HarmonicsFitStatus::Failed { message },
                    Err(_) => HarmonicsFitStatus::Failed {
                        message: "The Harmonics fitter stopped unexpectedly.".into(),
                    },
                });
            })
            .map_err(|error| RpcError {
                code: RpcError::INTERNAL,
                message: format!("Could not start the Harmonics fitter: {error}"),
            })?;
        if let Some(old) = entries.back() {
            old.cancel();
        }
        entries.push_back(FitJob {
            id: job.clone(),
            device_id,
            previous,
            status,
            cancelled,
        });
        if entries.len() > RETAINED_FITS {
            entries.pop_front();
        }
        to_value(&job)
    }

    fn find_harmonics_fit(&self, id: &str) -> Result<FitJob, RpcError> {
        self.harmonics_fits
            .entries
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .iter()
            .find(|job| job.id == id)
            .cloned()
            .ok_or_else(|| invalid_params("Unknown Harmonics fit job."))
    }

    #[cfg(test)]
    pub(super) fn complete_harmonics_fit_for_test(
        &self,
        id: &str,
        approximation: HarmonicsApproximation,
    ) {
        let job = self.find_harmonics_fit(id).unwrap();
        let mut status = job.status.lock().unwrap_or_else(|err| err.into_inner());
        job.cancelled.store(true, Ordering::Relaxed);
        *status = HarmonicsFitStatus::Complete {
            approximation: Box::new(approximation),
            residuals: Default::default(),
        };
    }

    pub(super) fn poll_harmonics_fit(&self, id: &str) -> Result<Value, RpcError> {
        let job = self.find_harmonics_fit(id)?;
        to_value(&*job.status.lock().unwrap_or_else(|err| err.into_inner()))
    }

    pub(super) fn cancel_harmonics_fit(&self, id: &str) -> Result<Value, RpcError> {
        self.find_harmonics_fit(id)?.cancel();
        Ok(Value::Null)
    }

    pub(super) fn apply_harmonics_fit(&self, id: &str) -> Result<Value, RpcError> {
        let job = self.find_harmonics_fit(id)?;
        let _mutation = self.lock_mutation();
        let status = job.status.lock().unwrap_or_else(|err| err.into_inner());
        let HarmonicsFitStatus::Complete { approximation, .. } = &*status else {
            return Err(RpcError {
                code: RpcError::BAD_STATE,
                message: "The fit is not complete.".into(),
            });
        };
        let mut wiring = self.config().chain.harmonics.ok_or_else(changed_source)?;
        let source = circuit_fit_hash(&wiring, &job.device_id).map_err(|_| changed_source())?;
        let (index, current) = amplifier(&wiring, &job.device_id).ok_or_else(changed_source)?;
        if approximation
            .circuit_fit
            .as_ref()
            .is_none_or(|fit| fit.source_hash != source)
        {
            return Err(changed_source());
        }
        if current.approximation.as_ref() == Some(approximation.as_ref()) {
            return Ok(Value::Null);
        }
        if current.approximation != job.previous {
            return Err(changed_source());
        }
        check_fit_playback(&wiring, &job.device_id, approximation).map_err(|error| RpcError {
            code: RpcError::BAD_STATE,
            message: format!("The fit exceeds the current graph's playback limits. Fit again to use the current settings. {error}"),
        })?;
        let HarmonicsDeviceKind::Amplifier(amp) = &mut wiring.devices[index].kind else {
            unreachable!("guarded fit amplifier");
        };
        amp.approximation = Some(approximation.as_ref().clone());
        self.edit_locked(|config| config.chain.harmonics = Some(wiring), None)?;
        Ok(Value::Null)
    }
}
