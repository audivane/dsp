//! Read-only models next to the engine. Each SHA256SUMS selects
//! either an ONNX package or the fixed native tensor pair. Nothing is copied.

use crate::import;
use crate::manifest::{FileEntry, Manifest, Stage1, check_rel_path};
use crate::model::sha256_hex;
use crate::safe_fs;
use crate::tensor;
use audivane_protocol::ipc::{STEMS_MANIFEST_SCHEMA, StemName, StemsLayout};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

/// The bundled model's ID (stable across app versions, so a selection
/// survives an update that ships new weights).
pub const BUNDLED_ID: &str = "bundled-stems";
/// The second native model in a multi-model installation.
pub const MEDIUM_ID: &str = "bundled-stems-medium";
/// Optional third native model with additional look-ahead.
pub const QUALITY_ID: &str = "bundled-stems-quality";
/// IDs reserved for bundled models: imports never use them.
pub const BUNDLED_PREFIX: &str = "bundled-";
/// The checksum list every bundled file must appear in.
pub const SUMS_FILE: &str = "SHA256SUMS";
/// Overrides where the bundled model is looked for (development, tests).
pub const DIR_ENV: &str = "AUDIVANE_STEMS_BUNDLED_DIR";
/// The bundled model's display name.
pub const NAME: &str = "Audivane Stems";
const NOTICE: &str = "Bundled with Audivane DSP: four or six stems (guitar and piano split \
     from other). Separation runs on this computer. Model \
     architecture: StemgenRT (MIT licence, see the third-party notices).";
pub(crate) const DIRECTORY: &str = "model.json";
pub(crate) const PAYLOAD: &str = "weights.bin";
const MAX_SMALL_FILE: u64 = 4 << 20;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Slot {
    Flat,
    Small,
    Medium,
    Quality,
}

impl Slot {
    pub(crate) fn id(self) -> &'static str {
        match self {
            Self::Flat | Self::Small => BUNDLED_ID,
            Self::Medium => MEDIUM_ID,
            Self::Quality => QUALITY_ID,
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Flat => NAME,
            Self::Small => "Audivane Stems 1.0 Small",
            Self::Medium => "Audivane Stems 1.0 Medium",
            Self::Quality => "Audivane Stems 1.0 Quality",
        }
    }

    fn variant(architecture: Option<&str>) -> Result<Self, String> {
        match architecture {
            None => Ok(Self::Flat),
            Some("R48BZS") => Ok(Self::Small),
            Some("R48BZ") => Ok(Self::Medium),
            Some("R48B") => Ok(Self::Quality),
            Some(other) => Err(format!("unknown native architecture {other}")),
        }
    }

    fn alignment(self) -> u32 {
        match self {
            Self::Quality => tensor::QUALITY_ALIGNMENT as u32,
            _ => tensor::HOP as u32,
        }
    }

    // Keep slot folders inside safe_fs's checked relative paths, including
    // on a later load from a cached manifest. A flat root can have any name.
    fn files(self) -> [&'static str; 3] {
        match self {
            Self::Flat => [SUMS_FILE, DIRECTORY, PAYLOAD],
            Self::Small => ["small/SHA256SUMS", "small/model.json", "small/weights.bin"],
            Self::Medium => [
                "medium/SHA256SUMS",
                "medium/model.json",
                "medium/weights.bin",
            ],
            Self::Quality => [
                "quality/SHA256SUMS",
                "quality/model.json",
                "quality/weights.bin",
            ],
        }
    }

    fn dir(self, root: &Path) -> PathBuf {
        match self {
            Self::Flat => root.to_owned(),
            Self::Small => root.join("small"),
            Self::Medium => root.join("medium"),
            Self::Quality => root.join("quality"),
        }
    }
}

const NATIVE: &[Slot] = &[Slot::Small, Slot::Medium, Slot::Quality];

pub(crate) fn slots(root: &Path) -> &'static [Slot] {
    // AppImage upgrades remove stale files but can leave empty slot
    // directories. Those must not shadow a newly installed flat model.
    let present = |slot: Slot| {
        let dir = slot.dir(root);
        dir.symlink_metadata()
            .is_ok_and(|meta| !meta.is_dir() || !is_absent_or_empty(&dir))
    };
    if present(Slot::Quality) {
        NATIVE
    } else if present(Slot::Small) || present(Slot::Medium) {
        &NATIVE[..2]
    } else {
        &[Slot::Flat]
    }
}

