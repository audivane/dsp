//! Stage parameter checks that do not need an active device or rate ladder.

use crate::control::config::MAX_BANDS;
use audivane_protocol::ipc::{VOLUME_MAX_DB, VOLUME_MIN_DB};
use audivane_protocol::{
    BINAURAL_AZIMUTH_MAX_DEG, BINAURAL_AZIMUTH_MIN_DEG, BINAURAL_ELEVATION_MAX_DEG,
    BINAURAL_ELEVATION_MIN_DEG, CROSSFEED_CUTOFF_MAX_HZ, CROSSFEED_CUTOFF_MIN_HZ,
    CROSSFEED_FEED_MAX_DB, CROSSFEED_FEED_MIN_DB, CrossfeedConfig, HarmonicsConfig,
    MONO_BASS_MAX_HZ, MONO_BASS_MIN_HZ, PitchConfig, STEREO_WIDTH_CORNER_MAX_HZ,
    STEREO_WIDTH_CORNER_MIN_HZ, STEREO_WIDTH_MAX, STEREO_WIDTH_MIN, TILT_MAX_HZ, TILT_MIN_HZ,
    TiltConfig, TiltPivot,
};

/// Validate varispeed parameters (`speed` and `ramp_ms`). Small quanta stay
/// allowed: the scheduler caps the speed range to what the negotiated period and
/// quantum sustain.
pub fn validate_varispeed(v: &audivane_protocol::ipc::VarispeedConfig) -> Result<(), String> {
    use audivane_dsp_core::time::varispeed::{MAX_RAMP_MS, MAX_SPEED, MIN_SPEED};
    if !v.speed.is_finite() || !(MIN_SPEED..=MAX_SPEED).contains(&v.speed) {
        return Err(format!(
            "varispeed.speed must be between {MIN_SPEED} and {MAX_SPEED} (got {})",
            v.speed
        ));
    }
    if !v.ramp_ms.is_finite() || !(0.0..=MAX_RAMP_MS).contains(&v.ramp_ms) {
        return Err(format!(
            "varispeed.ramp_ms must be between 0 and {MAX_RAMP_MS} ms (got {})",
            v.ramp_ms
        ));
    }
    Ok(())
}

/// Stem band frequencies accepted, Hz (inside every supported rate's band).
pub const STEMS_BAND_MIN_HZ: f64 = 20.0;
pub const STEMS_BAND_MAX_HZ: f64 = 20_000.0;
/// Stem band Q accepted.
pub const STEMS_BAND_Q_MIN: f64 = 0.1;
pub const STEMS_BAND_Q_MAX: f64 = 10.0;

/// The model id check without the stems crate (`audivane_stems::manifest::check_id`).
#[cfg(not(feature = "stems"))]
fn check_model_id(id: &str) -> Result<(), String> {
    let ok = !id.is_empty()
        && id.len() <= 64
        && !id.starts_with('.')
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b));
    if ok {
        Ok(())
    } else {
        Err(format!("invalid model id {id:?}"))
    }
}

