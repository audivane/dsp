//! Crossfeed command and binaural summary.

use super::*;

#[derive(Subcommand, Debug)]
pub enum CrossfeedCommand {
    /// Print the current crossfeed setting.
    Show,
    /// Turn crossfeed off.
    Off,
    /// BS2B default preset (700 Hz, 4.5 dB).
    Default,
    /// BS2B Chu Moy preset (700 Hz, 6.0 dB).
    ChuMoy,
    /// BS2B Jan Meier preset (650 Hz, 9.5 dB).
    JanMeier,
    /// Linkwitz-style crossfeed (mono-flat, 0.3 ms interaural delay, -6.0 dB).
    Linkwitz,
    /// No crossfeed: the stage runs for its stereo width alone.
    None,
    /// Measured binaural responses from a SOFA file or a four-path or HeSuVi/Impulcifer
    /// WAV: stereo through four measured responses instead of the filter
    /// model.
    Binaural {
        /// A SOFA file (SimpleFreeFieldHRIR, SingleRoomSRIR or
        /// MultiSpeakerBRIR), a four-channel WAV (LL LR RL RR), or a 14/16-channel HeSuVi/Impulcifer WAV.
        #[arg(long)]
        file: std::path::PathBuf,
        /// The speaker azimuth, each side of the centre (5..=90).
        #[arg(long, default_value_t = 30.0)]
        azimuth_deg: f64,
        /// The speaker elevation (-30..=30).
        #[arg(long, default_value_t = 0.0)]
        elevation_deg: f64,
        /// Left ear trim after width (-12..=12 dB).
        #[arg(long, allow_negative_numbers = true)]
        left_trim_db: Option<f64>,
        /// Right ear trim after width (-12..=12 dB).
        #[arg(long, allow_negative_numbers = true)]
        right_trim_db: Option<f64>,
    },
    /// Custom BS2B parameters.
    Custom {
        /// Low-pass cutoff frequency in Hz (300..=2000).
        #[arg(long)]
        cutoff_hz: f64,
        /// Low-frequency crossfeed attenuation in dB (1..=15).
        #[arg(long)]
        feed_db: f64,
    },
    /// Stereo width: the side (L - R) gain, 0..=2 (0 mono, 1 unchanged,
    /// 1.25 and 1.5 one and two steps wider). The centre is untouched, so
    /// wider is also louder. Presets keep it.
    Width {
        /// Side gain (0..=2).
        width: f64,
        /// `flat` (every frequency) or `above-bass` (side gain 1 in the
        /// bass, the width above the corner).
        #[arg(long, value_enum)]
        shape: Option<WidthShapeArg>,
        /// Corner of the `above-bass` shape in Hz (200..=2000).
        #[arg(long)]
        corner_hz: Option<f64>,
    },
    /// Mono bass: remove the side (L - R) below a corner (12 dB/oct), the
    /// centre untouched. Works with every mode and width; presets keep it.
    MonoBass {
        /// Corner in Hz (40..=300), `on` (the current corner) or `off`.
        #[arg(value_name = "HZ|on|off")]
        value: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum WidthShapeArg {
    Flat,
    AboveBass,
}

impl From<WidthShapeArg> for StereoWidthShape {
    fn from(arg: WidthShapeArg) -> Self {
        match arg {
            WidthShapeArg::Flat => Self::Flat,
            WidthShapeArg::AboveBass => Self::AboveBass,
        }
    }
}

/// Where the crossfeed gain is evaluated: the active graph rate when the
/// engine reports one, else the configured default rate (an estimate, so the
/// summary says which rate it assumes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum XfRate {
    Active(u32),
    Assumed(u32),
}

impl XfRate {
    pub(crate) fn new(graph_rate: Option<u32>, default_rate: u32) -> Self {
        match graph_rate.filter(|&r| r > 0) {
            Some(r) => Self::Active(r),
            None => Self::Assumed(default_rate),
        }
    }

