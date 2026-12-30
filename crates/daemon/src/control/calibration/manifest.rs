//! Bundle manifest parsing and impulse response validation.

use super::lead;
use audivane_protocol::ipc::{
    CalibrationConfig, CalibrationFollower, CalibrationRestore, EngineConfig,
};
use audivane_protocol::{ConvolutionConfig, MatrixEntry};
use serde::Deserialize;
use std::path::{Path, PathBuf};

/// The manifest versions this daemon reads.
pub const BUNDLE_VERSION: u32 = 1;
/// The largest manifest read, bytes.
const MAX_MANIFEST_BYTES: u64 = 1 << 20;
/// The longest label, characters.
const MAX_LABEL: usize = 128;

/// A bundle manifest as the room calibration tool writes it.
#[derive(Deserialize, Debug)]
struct Manifest {
    bundle_version: u32,
    label: String,
    design_rate_hz: u32,
    #[serde(default)]
    notes: Option<String>,
    devices: Vec<ManifestDevice>,
}

#[derive(Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Role {
    Master,
    Follower,
}

#[derive(Deserialize, Debug)]
struct ManifestDevice {
    role: Role,
    #[serde(default)]
    device: Option<String>,
    #[serde(default)]
    gain_db: f64,
    #[serde(default)]
    trim_ms: f64,
    matrix: Vec<ManifestEntry>,
}

#[derive(Deserialize, Debug)]
struct ManifestEntry {
    #[serde(rename = "in")]
    input: usize,
    #[serde(rename = "out")]
    output: usize,
    /// The IR file, relative to the manifest (or absolute).
    ir: PathBuf,
    /// Which channel of the WAV (0-based); left out, the file must be mono.
    #[serde(default)]
    channel: Option<usize>,
    #[serde(default)]
    gain_db: f64,
}

/// A bundle read and checked: the calibration to install (restore fields
/// still empty) and notes for the reply.
#[derive(Debug, Clone)]
pub struct Loaded {
    pub calibration: CalibrationConfig,
    pub notes: Vec<String>,
}

/// Read and check the manifest at `path` against `cfg` (the main device,
/// the channels): its shape, every IR file (present, a WAV, the channel it
/// names), the trims. The engine checks the rest when the edit applies (the
/// filters, the boost cap and the CPU admission per device).
pub fn read(path: &str, cfg: &EngineConfig, channels: usize) -> Result<Loaded, String> {
    let mut bundle = read_checked(path, cfg, channels)?;
    lead::prepare(&mut bundle.calibration)?;
    Ok(bundle)
}