/// Validate stem playback settings: the model id's form, and each bank's
/// stems, levels and bands. The model itself is checked when it loads.
pub fn validate_stems(s: &audivane_protocol::ipc::StemsConfig) -> Result<(), String> {
    use audivane_protocol::ipc::{
        STEMS_EQ_MAX_BANDS, STEMS_EQ_MAX_GAIN_DB, STEMS_GAIN_MAX_DB, STEMS_GAIN_MIN_DB, StemsLayout,
    };
    if let Some(id) = &s.model {
        #[cfg(feature = "stems")]
        audivane_stems::manifest::check_id(id).map_err(|e| format!("stems.model: {e}"))?;
        #[cfg(not(feature = "stems"))]
        check_model_id(id).map_err(|e| format!("stems.model: {e}"))?;
    }
    if let Some(r) = &s.residual {
        if !r.gain_db.is_finite() || !(STEMS_GAIN_MIN_DB..=STEMS_GAIN_MAX_DB).contains(&r.gain_db) {
            return Err(format!(
                "stems.residual.gain_db must be between {STEMS_GAIN_MIN_DB} and {STEMS_GAIN_MAX_DB} dB (got {})",
                r.gain_db
            ));
        }
        if !r.eq.is_empty() || r.stereo.is_some() || r.dynamics.is_some() {
            return Err("stems.residual takes gain and mute only".into());
        }
    }
    for layout in [StemsLayout::Four, StemsLayout::Six] {
        let name = match layout {
            StemsLayout::Four => "four",
            StemsLayout::Six => "six",
        };
        for (stem, c) in s.bank(layout) {
            let at = format!("stems.{name}.{}", stem.as_str());
            if !layout.stems().contains(stem) {
                return Err(format!("{at}: not a stem of the {name}-stem layout"));
            }
            if !c.gain_db.is_finite()
                || !(STEMS_GAIN_MIN_DB..=STEMS_GAIN_MAX_DB).contains(&c.gain_db)
            {
                return Err(format!(
                    "{at}.gain_db must be between {STEMS_GAIN_MIN_DB} and {STEMS_GAIN_MAX_DB} dB (got {})",
                    c.gain_db
                ));
            }
            if c.eq.len() > STEMS_EQ_MAX_BANDS {
                return Err(format!(
                    "{at}.eq: {} bands is more than the {STEMS_EQ_MAX_BANDS} supported",
                    c.eq.len()
                ));
            }
            for (i, b) in c.eq.iter().enumerate() {
                if !b.freq_hz.is_finite()
                    || !(STEMS_BAND_MIN_HZ..=STEMS_BAND_MAX_HZ).contains(&b.freq_hz)
                {
                    return Err(format!(
                        "{at}.eq[{i}].freq_hz must be between {STEMS_BAND_MIN_HZ} and {STEMS_BAND_MAX_HZ} Hz (got {})",
                        b.freq_hz
                    ));
                }
                if !b.q.is_finite() || !(STEMS_BAND_Q_MIN..=STEMS_BAND_Q_MAX).contains(&b.q) {
                    return Err(format!(
                        "{at}.eq[{i}].q must be between {STEMS_BAND_Q_MIN} and {STEMS_BAND_Q_MAX} (got {})",
                        b.q
                    ));
                }
                if !b.gain_db.is_finite() || b.gain_db.abs() > STEMS_EQ_MAX_GAIN_DB {
                    return Err(format!(
                        "{at}.eq[{i}].gain_db must be between -{STEMS_EQ_MAX_GAIN_DB} and {STEMS_EQ_MAX_GAIN_DB} dB (got {})",
                        b.gain_db
                    ));
                }
            }
            if let Some(st) = &c.stereo {
                validate_stem_stereo(&at, st)?;
            }
            if let Some(d) = &c.dynamics {
                validate_stem_dynamics(&at, d)?;
            }
        }
    }
    Ok(())
}

/// A stem's stereo controls (`{at}.stereo`), within the chain stage's
/// width and corner ranges.
fn validate_stem_stereo(at: &str, st: &audivane_protocol::ipc::StemStereo) -> Result<(), String> {
    use audivane_protocol::ipc::{STEMS_PAN_MAX, STEMS_PAN_MIN};
    use audivane_protocol::{
        STEREO_WIDTH_CORNER_MAX_HZ, STEREO_WIDTH_CORNER_MIN_HZ, STEREO_WIDTH_MAX, STEREO_WIDTH_MIN,
    };
    let check = |field: &str, v: f64, lo: f64, hi: f64, unit: &str| {
        if v.is_finite() && (lo..=hi).contains(&v) {
            Ok(())
        } else {
            Err(format!(
                "{at}.stereo.{field} must be between {lo} and {hi}{unit} (got {v})"
            ))
        }
    };
    check("width", st.width, STEREO_WIDTH_MIN, STEREO_WIDTH_MAX, "")?;
    check(
        "width_corner_hz",
        st.width_corner_hz,
        STEREO_WIDTH_CORNER_MIN_HZ,
        STEREO_WIDTH_CORNER_MAX_HZ,
        " Hz",
    )?;
    check("pan", st.pan, STEMS_PAN_MIN, STEMS_PAN_MAX, "")
}