    /// Ask the engine for its graph rate (an error leaves the estimate).
    pub(crate) fn query(client: &mut Client, default_rate: u32) -> Self {
        let graph = client
            .call(Call::Status)
            .ok()
            .and_then(|v| serde_json::from_value::<audivane_protocol::ipc::Status>(v).ok())
            .map(|s| s.graph_rate);
        Self::new(graph, default_rate)
    }
}

/// The binaural file as the config stores it: absolute, resolved from the
/// shell's directory (the daemon reads config paths from its own, which need
/// not be the same). A path that cannot be resolved is kept as given, for the
/// daemon to report.
pub(crate) fn stored_path(path: PathBuf) -> PathBuf {
    std::fs::canonicalize(&path)
        .map(|p| p.into_os_string().into())
        .unwrap_or(path)
}

/// The binaural file a config loads, as the engine would (none for the
/// other modes).
pub(crate) fn load_crossfeed_brir(
    cf: Option<&CrossfeedConfig>,
) -> Result<Option<audivane_dsp_core::stereo::binaural::BinauralSet>, String> {
    let Some(cf) = cf.filter(|c| c.wants_binaural()) else {
        return Ok(None);
    };
    audivane_dsp_brir::load(
        &cf.binaural_path,
        audivane_dsp_brir::Angles {
            azimuth_deg: cf.speaker_azimuth_deg,
            elevation_deg: cf.speaker_elevation_deg,
        },
    )
    .map(Some)
    .map_err(|e| e.to_string())
}

pub(crate) fn summarize_crossfeed(
    cf: Option<&CrossfeedConfig>,
    rate: XfRate,
    brir: Option<&audivane_dsp_core::stereo::binaural::BinauralSet>,
) -> String {
    let Some(cf) = cf else {
        return "off".to_string();
    };
    if !cf.enabled {
        return "off".to_string();
    }
    let (fc, feed) = cf.effective_params();
    // The stage's own level, so the user sees where it went (it varies a
    // little with the rate), and its worst case, which the limiter or the
    // output headroom has to cover.
    let (hz, assumed) = match rate {
        XfRate::Active(r) => (r, String::new()),
        XfRate::Assumed(r) => (r, format!(", assuming {r} Hz")),
    };
    let level = audivane_dsp_core::stereo::crossfeed::Crossfeed::try_new_with(
        cf,
        f64::from(hz),
        2,
        1024,
        brir,
    )
    .map(|stage| {
        // A measured crossfeed's rows are what the convolution
        // guards hold to the boost cap: name the loudest.
        let sine = stage
            .binaural_conv_irs()
            .map(|irs| {
                audivane_dsp_core::convolution::safety::row_gains(&irs, f64::from(hz), 2, 20.0)
            })
            .and_then(|g| {
                g.into_iter().max_by(|a, b| {
                    a.peak_db
                        .partial_cmp(&b.peak_db)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
            })
            .map(|g| {
                format!(
                    ", sine peak {:+.2} dB on {}",
                    g.peak_db,
                    if g.output == 0 { "L" } else { "R" }
                )
            })
            .unwrap_or_default();
        format!(
            ", level {:+.2} dB, worst case {:+.2} dB{sine}{assumed}",
            stage.level_db(),
            stage.peak_gain_db()
        )
    })
    .unwrap_or_default();
    let width = if cf.width_active() {
        let side = if cf.width > 0.0 {
            format!("side {:+.1} dB", 20.0 * cf.width.log10())
        } else {
            "mono".to_string()
        };
        let shape = match cf.width_shape {
            StereoWidthShape::Flat => String::new(),
            StereoWidthShape::AboveBass => format!(" above {:.0} Hz", cf.width_corner_hz),
        };
        format!("width {:.2}: {side}{shape}", cf.width)
    } else {
        String::new()
    };
    let mono_bass = if cf.mono_bass {
        format!("mono bass below {:.0} Hz", cf.mono_bass_hz)
    } else {
        String::new()
    };
    let image = [width, mono_bass]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(", ");
    let level = if image.is_empty() {
        level
    } else {
        format!(", {image}{level}")
    };
    if cf.mode == CrossfeedMode::None {
        return if cf.width_active() || cf.mono_bass {
            format!("no crossfeed ({}", &level[2..]) + ")"
        } else {
            "off (no crossfeed, width 1)".to_string()
        };
    }
    match cf.mode {
        CrossfeedMode::Bs2bDefault => format!("bs2b default ({fc:.0} Hz, {feed:.1} dB{level})"),
        CrossfeedMode::Bs2bChuMoy => format!("bs2b Chu Moy ({fc:.0} Hz, {feed:.1} dB{level})"),
        CrossfeedMode::Bs2bJanMeier => {
            format!("bs2b Jan Meier ({fc:.0} Hz, {feed:.1} dB{level})")
        }
        CrossfeedMode::Bs2bCustom => format!("bs2b custom ({fc:.0} Hz, {feed:.1} dB{level})"),
        CrossfeedMode::Linkwitz => format!("linkwitz ({fc:.1} Hz, {feed:.1} dB{level})"),
        CrossfeedMode::Binaural => {
            let (src, pos) = match brir {
                Some(set) => {
                    let p = |name: &str, who: &audivane_dsp_core::stereo::binaural::BinauralPosition| {
                        format!(
                            "{name} {:+.1}°/{:+.1}° ({:.1}° off, {:.2} m)",
                            who.azimuth_deg, who.elevation_deg, who.distance_deg, who.distance_m
                        )
                    };
                    (
                        format!(
                            "{}; {} taps at {} Hz",
                            set.source,
                            set.irs[0].len(),
                            set.sample_rate
                        ),
                        format!("{}; {}", p("L", &set.left), p("R", &set.right)),
                    )
                }
                None => (
                    "not loaded".to_string(),
                    format!("±{:.1}°", cf.speaker_azimuth_deg),
                ),
            };
            format!(
                "binaural ({src}{assumed}; {pos}; {}; stream {hz} Hz{level}; ear trim L {:+.1} dB, R {:+.1} dB)",
                cf.binaural_path.display(),
                cf.binaural_left_trim_db,
                cf.binaural_right_trim_db,
            )
        }
        CrossfeedMode::None => unreachable!("handled above"),
    }
}

pub(crate) fn crossfeed_dispatch(
    client: &mut Client,
    command: CrossfeedCommand,
    json: bool,
) -> CtlResult<i32> {
    match command {
        CrossfeedCommand::Show => {
            let current: EngineConfig = serde_json::from_value(client.call(Call::GetConfig)?)?;
            if json {
                print_json(&serde_json::to_value(&current.chain.crossfeed)?)?;
            } else {
                let rate = XfRate::query(client, current.rate.default_rate);
                let loaded = load_crossfeed_brir(current.chain.crossfeed.as_ref())
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                println!(
                    "crossfeed: {}",
                    summarize_crossfeed(current.chain.crossfeed.as_ref(), rate, loaded.as_ref())
                );
            }
        }
        CrossfeedCommand::Off => {
            client.call(Call::SetCrossfeed(None))?;
            println!("crossfeed off");
        }
        CrossfeedCommand::Width {
            width,
            shape,
            corner_hz,
        } => {
            let current: EngineConfig = serde_json::from_value(client.call(Call::GetConfig)?)?;
            // With the stage off, width alone (no crossfeed).
            let mut cfg =
                current
                    .chain
                    .crossfeed
                    .filter(|c| c.enabled)
                    .unwrap_or(CrossfeedConfig {
                        mode: CrossfeedMode::None,
                        ..CrossfeedConfig::default()
                    });
            cfg.width = width;
            if let Some(shape) = shape {
                cfg.width_shape = shape.into();
            }
            if let Some(hz) = corner_hz {
                cfg.width_corner_hz = hz;
            }
            client.call(Call::SetCrossfeed(Some(cfg.clone())))?;
            let rate = XfRate::query(client, current.rate.default_rate);
            println!(
                "crossfeed set: {}",
                summarize_crossfeed(Some(&cfg), rate, None)
            );
        }
        CrossfeedCommand::MonoBass { value } => {
            let current: EngineConfig = serde_json::from_value(client.call(Call::GetConfig)?)?;
            // With the stage off, mono bass alone (no crossfeed).
            let mut cfg =
                current
                    .chain
                    .crossfeed
                    .filter(|c| c.enabled)
                    .unwrap_or(CrossfeedConfig {
                        mode: CrossfeedMode::None,
                        ..CrossfeedConfig::default()
                    });
            match value.trim() {
                v if v.eq_ignore_ascii_case("off") => cfg.mono_bass = false,
                v if v.eq_ignore_ascii_case("on") => cfg.mono_bass = true,
                v => match v.parse::<f64>() {
                    Ok(hz) if hz.is_finite() => {
                        cfg.mono_bass = true;
                        cfg.mono_bass_hz = hz;
                    }
                    _ => bail!(
                        "invalid mono bass value {v:?}: expected a corner in Hz (40..=300), `on`, or `off`"
                    ),
                },
            }
            client.call(Call::SetCrossfeed(Some(cfg.clone())))?;
            let rate = XfRate::query(client, current.rate.default_rate);
            println!(
                "crossfeed set: {}",
                summarize_crossfeed(Some(&cfg), rate, None)
            );
        }
        CrossfeedCommand::Binaural {
            file,
            azimuth_deg,
            elevation_deg,
            left_trim_db,
            right_trim_db,
        } => {
            let current: EngineConfig = serde_json::from_value(client.call(Call::GetConfig)?)?;
            let mut cfg = current
                .chain
                .crossfeed
                .filter(|c| c.enabled)
                .unwrap_or_default();
            cfg.enabled = true;
            cfg.mode = CrossfeedMode::Binaural;
            cfg.binaural_path = stored_path(file);
            cfg.speaker_azimuth_deg = azimuth_deg;
            cfg.speaker_elevation_deg = elevation_deg;
            if let Some(db) = left_trim_db {
                cfg.binaural_left_trim_db = db;
            }
            if let Some(db) = right_trim_db {
                cfg.binaural_right_trim_db = db;
            }
            client.call(Call::SetCrossfeed(Some(cfg.clone())))?;
            let rate = XfRate::query(client, current.rate.default_rate);
            match load_crossfeed_brir(Some(&cfg)) {
                Ok(loaded) => println!(
                    "crossfeed set: {}",
                    summarize_crossfeed(Some(&cfg), rate, loaded.as_ref())
                ),
                Err(e) => println!("crossfeed: binaural file not readable: {e}"),
            }
        }
        preset => {
            // Presets keep the width and mono bass already chosen.
            let current: EngineConfig = serde_json::from_value(client.call(Call::GetConfig)?)?;
            let kept = current.chain.crossfeed.unwrap_or_default();
            let (mode, cutoff_hz, feed_db) = match preset {
                CrossfeedCommand::Default => (CrossfeedMode::Bs2bDefault, None, None),
                CrossfeedCommand::ChuMoy => (CrossfeedMode::Bs2bChuMoy, None, None),
                CrossfeedCommand::JanMeier => (CrossfeedMode::Bs2bJanMeier, None, None),
                CrossfeedCommand::Linkwitz => (CrossfeedMode::Linkwitz, None, None),
                CrossfeedCommand::None => (CrossfeedMode::None, None, None),
                CrossfeedCommand::Custom { cutoff_hz, feed_db } => {
                    (CrossfeedMode::Bs2bCustom, Some(cutoff_hz), Some(feed_db))
                }
                CrossfeedCommand::Show
                | CrossfeedCommand::Off
                | CrossfeedCommand::Width { .. }
                | CrossfeedCommand::MonoBass { .. }
                | CrossfeedCommand::Binaural { .. } => unreachable!(),
            };
            let defaults = CrossfeedConfig::default();
            let cfg = CrossfeedConfig {
                enabled: true,
                mode,
                cutoff_hz: cutoff_hz.unwrap_or(defaults.cutoff_hz),
                feed_db: feed_db.unwrap_or(defaults.feed_db),
                width: kept.width,
                width_shape: kept.width_shape,
                width_corner_hz: kept.width_corner_hz,
                mono_bass: kept.mono_bass,
                mono_bass_hz: kept.mono_bass_hz,
                ..CrossfeedConfig::default()
            };
            client.call(Call::SetCrossfeed(Some(cfg.clone())))?;
            let rate = XfRate::query(client, current.rate.default_rate);
            println!(
                "crossfeed set: {}",
                summarize_crossfeed(Some(&cfg), rate, None)
            );
        }
    }
    Ok(0)
}
