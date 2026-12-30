//! Stand-in engine after startup fails. The daemon still answers on its
//! socket, so clients can show why nothing plays and let the user fix it.
//!
//! The binary watches for an available device or a repaired startup file
//! and then restarts itself with the real engine.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use audivane_protocol::ipc::{
    AbSide, AbStatus, EngineConfig, EngineState, Meters, RpcError, SelfTestResult,
};

use crate::api::{Engine, EngineError, EngineSnapshot};

use super::ir::ProfileFile;

/// A startup error, with the failed profile file when applicable.
#[derive(Debug)]
pub struct StartFailure {
    pub error: EngineError,
    pub(super) failed_profile: Option<ProfileFile>,
}

impl From<EngineError> for StartFailure {
    fn from(error: EngineError) -> Self {
        Self {
            error,
            failed_profile: None,
        }
    }
}

#[derive(Clone)]
struct WaitingConfig {
    cfg: EngineConfig,
    speaker_preview: Option<AbStatus>,
}

pub struct WaitingEngine {
    config: Mutex<WaitingConfig>,
    /// Configs are validated as the running engine validates them (the
    /// convolution guards on both sides, the followers' chains), at the
    /// default rate: a config accepted while waiting is one the engine
    /// would accept.
    ir_cache: Mutex<super::ir::IrCache>,
    conv_warnings: Mutex<Vec<audivane_protocol::ipc::ConvWarning>>,
    /// Device the engine failed on, and why.
    start_device: String,
    reason: String,
    failed_profile: Option<ProfileFile>,
    config_validated: AtomicBool,
}

impl WaitingEngine {
    /// `reason` is the user-facing error shown in `status.error`.
    pub fn new(config: EngineConfig, reason: String) -> Self {
        Self {
            start_device: config.device.clone(),
            config: Mutex::new(WaitingConfig {
                cfg: config,
                speaker_preview: None,
            }),
            ir_cache: Mutex::new(super::ir::IrCache::new()),
            conv_warnings: Mutex::new(Vec::new()),
            reason,
            failed_profile: None,
            config_validated: AtomicBool::new(false),
        }
    }

    pub fn after_start_failure(config: EngineConfig, present: bool, failure: StartFailure) -> Self {
        let reason = start_error_text(&config.device, present, &failure.error.message);
        Self {
            failed_profile: failure.failed_profile,
            ..Self::new(config, reason)
        }
    }

    /// A validated edit or a change to the file can clear the startup failure.
    pub fn retry_profile(&self) -> bool {
        self.failed_profile
            .as_ref()
            .is_some_and(|file| self.config_validated.load(Ordering::Acquire) || file.changed())
    }

