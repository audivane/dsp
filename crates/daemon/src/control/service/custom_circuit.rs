//! Custom circuit import: deck text to a checked draft, off the control
//! thread and the mutation lock (the slow-call lane runs it).

use super::helpers::{invalid_params, to_value};
use super::*;
use audivane_dsp_core::harmonics::circuit::custom;
use audivane_protocol::output_stage::DEFAULT_LOAD;
use audivane_protocol::{CircuitSolverRate, LoadRef};

/// The output rate a draft resolves its tier against when the call names
/// none and the engine has none, Hz.
const DRAFT_OUTPUT_RATE: u32 = 48_000;

/// The cancel flags of the imports running now. Shutdown sets them all, so
/// draining dispatches does not wait out an import's gate deadline.
#[derive(Default)]
pub(super) struct CustomImports(pub(super) Mutex<Vec<Arc<AtomicBool>>>);

impl CustomImports {
    fn lock(&self) -> MutexGuard<'_, Vec<Arc<AtomicBool>>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Track `cancel` until the returned guard drops.
    pub(super) fn register(&self, cancel: &Arc<AtomicBool>) -> Registered<'_> {
        self.lock().push(Arc::clone(cancel));
        Registered {
            imports: self,
            cancel: Arc::clone(cancel),
        }
    }

    /// Cancel every running import.
    pub(super) fn cancel_all(&self) {
        for cancel in self.lock().iter() {
            cancel.store(true, Ordering::Relaxed);
        }
    }
}

pub(super) struct Registered<'a> {
    imports: &'a CustomImports,
    cancel: Arc<AtomicBool>,
}

impl Drop for Registered<'_> {
    fn drop(&mut self) {
        self.imports
            .lock()
            .retain(|c| !Arc::ptr_eq(c, &self.cancel));
    }
}

impl Service {
    /// [`Call::HarmonicsCustomImport`]: parse, build and gate. Reads only
    /// the engine's output rate; nothing changes. Setting `cancel` (a newer
    /// import on the same connection) or shutting down stops the gate and
    /// answers `SUPERSEDED` or `BAD_STATE`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn import_custom_circuit(
        &self,
        text: &str,
        tier: Option<CircuitSolverRate>,
        output_rate: Option<u32>,
        load: Option<LoadRef>,
        quick_fit: bool,
        expert: Option<audivane_protocol::CustomCircuitExpert>,
        cancel: &Arc<AtomicBool>,
    ) -> Result<Value, RpcError> {
        let _registered = self.custom_imports.register(cancel);
        let closing = || self.gate.lock().unwrap_or_else(|e| e.into_inner()).closing;
        // Shutdown may have begun after this dispatch was admitted and
        // before the flag was registered.
        if closing() {
            cancel.store(true, Ordering::Relaxed);
        }
        let output = output_rate.unwrap_or_else(|| match self.engine.snapshot().output_rate {
            0 => DRAFT_OUTPUT_RATE,
            rate => rate,
        });
        let reply = if let Some(policy) = expert {
            if cfg!(target_arch = "wasm32") {
                return Err(invalid_params(
                    "Expert circuit checks require the desktop engine.",
                ));
            }
            if quick_fit {
                return Err(invalid_params(
                    "Quick fit and Expert playback are separate requests.",
                ));
            }
            let cfg = self.config();
            if !cfg.custom_circuit_expert {
                return Err(invalid_params(
                    "Enable Expert circuits on this machine before checking.",
                ));
            }
            let checked = custom::import::import_with(
                text,
                custom::solver_rate(f64::from(output), tier.unwrap_or_default()),
                |level| custom::terminal_load(&load.unwrap_or_else(|| default_load(level))),
                cancel,
                Some(policy),
            );
            let mut reply = checked.to_wire();
            reply.limits = custom::import::wire_size(custom::Size::EXPERT);
            #[cfg(not(target_arch = "wasm32"))]
            if let custom::Gate::Ready(ready) = &checked.gate {
                use std::hash::{Hash, Hasher};
                let mut context = std::collections::hash_map::DefaultHasher::new();
                cfg.device.hash(&mut context);
                cfg.channel_workers.hash(&mut context);
                format!("{:?}", cfg.chain).hash(&mut context);
                let snap = self.engine.snapshot();
                let graph_rate = if snap.graph_rate > 0 {
                    snap.graph_rate
                } else {
                    cfg.rate.default_rate
                };
                let frames = if snap.quantum > 0 {
                    snap.quantum
                } else {
                    audivane_protocol::scaled_quantum(cfg.quantum, graph_rate)
                };
                output.hash(&mut context);
                match custom::machine::probe(
                    ready,
                    frames as usize,
                    graph_rate,
                    context.finish(),
                    cancel,
                ) {
                    Ok(report) => reply.machine_check = Some(report),
                    Err(reason) if !cancel.load(Ordering::Relaxed) => {
                        return Err(invalid_params(reason));
                    }
                    Err(_) => {}
                }
            }
            reply
        } else if quick_fit {
            custom::import::quick_draft(
                text,
                |level| load.unwrap_or_else(|| default_load(level)),
                cancel,
            )
        } else {
            draft(text, tier.unwrap_or_default(), output, load, cancel).to_wire()
        };
        if cancel.load(Ordering::Relaxed) {
            return Err(if closing() {
                RpcError {
                    code: RpcError::BAD_STATE,
                    message: "daemon is shutting down".into(),
                }
            } else {
                RpcError {
                    code: RpcError::SUPERSEDED,
                    message: "superseded by a newer harmonics_custom_import request".into(),
                }
            });
        }
        to_value(&reply)
    }
}

/// The checked draft of `text` at `tier` for an `output` Hz DAC, driving
/// `load` (by default 100 kOhm on a line output, the default speaker
/// archetype on a speaker output). Setting `cancel` stops the gate.
pub(crate) fn draft(
    text: &str,
    tier: CircuitSolverRate,
    output: u32,
    load: Option<LoadRef>,
    cancel: &AtomicBool,
) -> custom::Draft {
    let rate = custom::solver_rate(f64::from(output), tier);
    custom::import(
        text,
        rate,
        |level| {
            let load = load.unwrap_or_else(|| default_load(level));
            custom::terminal_load(&load)
        },
        cancel,
    )
}

fn default_load(level: custom::OutputLevel) -> LoadRef {
    match level {
        custom::OutputLevel::Line => LoadRef::Resistor { ohm: 100e3 },
        custom::OutputLevel::Speaker => LoadRef::Archetype {
            id: DEFAULT_LOAD.into(),
        },
    }
}
