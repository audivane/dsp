//! Stem playback: live control, the installed models and their import.

#[cfg(feature = "stems")]
use super::helpers::*;
use super::*;
use audivane_protocol::ipc::{
    StemControl, StemName, StemsConfig, StemsFallback, StemsImport, StemsLayout, StemsPrecision,
    StemsStatus,
};
use std::collections::BTreeMap;
#[cfg(feature = "stems")]
use std::sync::atomic::{AtomicU64, Ordering};

/// The model import running or last finished (one at a time).
#[derive(Default)]
pub(super) struct StemsImports {
    state: Arc<Mutex<Option<StemsImport>>>,
    #[cfg(feature = "stems")]
    next: AtomicU64,
}

impl StemsImports {
    fn get(&self) -> Option<StemsImport> {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// The next import number (from 1, per daemon instance).
    #[cfg(feature = "stems")]
    fn number(&self) -> u64 {
        self.next.fetch_add(1, Ordering::Relaxed) + 1
    }
}

/// The engine's answer when this build has no stem separation compiled in.
fn stems_unavailable() -> RpcError {
    RpcError {
        code: RpcError::BAD_STATE,
        message: "stem models are not available here".into(),
    }
}

/// A `set_stems` request (omitted fields keep their value).
#[derive(Default)]
#[cfg_attr(not(feature = "stems"), allow(dead_code))]
pub(super) struct StemsEdit {
    pub enabled: Option<bool>,
    pub model: Option<String>,
    pub layout: Option<StemsLayout>,
    pub precision: Option<StemsPrecision>,
    pub bank: Option<StemsLayout>,
    pub controls: Option<BTreeMap<StemName, StemControl>>,
    pub reset: Option<bool>,
    pub residual: Option<StemControl>,
    pub fallback: Option<StemsFallback>,
    /// Load again a model that failed, that the runtime guard turned off
    /// or that the crash marker held back (not saved).
    pub retry: bool,
}

#[cfg_attr(not(feature = "stems"), allow(dead_code))]
impl StemsEdit {
    /// `cfg` with the edit applied.
    pub(super) fn apply_to(self, cfg: &StemsConfig) -> StemsConfig {
        let mut next = cfg.clone();
        if let Some(v) = self.enabled {
            next.enabled = v;
        }
        if let Some(m) = self.model {
            // An empty id chooses no model.
            next.model = (!m.is_empty()).then_some(m);
        }
        if let Some(l) = self.layout {
            next.layout = l;
        }
        if let Some(p) = self.precision {
            next.precision = p;
        }
        let bank = self.bank.unwrap_or(next.layout);
        if self.reset == Some(true) {
            next.bank_mut(bank).clear();
        }
        if let Some(controls) = self.controls {
            let b = next.bank_mut(bank);
            for (stem, c) in controls {
                // Neutral controls are not stored (a bypassed compressor
                // is).
                if c.is_unset() {
                    b.remove(&stem);
                } else {
                    b.insert(stem, c);
                }
            }
        }
        if let Some(r) = self.residual {
            next.residual = (!r.is_unset()).then_some(r);
        }
        if let Some(f) = self.fallback {
            next.fallback = f;
        }
        next
    }
}

impl Service {
    /// Live stem control without rebuilding the DSP chain: loading,
    /// switching and retiring the stage run in the background. Persisted
    /// like varispeed. Only `retry` (or turning on, or another model, layout
    /// or precision) loads again a stage that failed, that the runtime
    /// guard turned off or that the crash marker held back; mix edits
    /// leave it off.
    #[cfg(feature = "stems")]
    pub(super) fn set_stems(&self, edit: StemsEdit) -> Result<Value, RpcError> {
        let _mutation = self.lock_mutation();
        let mut next = self.config();
        let retry = edit.retry;
        next.stems = edit.apply_to(&next.stems);
        config::validate_stems(&next.stems).map_err(invalid_params)?;
        if next.stems.enabled && next.stems.model.is_none() {
            return Err(invalid_params("choose a stem model before enabling stems"));
        }
        self.engine
            .set_stems(next.stems.clone(), retry)
            .map_err(engine_error)?;
        {
            let mut guard = self.lock_config();
            guard.stems = next.stems.clone();
        }
        self.note_config_change();
        self.persist(&next)?;
        to_value(&self.stems_status(&next))
    }

    #[cfg(not(feature = "stems"))]
    pub(super) fn set_stems(&self, _edit: StemsEdit) -> Result<Value, RpcError> {
        Err(stems_unavailable())
    }

    pub(super) fn stems_status(&self, cfg: &EngineConfig) -> StemsStatus {
        let mut s = self.engine.stems_status().unwrap_or_else(|| StemsStatus {
            enabled: cfg.stems.enabled,
            model: cfg.stems.model.clone(),
            layout: cfg.stems.layout,
            ..StemsStatus::default()
        });
        s.import = self.stems_imports.get();
        s
    }