/// A stem's compressor (`{at}.dynamics`). Checked when off too, so
/// turning it on cannot fail.
fn validate_stem_dynamics(
    at: &str,
    d: &audivane_protocol::ipc::StemDynamics,
) -> Result<(), String> {
    use audivane_protocol::ipc::{
        STEMS_DYN_ATTACK_MAX_MS, STEMS_DYN_ATTACK_MIN_MS, STEMS_DYN_KNEE_MAX_DB,
        STEMS_DYN_MAKEUP_MAX_DB, STEMS_DYN_RATIO_MAX, STEMS_DYN_RATIO_MIN,
        STEMS_DYN_RELEASE_MAX_MS, STEMS_DYN_RELEASE_MIN_MS, STEMS_DYN_THRESHOLD_MAX_DB,
        STEMS_DYN_THRESHOLD_MIN_DB,
    };
    let check = |field: &str, v: f64, lo: f64, hi: f64, unit: &str| {
        if v.is_finite() && (lo..=hi).contains(&v) {
            Ok(())
        } else {
            Err(format!(
                "{at}.dynamics.{field} must be between {lo} and {hi}{unit} (got {v})"
            ))
        }
    };
    check(
        "threshold_db",
        d.threshold_db,
        STEMS_DYN_THRESHOLD_MIN_DB,
        STEMS_DYN_THRESHOLD_MAX_DB,
        " dB",
    )?;
    check(
        "ratio",
        d.ratio,
        STEMS_DYN_RATIO_MIN,
        STEMS_DYN_RATIO_MAX,
        "",
    )?;
    check(
        "attack_ms",
        d.attack_ms,
        STEMS_DYN_ATTACK_MIN_MS,
        STEMS_DYN_ATTACK_MAX_MS,
        " ms",
    )?;
    check(
        "release_ms",
        d.release_ms,
        STEMS_DYN_RELEASE_MIN_MS,
        STEMS_DYN_RELEASE_MAX_MS,
        " ms",
    )?;
    check("knee_db", d.knee_db, 0.0, STEMS_DYN_KNEE_MAX_DB, " dB")?;
    check(
        "makeup_db",
        d.makeup_db,
        0.0,
        STEMS_DYN_MAKEUP_MAX_DB,
        " dB",
    )
}

/// Fastest guard rise accepted, dB per second.
pub const GUARD_RISE_MAX_DB_PER_S: f64 = 1000.0;

pub(super) fn validate_volume_extras(
    v: &audivane_protocol::ipc::VolumeConfig,
) -> Result<(), String> {
    let in_range = |name: &str, value: Option<f64>, lo: f64, hi: f64| match value {
        Some(x) if !x.is_finite() || !(lo..=hi).contains(&x) => {
            Err(format!("{name} must be between {lo} and {hi} dB (got {x})"))
        }
        _ => Ok(()),
    };
    in_range(
        "volume.max_volume_db",
        v.max_volume_db,
        VOLUME_MIN_DB,
        VOLUME_MAX_DB,
    )?;
    in_range(
        "volume.guard.stream_max_db",
        v.guard.stream_max_db,
        VOLUME_MIN_DB,
        VOLUME_MAX_DB,
    )?;
    let rise = v.guard.max_rise_db_per_s;
    if !rise.is_finite() || !(0.0..=GUARD_RISE_MAX_DB_PER_S).contains(&rise) {
        return Err(format!(
            "volume.guard.max_rise_db_per_s must be between 0 and {GUARD_RISE_MAX_DB_PER_S} (got {rise})"
        ));
    }
    Ok(())
}

pub(super) fn validate_eq_channel(
    prefix: &str,
    preamp_db: f64,
    bands: &[audivane_protocol::Band],
) -> Result<(), String> {
    if !preamp_db.is_finite() {
        return Err(format!("{prefix}.preamp_db must be finite"));
    }
    if !(-120.0..=60.0).contains(&preamp_db) {
        return Err(format!(
            "{prefix}.preamp_db must be between -120 and 60 dB (got {preamp_db})"
        ));
    }
    if bands.len() > MAX_BANDS {
        return Err(format!(
            "{prefix}.bands: {} bands is more than the {MAX_BANDS} supported",
            bands.len()
        ));
    }
    for (i, band) in bands.iter().enumerate() {
        if !band.freq_hz.is_finite() || band.freq_hz <= 0.0 || band.freq_hz >= 1_536_000.0 {
            return Err(format!(
                "{prefix}.bands[{i}].freq_hz must be between 0 and 1536000 Hz (got {})",
                band.freq_hz
            ));
        }
        if !band.q.is_finite() || band.q <= 0.0 {
            return Err(format!(
                "{prefix}.bands[{i}].q must be greater than 0 (got {})",
                band.q
            ));
        }
        if !band.gain_db.is_finite() || !(-120.0..=120.0).contains(&band.gain_db) {
            return Err(format!(
                "{prefix}.bands[{i}].gain_db must be between -120 and 120 dB (got {})",
                band.gain_db
            ));
        }
    }
    Ok(())
}