pub(super) fn read_checked(
    path: &str,
    cfg: &EngineConfig,
    channels: usize,
) -> Result<Loaded, String> {
    let path = Path::new(path.trim());
    if path.as_os_str().is_empty() {
        return Err("path is empty".into());
    }
    let path = std::path::absolute(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let meta = std::fs::metadata(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    if meta.len() > MAX_MANIFEST_BYTES {
        return Err(format!(
            "{}: larger than {} KiB; not a bundle manifest",
            path.display(),
            MAX_MANIFEST_BYTES >> 10
        ));
    }
    let text = crate::control::uploads::regular_file(&path)
        .and_then(std::io::read_to_string)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let m: Manifest =
        serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    let dir = path.parent().unwrap_or(Path::new("/")).to_path_buf();
    check(m, path, &dir, cfg, channels)
}

fn check(
    m: Manifest,
    path: PathBuf,
    dir: &Path,
    cfg: &EngineConfig,
    channels: usize,
) -> Result<Loaded, String> {
    if m.bundle_version != BUNDLE_VERSION {
        return Err(format!(
            "bundle_version {} is not supported (this daemon reads {BUNDLE_VERSION})",
            m.bundle_version
        ));
    }
    let label = m.label.trim().to_string();
    if label.is_empty() || label.chars().count() > MAX_LABEL || label.chars().any(char::is_control)
    {
        return Err(format!(
            "label must be 1 to {MAX_LABEL} characters, without control characters"
        ));
    }
    if !(8_000..=audivane_protocol::MAX_OUTPUT_RATE).contains(&m.design_rate_hz) {
        return Err(format!(
            "design_rate_hz {} is out of range",
            m.design_rate_hz
        ));
    }
    if m.devices.is_empty() {
        return Err("devices is empty".into());
    }
    let mut notes = Vec::new();
    let mut master = None;
    let mut followers: Vec<CalibrationFollower> = Vec::new();
    for (i, d) in m.devices.iter().enumerate() {
        let at = format!("devices[{i}]");
        if !d.gain_db.is_finite() || !(-60.0..=24.0).contains(&d.gain_db) {
            return Err(format!(
                "{at}.gain_db must be between -60 and 24 dB (got {})",
                d.gain_db
            ));
        }
        if d.matrix.is_empty() {
            return Err(format!("{at}.matrix is empty"));
        }
        let mut entries = Vec::with_capacity(d.matrix.len());
        for (j, e) in d.matrix.iter().enumerate() {
            let at = format!("{at}.matrix[{j}]");
            entries.push(entry(e, dir, channels, &at)?);
        }
        for (j, e) in entries.iter().enumerate() {
            if entries[..j]
                .iter()
                .any(|f| (f.input, f.output) == (e.input, e.output))
            {
                return Err(format!(
                    "{at}.matrix[{j}]: in {} out {} is listed twice",
                    e.input, e.output
                ));
            }
        }
        let item = ConvolutionConfig {
            name: Some(format!("Room calibration: {label}")),
            enabled: true,
            ir_path: PathBuf::new(),
            gain_db: d.gain_db,
            matrix: Some(entries),
            calibration: true,
            ir_lead: None,
        };
        match d.role {
            Role::Master => {
                if master.is_some() {
                    return Err(format!("{at}: a second master part"));
                }
                if d.trim_ms != 0.0 {
                    return Err(format!(
                        "{at}.trim_ms must be 0 on the master (it is the reference: put the \
                         relative delays in the followers' trim_ms or in the IRs)"
                    ));
                }
                if let Some(dev) = d.device.as_deref().map(str::trim)
                    && !dev.is_empty()
                    && dev != "master"
                    && dev != cfg.device
                {
                    notes.push(format!(
                        "the bundle's master is {dev}; it plays on the main device, {}",
                        cfg.device
                    ));
                }
                master = Some(item);
            }
            Role::Follower => {
                let Some(dev) = d.device.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
                    return Err(format!(
                        "{at}.device is missing (a follower names its device)"
                    ));
                };
                if followers.iter().any(|f| f.device == dev) {
                    return Err(format!("{at}.device {dev} is listed twice"));
                }
                let max = crate::engine::follower::MAX_TRIM_MS;
                if !d.trim_ms.is_finite() || d.trim_ms.abs() > max {
                    return Err(format!(
                        "{at}.trim_ms must be between -{max} and {max} ms (got {})",
                        d.trim_ms
                    ));
                }
                followers.push(CalibrationFollower {
                    device: dev.to_string(),
                    manifest_device: Some(dev.to_string()),
                    item,
                    trim_ms: d.trim_ms,
                    manifest_gain_db: None,
                    restore: CalibrationRestore::default(),
                    removed: None,
                    follow_on_rejoin: false,
                });
            }
        }
    }
    Ok(Loaded {
        calibration: CalibrationConfig {
            path,
            label,
            design_rate_hz: m.design_rate_hz,
            enabled: true,
            notes: m.notes.filter(|n| !n.trim().is_empty()),
            master,
            master_manifest_gain_db: None,
            followers,
        },
        notes,
    })
}

/// One matrix entry: its IR resolved against the manifest's folder and
/// checked (a WAV with the channel it names).
fn entry(e: &ManifestEntry, dir: &Path, channels: usize, at: &str) -> Result<MatrixEntry, String> {
    if e.input >= channels || e.output >= channels {
        return Err(format!(
            "{at}: in {} out {}: the engine plays {channels} channels (0 to {})",
            e.input,
            e.output,
            channels - 1
        ));
    }
    if !e.gain_db.is_finite() || !(-60.0..=24.0).contains(&e.gain_db) {
        return Err(format!(
            "{at}.gain_db must be between -60 and 24 dB (got {})",
            e.gain_db
        ));
    }
    if e.ir.as_os_str().is_empty() {
        return Err(format!("{at}.ir is empty"));
    }
    let ir = if e.ir.is_absolute() {
        e.ir.clone()
    } else {
        dir.join(&e.ir)
    };
    let wav = crate::control::uploads::regular_file(&ir)
        .map_err(hound::Error::from)
        .and_then(|file| hound::WavReader::new(std::io::BufReader::new(file)))
        .map_err(|err| format!("{at}.ir {}: {err}", ir.display()))?;
    let ch = usize::from(wav.spec().channels);
    match e.channel {
        Some(c) if c >= ch => {
            return Err(format!(
                "{at}.channel {c}: {} has {ch} channel{}",
                ir.display(),
                if ch == 1 { "" } else { "s" }
            ));
        }
        None if ch != 1 => {
            return Err(format!(
                "{at}: {} has {ch} channels: name one with `channel`",
                ir.display()
            ));
        }
        _ => {}
    }
    Ok(MatrixEntry {
        input: e.input,
        output: e.output,
        ir_path: ir,
        channel: e.channel,
        gain_db: e.gain_db,
        ir_digest: None,
    })
}

/// Every IR file `c` names opens as a WAV.
pub fn ir_files_readable(c: &ConvolutionConfig) -> Result<(), String> {
    let mut paths: Vec<&Path> = Vec::new();
    if !c.ir_path.as_os_str().is_empty() {
        paths.push(&c.ir_path);
    }
    for e in c.matrix.iter().flatten() {
        paths.push(&e.ir_path);
    }
    for p in paths {
        crate::control::uploads::regular_file(p)
            .map_err(hound::Error::from)
            .and_then(|file| hound::WavReader::new(std::io::BufReader::new(file)))
            .map_err(|e| format!("{}: {e}", p.display()))?;
    }
    Ok(())
}

/// The loaded calibration's IR files are all readable (`Err`: the first
/// that is not).
pub fn check_files(cal: &CalibrationConfig) -> Result<(), String> {
    for c in cal.master.iter().chain(
        cal.followers
            .iter()
            .filter(|p| p.removed.is_none())
            .map(|p| &p.item),
    ) {
        ir_files_readable(c)?;
    }
    Ok(())
}

/// Same file and routing references, independent of stored source digests.
pub(super) fn same_matrix(a: &ConvolutionConfig, b: &ConvolutionConfig) -> bool {
    match (&a.matrix, &b.matrix) {
        (Some(a), Some(b)) => {
            a.len() == b.len()
                && a.iter().zip(b).all(|(a, b)| {
                    a.ir_path == b.ir_path
                        && a.channel == b.channel
                        && a.input == b.input
                        && a.output == b.output
                        && a.gain_db == b.gain_db
                })
        }
        _ => false,
    }
}