    #[cfg(feature = "stems")]
    fn stems_models(&self) -> Result<audivane_stems::catalog::Models, RpcError> {
        self.engine.stems_models().ok_or_else(stems_unavailable)
    }

    #[cfg(feature = "stems")]
    fn stems_root(&self) -> Result<std::path::PathBuf, RpcError> {
        self.stems_models()?.user.ok_or_else(|| RpcError {
            code: RpcError::BAD_STATE,
            message: "stem models cannot be imported here (no data folder)".into(),
        })
    }

    /// The bundled model (if this installation has one), then the imports.
    #[cfg(feature = "stems")]
    pub(super) fn list_stems_models(&self) -> Result<Value, RpcError> {
        to_value(&self.stems_models()?.list())
    }

    #[cfg(not(feature = "stems"))]
    pub(super) fn list_stems_models(&self) -> Result<Value, RpcError> {
        Err(stems_unavailable())
    }

    /// Check the one-import slot and the memory gate, then take the slot,
    /// all under the state lock: a running import answers "already running"
    /// before the memory check, and no second import can slip in beside it.
    #[cfg(feature = "stems")]
    pub(super) fn reserve_import_slot(&self, src: &std::path::Path) -> Result<u64, RpcError> {
        let mut g = self
            .stems_imports
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if matches!(*g, Some(StemsImport::Running { .. })) {
            return Err(RpcError {
                code: RpcError::BAD_STATE,
                message: "a model import is already running".into(),
            });
        }
        // Refuse a model whose import and loaded footprint would not fit the
        // machine before taking the slot or reading any graph.
        audivane_stems::import::check_memory(src).map_err(|message| RpcError {
            code: RpcError::BAD_STATE,
            message,
        })?;
        let n = self.stems_imports.number();
        *g = Some(StemsImport::Running {
            n,
            step: "starting".into(),
        });
        Ok(n)
    }

    /// Copy and install the model in `path` in the background (its status
    /// is `Status.stems.import`). Nothing in the folder runs: the graphs
    /// are read with bounded parsing and their interface checked; the
    /// model plays at once and the stage's runtime guard stops it if it
    /// fails or falls behind.
    #[cfg(feature = "stems")]
    pub(super) fn import_stems_model(&self, path: &str) -> Result<Value, RpcError> {
        let root = self.stems_root()?;
        let src = std::path::PathBuf::from(path);
        if !src.is_absolute() {
            return Err(invalid_params("the model folder must be an absolute path"));
        }
        if !src.is_dir() {
            return Err(invalid_params("the model folder does not exist"));
        }
        let state = Arc::clone(&self.stems_imports.state);
        let n = self.reserve_import_slot(&src)?;
        let worker_state = Arc::clone(&state);
        let spawned = std::thread::Builder::new()
            .name("stems-import".into())
            .spawn(move || {
                let progress = |step: &str| {
                    *worker_state.lock().unwrap_or_else(|e| e.into_inner()) =
                        Some(StemsImport::Running {
                            n,
                            step: step.into(),
                        });
                };
                let res = std::fs::create_dir_all(&root)
                    .map_err(|e| format!("cannot create the models folder: {e}"))
                    .and_then(|()| {
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            audivane_stems::import::import_dir(&src, &root, &progress)
                        }))
                        .unwrap_or_else(|_| Err("the import failed unexpectedly".into()))
                    });
                let done = match res {
                    Ok(m) => {
                        log::info!("stems: imported model {}", m.id);
                        StemsImport::Done { n, id: m.id }
                    }
                    Err(error) => {
                        log::warn!("stems: import failed: {error}");
                        StemsImport::Failed { n, error }
                    }
                };
                *worker_state.lock().unwrap_or_else(|e| e.into_inner()) = Some(done);
            });
        if let Err(e) = spawned {
            *state.lock().unwrap_or_else(|e| e.into_inner()) = Some(StemsImport::Failed {
                n,
                error: format!("cannot start the import: {e}"),
            });
        }
        Ok(serde_json::json!({ "import": n }))
    }

    #[cfg(not(feature = "stems"))]
    pub(super) fn import_stems_model(&self, _path: &str) -> Result<Value, RpcError> {
        Err(stems_unavailable())
    }

    #[cfg(feature = "stems")]
    pub(super) fn remove_stems_model(&self, id: &str) -> Result<Value, RpcError> {
        let _mutation = self.lock_mutation();
        let models = self.stems_models()?;
        if audivane_stems::bundled::is_bundled_id(id) {
            return Err(RpcError {
                code: RpcError::BAD_STATE,
                message: "the bundled model is part of the app and cannot be removed".into(),
            });
        }
        if self.config().stems.model.as_deref() == Some(id) {
            return Err(RpcError {
                code: RpcError::BAD_STATE,
                message: "the model is selected; choose another or none first".into(),
            });
        }
        models.remove(id).map_err(invalid_params)?;
        Ok(Value::Null)
    }

    #[cfg(not(feature = "stems"))]
    pub(super) fn remove_stems_model(&self, _id: &str) -> Result<Value, RpcError> {
        Err(stems_unavailable())
    }
}