    /// The device of the latest applied config.
    pub fn device(&self) -> String {
        self.lock().cfg.device.clone()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, WaitingConfig> {
        self.config.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Why nothing plays: the start-up error, or, after the user picked
    /// another device that is not there either, that one is missing.
    fn reason(&self) -> String {
        let device = self.device();
        if device == self.start_device {
            self.reason.clone()
        } else {
            start_error_text(&device, false, "")
        }
    }

    fn not_running(&self) -> EngineError {
        EngineError::new(RpcError::BAD_STATE, self.reason())
    }
}

/// The waiting engine's reason where the OS has no output driver yet
/// ([`super::HAS_OUTPUT_DRIVER`]).
pub const NO_ENGINE_TEXT: &str = "No audio engine on this platform yet. Settings, presets and \
     filters can be edited; nothing plays.";

/// User-facing text for an engine that could not start on `device`.
fn start_error_text(device: &str, present: bool, err: &str) -> String {
    if present {
        format!("Cannot open output device {device}: {err}")
    } else {
        format!(
            "Output device {device} not found. Plug it in or pick another output in the \
             device list; the engine starts as soon as it is available."
        )
    }
}

impl Engine for WaitingEngine {
    // Browsing, importing and removing models only need the filesystem.
    // Playback stays unavailable until the real engine starts.
    #[cfg(all(feature = "stems", not(target_os = "wasi")))]
    fn stems_models(&self) -> Option<audivane_stems::catalog::Models> {
        Some(audivane_stems::catalog::Models::discover(
            audivane_platform::paths::data_dir().as_deref(),
        ))
    }

    fn load_conv(
        &self,
        convs: &[audivane_protocol::ConvolutionConfig],
        rate: u32,
    ) -> Result<Vec<audivane_dsp_core::convolution::matrix::LoadedConv>, EngineError> {
        let mut cache = self.ir_cache.lock().unwrap_or_else(|e| e.into_inner());
        super::load_conv_items(convs, &mut cache, rate)
    }

    fn apply(&self, cfg: &EngineConfig) -> Result<(), EngineError> {
        let (warnings, speaker_preview) = {
            let mut cache = self.ir_cache.lock().unwrap_or_else(|e| e.into_inner());
            let rate = cfg.rate.default_rate.max(8_000);
            let warnings = super::validate_engine_config(cfg, &mut cache, rate)?;
            // Validation already prepared the profiles. Save the estimate with
            // this exact config, never read a file during a status poll.
            let preview = if cfg.dsp_enabled && cfg.ab.is_some() && super::speaker::any_active(cfg)
            {
                super::estimate_ab_gains(cfg, rate, None, &mut cache)
                    .ok()
                    .map(|g| super::shared::ab_status(AbSide::A, g))
            } else {
                None
            };
            (warnings, preview)
        };
        *self.conv_warnings.lock().unwrap_or_else(|e| e.into_inner()) = warnings;
        *self.lock() = WaitingConfig {
            cfg: cfg.clone(),
            speaker_preview,
        };
        self.config_validated.store(true, Ordering::Release);
        Ok(())
    }

    fn conv_warnings(&self) -> Vec<audivane_protocol::ipc::ConvWarning> {
        self.conv_warnings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn ab_select(&self, _side: AbSide, _crossfade_ms: f64) -> Result<AbStatus, EngineError> {
        Err(self.not_running())
    }

    fn snapshot(&self) -> EngineSnapshot {
        let WaitingConfig {
            cfg,
            speaker_preview,
        } = self.lock().clone();
        EngineSnapshot {
            state: EngineState::Error,
            device: cfg.device.clone(),
            error: Some(self.reason()),
            format: None,
            graph_rate: cfg.rate.default_rate,
            output_rate: 0,
            ratio: audivane_protocol::RateRatio::ONE,
            quantum: audivane_protocol::scaled_quantum(cfg.quantum, cfg.rate.default_rate),
            latency_ms: 0.0,
            filter_latency_ms: 0.0,
            alsa_buffer: None,
            fractional_bridges: [None; 2],
            conv_latency_ms: 0.0,
            xruns: 0,
            dsp_load: 0.0,
            dsp_active: false,
            active_sink: None,
            ab: speaker_preview,
            load_calibration: [None, None],
            load_calibration_held_generation: None,
            volume: None,
            dsp_node: None,
            direct_node: None,
            frames_out: 0,
            chain_generation: 0,
            chain_swap_seq: 0,
            gaps: Default::default(),
            device_caps: None,
            effective_rates: Vec::new(),
            direct_rates: Vec::new(),
            playable_rates: Vec::new(),
            effective_default_rate: None,
            dither_bits: None,
            dither_bits_b: None,
            bypass_resampler: None,
            rt_load_max: 0.0,
            varispeed: None,
            waiting_for_device: false,
        }
    }

    fn set_varispeed(
        &self,
        cfg: audivane_protocol::ipc::VarispeedConfig,
    ) -> Result<(), EngineError> {
        self.lock().cfg.varispeed = cfg;
        Ok(())
    }

    fn meters(&self) -> Meters {
        Meters {
            peak_db: Vec::new(),
            rms_db: Vec::new(),
            clipped: 0,
            clipped_ch: Vec::new(),
            circuit: None,
            input_peak_db: Vec::new(),
            chain_peak_db: Vec::new(),
            xruns: 0,
            dsp_load: 0.0,
            limiter: None,
        }
    }

    fn selftest(&self) -> Result<SelfTestResult, EngineError> {
        Err(self.not_running())
    }

    fn release_device(&self) -> Result<(), EngineError> {
        Ok(())
    }

    fn acquire_device(&self) -> Result<(), EngineError> {
        Err(self.not_running())
    }

    fn shutdown(&self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(all(feature = "stems", not(target_os = "wasi")))]
    #[test]
    fn waiting_keeps_the_model_catalog_without_starting_stems() {
        let engine = WaitingEngine::new(EngineConfig::default(), "no output".into());
        let catalog = engine.stems_models().expect("offline catalog");
        assert_eq!(
            catalog.user,
            audivane_platform::paths::data_dir().map(|dir| dir.join("stems"))
        );
        assert!(engine.stems_status().is_none());
    }

    #[test]
    fn a_failed_crossfeed_load_retries_after_a_repair() {
        use audivane_protocol::{CrossfeedConfig, CrossfeedMode};
        use std::path::Path;

        fn write_brir(path: &Path) {
            let spec = hound::WavSpec {
                channels: 14,
                sample_rate: 48_000,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            };
            let mut wav = hound::WavWriter::create(path, spec).unwrap();
            // HeSuVi front-left to left ear and front-right to right ear.
            for channel in 0..14 {
                wav.write_sample(if matches!(channel, 0 | 7) {
                    1_000_i16
                } else {
                    0
                })
                .unwrap();
            }
            wav.finalize().unwrap();
        }

        let dir =
            std::env::temp_dir().join(format!("audivane-waiting-brir-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let missing = dir.join("missing.wav");
        let mut cfg = EngineConfig {
            device: "hw:CARD=USB,DEV=0".into(),
            ..EngineConfig::default()
        };
        cfg.chain.crossfeed = Some(CrossfeedConfig {
            mode: CrossfeedMode::Binaural,
            binaural_path: missing.clone(),
            ..CrossfeedConfig::default()
        });
        let start_waiting = |cfg: &EngineConfig| {
            let failure = super::super::RealEngine::start_with_recovery(cfg)
                .err()
                .expect("missing measured crossfeed must stop startup");
            assert!(failure.error.message.contains("could not open the file"));
            let reason = start_error_text(&cfg.device, true, &failure.error.message);
            let waiting = WaitingEngine::after_start_failure(cfg.clone(), true, failure);
            assert_eq!(waiting.snapshot().error, Some(reason));
            waiting
        };

        let restored = start_waiting(&cfg);
        assert!(!restored.retry_profile());
        assert!(restored.apply(&cfg).is_err());
        assert!(!restored.retry_profile());

        let disabled = start_waiting(&cfg);
        let mut edited = cfg.clone();
        edited.chain.crossfeed.as_mut().unwrap().enabled = false;
        disabled.apply(&edited).unwrap();
        assert!(disabled.retry_profile());

        let replaced = start_waiting(&cfg);
        let replacement = dir.join("replacement.wav");
        write_brir(&replacement);
        edited.chain.crossfeed = Some(CrossfeedConfig {
            binaural_path: replacement,
            ..cfg.chain.crossfeed.clone().unwrap()
        });
        replaced.apply(&edited).unwrap();
        assert!(replaced.retry_profile());
        assert!(!restored.retry_profile());

        write_brir(&missing);
        assert!(restored.retry_profile());
        restored.apply(&cfg).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A side B over the boost cap is refused while the engine waits for its
    /// device, as when it runs; and the master's own build (a rate change)
    /// holds both sides' exact IRs at that rate to the cap.
    #[test]
    fn a_boost_over_the_cap_is_refused_while_waiting_and_on_a_rebuild() {
        use audivane_protocol::ipc::{AbB, AbConfig};
        let dir = std::env::temp_dir().join(format!("audivane-waiting-cap-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ir = |name: &str, peak: f32| {
            let p = dir.join(name);
            let spec = hound::WavSpec {
                channels: 1,
                sample_rate: 48_000,
                bits_per_sample: 32,
                sample_format: hound::SampleFormat::Float,
            };
            let mut w = hound::WavWriter::create(&p, spec).unwrap();
            for i in 0..64 {
                w.write_sample(if i == 0 { peak } else { 0.0 }).unwrap();
            }
            w.finalize().unwrap();
            p
        };
        let conv = |path: std::path::PathBuf| audivane_protocol::ConvolutionConfig {
            name: None,
            enabled: true,
            ir_path: path,
            gain_db: 0.0,
            matrix: None,
            calibration: false,
            ir_lead: None,
        };
        let mut cfg = EngineConfig {
            device: "hw:CARD=PCH,DEV=0".into(),
            ..EngineConfig::default()
        };
        cfg.chain.convolution = vec![conv(ir("ok.wav", 1.0))];
        let engine = WaitingEngine::new(cfg.clone(), "missing".into());
        engine.apply(&cfg).unwrap();
        // +18 dB on side B.
        let mut loud = cfg.chain.clone();
        loud.convolution = vec![conv(ir("loud.wav", 7.94))];
        let mut with_b = cfg.clone();
        with_b.ab = Some(AbConfig {
            chain_b: loud.clone(),
            ..AbConfig::new(AbB::Chain(Box::new(loud)))
        });
        let e = engine.apply(&with_b).unwrap_err();
        assert!(
            e.message.contains("A/B side B") && e.message.contains("cap"),
            "{}",
            e.message
        );
        assert_eq!(engine.lock().cfg.ab, None, "kept the accepted config");
        // The master's build at another rate refuses it too (the fallback
        // then drops the convolution).
        let mut cache = super::super::ir::IrCache::new();
        let e = super::super::build_active_chain(
            &with_b,
            &mut cache,
            96_000,
            audivane_protocol::RateRatio::ONE,
            AbSide::A,
        )
        .err()
        .expect("refused");
        assert!(
            e.message.contains("A/B side B") && e.message.contains("cap"),
            "{}",
            e.message
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