pub(super) fn validate_eq_tilt(prefix: &str, tilt: &TiltConfig) -> Result<(), String> {
    if !(TILT_MIN_HZ..=TILT_MAX_HZ).contains(&tilt.start_hz) {
        return Err(format!(
            "{prefix}.start_hz must be between {TILT_MIN_HZ} and {TILT_MAX_HZ} Hz (got {})",
            tilt.start_hz
        ));
    }
    if !tilt.end_hz.is_finite() || tilt.end_hz <= tilt.start_hz || tilt.end_hz > TILT_MAX_HZ {
        return Err(format!(
            "{prefix}.end_hz must be between {} and {TILT_MAX_HZ} Hz (got {})",
            tilt.start_hz, tilt.end_hz
        ));
    }
    if (tilt.end_hz / tilt.start_hz).log2() < 1.0 / 6.0 {
        return Err(format!("{prefix}: band must span at least 1/6 octave"));
    }
    // These are rate-independent limits. The engine and chain builder also
    // validate the effective band against the actual graph rate.
    match (tilt.slope_db_per_oct, tilt.total_db) {
        (Some(s), None) if s.is_finite() => {
            if s.abs() > 6.0 {
                return Err(format!(
                    "{prefix}.slope_db_per_oct must be between -6 and 6 dB/oct (got {s})"
                ));
            }
        }
        (None, Some(t)) if t.is_finite() => {
            if t.abs() > 24.0 {
                return Err(format!(
                    "{prefix}.total_db must be between -24 and 24 dB (got {t})"
                ));
            }
        }
        (Some(_), Some(_)) | (None, None) => {
            return Err(format!(
                "{prefix}: specify exactly one of slope_db_per_oct or total_db"
            ));
        }
        _ => {
            return Err(format!(
                "{prefix}: slope_db_per_oct / total_db must be finite"
            ));
        }
    }
    if let Some(slope) = tilt.effective_slope_db_per_oct()
        && slope.abs() > 6.0 + 1e-9
    {
        return Err(format!(
            "{prefix}: effective slope {slope:.3} dB/oct exceeds +/-6 dB/oct"
        ));
    }
    if let Some(total) = tilt.effective_total_db()
        && total.abs() > 24.0 + 1e-9
    {
        return Err(format!(
            "{prefix}: effective total {total:.3} dB exceeds +/-24 dB"
        ));
    }
    if let TiltPivot::Hz(hz) = tilt.pivot
        && (!hz.is_finite() || hz < tilt.start_hz || hz > tilt.end_hz)
    {
        return Err(format!(
            "{prefix}.pivot_hz must be between {} and {} Hz (got {hz})",
            tilt.start_hz, tilt.end_hz
        ));
    }
    Ok(())
}

/// Validate a pitch-shift configuration.
pub fn validate_pitch(field: &str, pitch: &PitchConfig) -> Result<(), String> {
    if !pitch.cents.is_finite() || !(-1200.0..=1200.0).contains(&pitch.cents) {
        return Err(format!(
            "{field}.cents must be finite and in -1200..=1200 (got {})",
            pitch.cents
        ));
    }
    if let Some(st) = pitch.semitones
        && (!st.is_finite() || !(-12.0..=12.0).contains(&st))
    {
        return Err(format!(
            "{field}.semitones must be finite and in -12..=12 (got {st})"
        ));
    }
    match (pitch.reference_hz, pitch.target_hz) {
        (Some(r), Some(t)) => {
            if !r.is_finite() || r <= 0.0 {
                return Err(format!("{field}.reference_hz must be finite and > 0"));
            }
            if !t.is_finite() || t <= 0.0 {
                return Err(format!("{field}.target_hz must be finite and > 0"));
            }
            let derived = pitch.effective_cents();
            if !(-1200.0..=1200.0).contains(&derived) {
                return Err(format!(
                    "{field} derived shift ({derived:.2} cents) must be in -1200..=1200"
                ));
            }
        }
        (None, None) => {}
        _ => {
            return Err(format!(
                "{field}.reference_hz and {field}.target_hz must both be set"
            ));
        }
    }
    let count = usize::from(pitch.cents != 0.0)
        + usize::from(pitch.semitones.is_some())
        + usize::from(pitch.reference_hz.is_some());
    if count > 1 {
        return Err(format!(
            "{field}: specify at most one of cents, semitones, or reference_hz/target_hz"
        ));
    }
    Ok(())
}