pub fn is_bundled_id(id: &str) -> bool {
    id.starts_with(BUNDLED_PREFIX)
}

/// The bundled model's folder: [`DIR_ENV`] if set, else the first
/// candidate next to the running engine with slots or a flat checksum list.
pub fn find_dir() -> Option<PathBuf> {
    if let Some(v) = std::env::var_os(DIR_ENV).filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(v));
    }
    let exe = std::env::current_exe().ok()?;
    candidates(&exe)
        .into_iter()
        .find(|d| d.join(SUMS_FILE).is_file() || slots(d) != [Slot::Flat])
}

/// Whether the bundle folder is absent or has no entries yet. The browser
/// stages its bundled model into OPFS separately, so an unstaged folder is
/// optional rather than damaged.
pub fn is_absent_or_empty(dir: &Path) -> bool {
    match std::fs::read_dir(dir) {
        Ok(mut entries) => entries.next().is_none(),
        Err(err) => err.kind() == std::io::ErrorKind::NotFound,
    }
}

/// Where packages install the bundle, for an engine at `exe`:
/// `<bin>/stems` (the AppImage's user install), `<prefix>/share/
/// audivane-dsp/stems` (`/usr`, the AppImage itself) and `<prefix>/stems`
/// (Windows, the engine in `<install>\bin`).
pub fn candidates(exe: &Path) -> Vec<PathBuf> {
    let Some(bin) = exe.parent() else {
        return Vec::new();
    };
    let mut v = vec![bin.join("stems")];
    if let Some(prefix) = bin.parent() {
        v.push(prefix.join("share").join("audivane-dsp").join("stems"));
        v.push(prefix.join("stems"));
    }
    v
}

/// `SHA256SUMS` (`sha256sum` output) by relative path.
pub fn read_sums(dir: &Path) -> Result<BTreeMap<String, String>, String> {
    read_slot_sums(dir, Slot::Flat)
}

fn read_slot_sums(root: &Path, slot: Slot) -> Result<BTreeMap<String, String>, String> {
    let bytes = safe_fs::read(root, slot.files()[0], MAX_SMALL_FILE)?;
    parse_sums(&bytes)
}

fn parse_sums(bytes: &[u8]) -> Result<BTreeMap<String, String>, String> {
    let text = std::str::from_utf8(bytes).map_err(|_| format!("{SUMS_FILE}: not text"))?;
    let mut sums = BTreeMap::new();
    for line in text.lines().map(str::trim_end).filter(|l| !l.is_empty()) {
        let (hash, path) = line
            .split_once("  ")
            .or_else(|| line.split_once(" *"))
            .ok_or_else(|| format!("{SUMS_FILE}: unreadable line {line:?}"))?;
        let hash = hash.to_ascii_lowercase();
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("{SUMS_FILE}: bad hash for {path}"));
        }
        check_rel_path(path)?;
        sums.insert(path.to_string(), hash);
    }
    Ok(sums)
}

/// Describe the bundle in `dir` (uncached; see [`manifest`]). The model
/// descriptions it reads must match `SHA256SUMS`. Native tensor payloads
/// are hash-checked when loaded. ONNX graphs use the package pin.
pub fn describe(dir: &Path) -> Result<Manifest, String> {
    describe_slot(dir, Slot::Flat)
}

fn describe_slot(dir: &Path, slot: Slot) -> Result<Manifest, String> {
    let sums = read_slot_sums(dir, slot)?;
    if slot != Slot::Flat || sums.contains_key(DIRECTORY) || sums.contains_key(PAYLOAD) {
        if sums.contains_key("independent.json") || sums.contains_key("split/split.json") {
            return Err("ambiguous native and ONNX bundle".into());
        }
        return describe_native(dir, &sums, slot);
    }
    // Only what the sums list is part of the bundle (a stale file left by
    // an older install is ignored).
    for (f, required) in [("independent.json", true), ("split/split.json", false)] {
        if !required && !sums.contains_key(f) {
            continue;
        }
        let want = sums
            .get(f)
            .ok_or_else(|| format!("{f}: not in {SUMS_FILE}"))?;
        if sha256_hex(&safe_fs::read(dir, f, MAX_SMALL_FILE)?) != *want {
            return Err(format!("{f}: does not match {SUMS_FILE}"));
        }
    }
    let mut m = import::describe_package_with(dir, &|rel| sums.contains_key(rel))?;
    m.id = BUNDLED_ID.into();
    m.name = NAME.into();
    m.notice = NOTICE.into();
    for f in import::graph_files(&m) {
        let sha256 = sums
            .get(&f)
            .ok_or_else(|| format!("{f}: not in {SUMS_FILE}"))?
            .clone();
        let bytes = safe_fs::file_len(dir, &f)?;
        m.files.insert(f, FileEntry { sha256, bytes });
    }
    m.check()?;
    Ok(m)
}