/// Validate crossfeed parameters.
pub fn validate_crossfeed(field: &str, cf: &CrossfeedConfig) -> Result<(), String> {
    if !cf.cutoff_hz.is_finite()
        || !(CROSSFEED_CUTOFF_MIN_HZ..=CROSSFEED_CUTOFF_MAX_HZ).contains(&cf.cutoff_hz)
    {
        return Err(format!(
            "{field}.cutoff_hz must be between {CROSSFEED_CUTOFF_MIN_HZ} and {CROSSFEED_CUTOFF_MAX_HZ} Hz (got {})",
            cf.cutoff_hz
        ));
    }
    if !cf.feed_db.is_finite()
        || !(CROSSFEED_FEED_MIN_DB..=CROSSFEED_FEED_MAX_DB).contains(&cf.feed_db)
    {
        return Err(format!(
            "{field}.feed_db must be between {CROSSFEED_FEED_MIN_DB} and {CROSSFEED_FEED_MAX_DB} dB (got {})",
            cf.feed_db
        ));
    }
    if !cf.width.is_finite() || !(STEREO_WIDTH_MIN..=STEREO_WIDTH_MAX).contains(&cf.width) {
        return Err(format!(
            "{field}.width must be between {STEREO_WIDTH_MIN} and {STEREO_WIDTH_MAX} (got {})",
            cf.width
        ));
    }
    if !cf.width_corner_hz.is_finite()
        || !(STEREO_WIDTH_CORNER_MIN_HZ..=STEREO_WIDTH_CORNER_MAX_HZ).contains(&cf.width_corner_hz)
    {
        return Err(format!(
            "{field}.width_corner_hz must be between {STEREO_WIDTH_CORNER_MIN_HZ} and {STEREO_WIDTH_CORNER_MAX_HZ} Hz (got {})",
            cf.width_corner_hz
        ));
    }
    if !cf.mono_bass_hz.is_finite()
        || !(MONO_BASS_MIN_HZ..=MONO_BASS_MAX_HZ).contains(&cf.mono_bass_hz)
    {
        return Err(format!(
            "{field}.mono_bass_hz must be between {MONO_BASS_MIN_HZ} and {MONO_BASS_MAX_HZ} Hz (got {})",
            cf.mono_bass_hz
        ));
    }
    if !cf.speaker_azimuth_deg.is_finite()
        || !(BINAURAL_AZIMUTH_MIN_DEG..=BINAURAL_AZIMUTH_MAX_DEG).contains(&cf.speaker_azimuth_deg)
    {
        return Err(format!(
            "{field}.speaker_azimuth_deg must be between {BINAURAL_AZIMUTH_MIN_DEG} and {BINAURAL_AZIMUTH_MAX_DEG} degrees (got {})",
            cf.speaker_azimuth_deg
        ));
    }
    if !cf.speaker_elevation_deg.is_finite()
        || !(BINAURAL_ELEVATION_MIN_DEG..=BINAURAL_ELEVATION_MAX_DEG)
            .contains(&cf.speaker_elevation_deg)
    {
        return Err(format!(
            "{field}.speaker_elevation_deg must be between {BINAURAL_ELEVATION_MIN_DEG} and {BINAURAL_ELEVATION_MAX_DEG} degrees (got {})",
            cf.speaker_elevation_deg
        ));
    }
    use audivane_protocol::{BINAURAL_TRIM_MAX_DB, BINAURAL_TRIM_MIN_DB};
    for (name, db) in cf.binaural_trim_fields() {
        if !(BINAURAL_TRIM_MIN_DB..=BINAURAL_TRIM_MAX_DB).contains(&db) {
            return Err(format!(
                "{field}.{name} must be between {BINAURAL_TRIM_MIN_DB} and {BINAURAL_TRIM_MAX_DB} dB (got {db})"
            ));
        }
    }
    if cf.mode == audivane_protocol::CrossfeedMode::Binaural {
        if cf.binaural_path.as_os_str().is_empty() {
            return Err(format!(
                "{field}.binaural_path must name a SOFA or HeSuVi/Impulcifer WAV file for the binaural mode"
            ));
        }
        if let Ok(meta) = std::fs::metadata(&cf.binaural_path)
            && !meta.is_file()
        {
            return Err(format!("{field}.binaural_path must name a regular file"));
        }
    }
    Ok(())
}

/// Validate the Harmonics wiring and all of its fitted implementations.
/// A custom circuit passes when its deck builds: presets may store it.
pub fn validate_harmonics(field: &str, h: &HarmonicsConfig) -> Result<(), String> {
    audivane_dsp_core::harmonics::validate_wiring(h).map_err(|e| format!("{field}: {e}"))
}

/// [`validate_harmonics`] for a chain that plays: every custom circuit it
/// plays is admitted at every solver rate it can land on, into the load
/// it drives (kept verdicts after the dispatch preflight, [`preflight`]),
/// or the chain is refused with the gate's diagnostic.
pub fn validate_live_harmonics(field: &str, h: &HarmonicsConfig) -> Result<(), String> {
    validate_harmonics(field, h)?;
    audivane_dsp_core::harmonics::check_custom_admissions(h).map_err(|e| format!("{field}: {e}"))
}