fn describe_native(
    dir: &Path,
    sums: &BTreeMap<String, String>,
    slot: Slot,
) -> Result<Manifest, String> {
    let mut files = BTreeMap::new();
    let [_, directory, payload] = slot.files();
    for (f, path) in [(DIRECTORY, directory), (PAYLOAD, payload)] {
        let sha256 = sums
            .get(f)
            .ok_or_else(|| format!("{f}: not in {SUMS_FILE}"))?
            .clone();
        let bytes = safe_fs::file_len(dir, path)?;
        files.insert(path.to_owned(), FileEntry { sha256, bytes });
    }
    let json = read_checked(dir, directory, tensor::MAX_DIRECTORY, &files[directory])?;
    let weights = &files[payload];
    let (outputs, architecture) = tensor::bundle_info(&json, &weights.sha256, weights.bytes)?;
    let variant = Slot::variant(architecture)?;
    let stage1 = if architecture.is_some() {
        Stage1::R48
    } else {
        Stage1::R45
    };
    if slot != Slot::Flat && slot != variant {
        return Err(format!("wrong native architecture for {}", slot.name()));
    }
    let layout = if outputs == 4 {
        StemsLayout::Four
    } else {
        StemsLayout::Six
    };
    let m = Manifest {
        schema: STEMS_MANIFEST_SCHEMA.into(),
        id: slot.id().into(),
        name: variant.name().into(),
        notice: "Native Audivane Stems. Separation runs on this computer at full precision.".into(),
        sample_rate: crate::pipeline::MODEL_RATE,
        channels: 2,
        hop: tensor::HOP as u32,
        alignment: variant.alignment(),
        audio_in: "audio".into(),
        audio_out: "stems".into(),
        stems: layout.stems().to_vec(),
        residual: StemName::Other,
        stage1,
        stage2: None,
        files,
    };
    m.check()?;
    Ok(m)
}

pub(crate) const MAX_NATIVE_SUMS: u64 = MAX_SMALL_FILE;

/// Managed imports always use a single flat R48 export. Reconstruct the
/// contract from the checked directory, never from a supplied stage tag.
pub(crate) fn managed_native(dir: &Path) -> Result<Manifest, String> {
    let bytes = safe_fs::read(dir, SUMS_FILE, MAX_NATIVE_SUMS)?;
    if bytes
        .split(|&b| b == b'\n')
        .filter(|line| !line.is_empty())
        .count()
        != 2
    {
        return Err(format!("{SUMS_FILE}: expected exactly two checksums"));
    }
    let sums = parse_sums(&bytes)?;
    if sums.len() != 2 || !sums.contains_key(DIRECTORY) || !sums.contains_key(PAYLOAD) {
        return Err(format!(
            "{SUMS_FILE}: expected only {DIRECTORY} and {PAYLOAD}"
        ));
    }
    let mut m = describe_native(dir, &sums, Slot::Flat)?;
    if !matches!(m.stage1, Stage1::R48) {
        return Err("native import requires Audivane Stems 1.0".into());
    }
    m.id = managed_id(&m.files[DIRECTORY], &m.files[PAYLOAD]);
    m.files.insert(
        SUMS_FILE.into(),
        FileEntry {
            sha256: sha256_hex(&bytes),
            bytes: bytes.len() as u64,
        },
    );
    m.check()?;
    Ok(m)
}

fn managed_id(header: &FileEntry, data: &FileEntry) -> String {
    let digest = sha256_hex(format!("{}{}", header.sha256, data.sha256).as_bytes());
    format!("r48-{}", &digest[..24])
}

fn read_checked(dir: &Path, file: &str, limit: u64, entry: &FileEntry) -> Result<Vec<u8>, String> {
    let data = safe_fs::read(dir, file, limit.min(entry.bytes))?;
    if data.len() as u64 != entry.bytes || sha256_hex(&data) != entry.sha256 {
        return Err(format!("{file}: does not match {SUMS_FILE}"));
    }
    Ok(data)
}

/// Keep the exact checked bytes for construction, even if a bundle is
/// replaced between reading the catalog and building the separator.
pub(crate) struct NativeBundle {
    pub directory: Vec<u8>,
    pub payload: Vec<u8>,
}

pub(crate) fn native_slot(m: &Manifest) -> Option<Slot> {
    if !is_bundled_id(&m.id) {
        return (matches!(m.stage1, Stage1::R48)
            && m.files.len() == 3
            && m.files.contains_key(SUMS_FILE)
            && m.id == managed_id(m.files.get(DIRECTORY)?, m.files.get(PAYLOAD)?)
            && [tensor::HOP, tensor::QUALITY_ALIGNMENT].contains(&(m.alignment as usize)))
        .then_some(Slot::Flat);
    }
    std::iter::once(Slot::Flat)
        .chain(NATIVE.iter().copied())
        .find(|slot| {
            let [_, directory, payload] = slot.files();
            slot.id() == m.id
                && (*slot == Slot::Flat || matches!(m.stage1, Stage1::R48))
                && (slot.alignment() == m.alignment
                    || (*slot == Slot::Flat
                        && matches!(m.stage1, Stage1::R48)
                        && m.alignment == Slot::Quality.alignment()))
                && m.files.len() == 2
                && m.files.contains_key(directory)
                && m.files.contains_key(payload)
        })
}

pub(crate) fn read_native(dir: &Path, m: &Manifest) -> Result<NativeBundle, String> {
    let slot = native_slot(m).ok_or("invalid native bundle paths")?;
    if let Some(entry) = m.files.get(SUMS_FILE) {
        read_checked(dir, SUMS_FILE, MAX_NATIVE_SUMS, entry)?;
    }
    let [_, header, data] = slot.files();
    let directory = read_checked(dir, header, tensor::MAX_DIRECTORY, &m.files[header])?;
    let weights = &m.files[data];
    let (outputs, architecture) = tensor::bundle_info(&directory, &weights.sha256, weights.bytes)?;
    let variant = Slot::variant(architecture)?;
    if architecture.is_some() != matches!(m.stage1, Stage1::R48)
        || (slot != Slot::Flat && slot != variant)
        || m.alignment != variant.alignment()
    {
        return Err("native bundle version changed".into());
    }
    if outputs != m.stems.len() {
        return Err("native stem count changed".into());
    }
    let payload = read_checked(dir, data, tensor::MAX_PAYLOAD, weights)?;
    Ok(NativeBundle { directory, payload })
}

type Stamp = Option<(SystemTime, u64)>;
type Described = (PathBuf, [Stamp; 3], Result<Manifest, String>);
static DESCRIBED: Mutex<[Option<Described>; NATIVE.len() + 1]> =
    Mutex::new([const { None }; NATIVE.len() + 1]);

/// The bundle's manifest, described once per folder and `SHA256SUMS`
/// change (describing parses the graphs).
pub fn manifest(dir: &Path) -> Result<Manifest, String> {
    slot_manifest(dir, Slot::Flat)
}

pub(crate) fn slot_manifest(dir: &Path, slot: Slot) -> Result<Manifest, String> {
    if slot != Slot::Flat && !slot.dir(dir).symlink_metadata().is_ok_and(|m| m.is_dir()) {
        return Err(format!("{}: missing or not a plain folder", slot.name()));
    }
    // A partial update can remove or replace a slot file while leaving
    // SHA256SUMS intact. Never read payload bytes on the catalog path.
    let stamp_file = |file: &str| {
        let meta = dir.join(file).symlink_metadata().ok()?;
        meta.is_file()
            .then_some((meta.modified().ok()?, meta.len()))
    };
    let stamp = slot.files().map(stamp_file);
    {
        let g = DESCRIBED.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((d, s, r)) = g[slot as usize].as_ref()
            && d == dir
            && *s == stamp
        {
            return r.clone();
        }
    }
    // Parsed without the lock: a concurrent caller may describe it too,
    // but nobody waits behind a parse holding it.
    let r = describe_slot(dir, slot);
    if let Err(e) = &r {
        log::warn!(
            "stems: the bundled model in {} is unusable: {e}",
            dir.display()
        );
    }
    DESCRIBED.lock().unwrap_or_else(|e| e.into_inner())[slot as usize] =
        Some((dir.to_path_buf(), stamp, r.clone()));
    r
}
