//! The model manifest (`stems-model.json`, schema
//! [`audivane_protocol::ipc::STEMS_MANIFEST_SCHEMA`]): what the engine
//! needs to run a model, written by the importer (users never edit it).
//! Fields older versions wrote (timing results) are ignored when read.

use audivane_dsp_core::stems::MAX_STEMS;
use audivane_protocol::ipc::{STEMS_MANIFEST_SCHEMA, StemName, StemsLayout};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The manifest's file name in a model folder.
pub const MANIFEST_FILE: &str = "stems-model.json";
/// The partition stage's fixed transform (`stage2`).
pub const PART_FFT: usize = 2048;
pub const PART_HOP: usize = 512;
/// Left history and extra delay of every stream with the partition.
pub const PART_DELAY: usize = PART_FFT - PART_HOP;
pub const PART_BINS: usize = PART_FFT / 2 + 1;
/// Masks the partition graph returns per bin (guitar, piano, remainder).
pub const PART_MASKS: usize = 3;

/// A state tensor carried from one hop to the next.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct StatePair {
    /// Graph input that takes the state.
    pub input: String,
    /// Graph output that returns the next state.
    pub output: String,
    pub shape: Vec<usize>,
}

/// One specialist graph of a split first stage.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Specialist {
    /// Its name (for threads and logs).
    pub name: String,
    /// The stems it separates, in its output order (two for a specialist
    /// with two head sets). Manifests written before this field have
    /// none: the specialist makes the stem it is named after.
    #[serde(default)]
    pub stems: Vec<StemName>,
    pub file: String,
    pub states: Vec<StatePair>,
    /// Graph inputs after its states that take another specialist's
    /// state as it enters the same hop, each named as that state's input
    /// (the R9 pair's `drums_global_hidden`, ...). Zeros after a reset,
    /// like every state.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub context: Vec<String>,
    /// Outputs the merge graph takes, in its input order.
    pub outputs: Vec<String>,
}

impl Specialist {
    /// The stems it makes: [`Self::stems`], or the stem it is named after
    /// (`None` if that is no stem).
    pub fn stem_names(&self) -> Option<Vec<StemName>> {
        if self.stems.is_empty() {
            StemName::parse(&self.name).map(|s| vec![s])
        } else {
            Some(self.stems.clone())
        }
    }
}

/// How the first stage runs.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Stage1 {
    /// Derived exclusively from a read-only native bundle. A serialized
    /// import manifest cannot request the native tensor loader.
    #[serde(skip)]
    R45,
    /// Derived from checked version 2 exports, bundled or managed.
    #[serde(skip)]
    R48,
    /// One graph: audio and states in, stems and next states out.
    Combined {
        file: String,
        states: Vec<StatePair>,
    },
    /// Specialists on their own threads, then a merge graph that takes
    /// their outputs and returns the stems.
    Split {
        specialists: Vec<Specialist>,
        merge: String,
        /// The merge graph's inputs, each one specialist output.
        merge_inputs: Vec<String>,
    },
}

impl Stage1 {
    pub(crate) fn is_native_bundle(&self) -> bool {
        matches!(self, Self::R45 | Self::R48)
    }
}

/// The built-in STFT partition of one first-stage stem (six-stem layout).
/// Only `mag → masks` is a graph; the transform is fixed
/// ([`PART_FFT`], [`PART_HOP`], periodic square-root Hann).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Stage2 {
    pub file: String,
    /// The first-stage stem it splits.
    pub input: StemName,
    /// What the masks split it into, in mask order; the last is the
    /// remainder and is recomputed as input minus the others.
    pub outputs: Vec<StemName>,
    pub state_shape: Vec<usize>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct FileEntry {
    pub sha256: String,
    pub bytes: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Manifest {
    pub schema: String,
    pub id: String,
    pub name: String,
    /// Licence and origin text shown before use.
    pub notice: String,
    pub sample_rate: u32,
    pub channels: u32,
    /// Frames per call.
    pub hop: u32,
    /// The first stage's delay, frames (its output for a call is the
    /// previous hop's input when this equals `hop`).
    pub alignment: u32,
    /// Graph input and output names of the audio.
    pub audio_in: String,
    pub audio_out: String,
    /// The first stage's stems in output order.
    pub stems: Vec<StemName>,
    /// The model's remainder stem. In tensor bundles this is the learned
    /// aggregate less any secondary estimates, separate from the dry residual.
    pub residual: StemName,
    pub stage1: Stage1,
    #[serde(default)]
    pub stage2: Option<Stage2>,
    pub files: BTreeMap<String, FileEntry>,
}

impl Manifest {
    /// The layout the first stage's stems play in directly: the smallest
    /// whose stems include them all (four, or six for more than four
    /// stems or guitar and piano).
    pub fn direct_layout(&self) -> Option<StemsLayout> {
        [StemsLayout::Four, StemsLayout::Six]
            .into_iter()
            .find(|l| self.stems.iter().all(|s| l.stems().contains(s)))
    }

    /// `layout` runs the partition stage after the first stage.
    pub fn uses_partition(&self, layout: StemsLayout) -> bool {
        layout == StemsLayout::Six
            && self.stage2.is_some()
            && self.direct_layout() == Some(StemsLayout::Four)
    }

    /// A native six-output bundle can also render four stems. ONNX
    /// models may add two outputs through a separate partition stage.
    pub fn layouts(&self) -> Vec<StemsLayout> {
        if self.stage1.is_native_bundle() && self.stems.len() == 6 {
            return vec![StemsLayout::Four, StemsLayout::Six];
        }
        let mut l: Vec<StemsLayout> = self.direct_layout().into_iter().collect();
        if self.uses_partition(StemsLayout::Six) {
            l.push(StemsLayout::Six);
        }
        l
    }

    /// The stems a layout plays, in output order.
    pub fn layout_stems(&self, layout: StemsLayout) -> Vec<StemName> {
        if self.stage1.is_native_bundle() {
            return layout.stems().to_vec();
        }
        match (self.uses_partition(layout), &self.stage2) {
            (true, Some(p)) => {
                let mut v: Vec<StemName> = self
                    .stems
                    .iter()
                    .copied()
                    .filter(|s| *s != p.input)
                    .collect();
                v.extend(p.outputs.iter().copied());
                v
            }
            _ => self.stems.clone(),
        }
    }

    pub fn total_bytes(&self) -> u64 {
        self.files.values().map(|f| f.bytes).sum()
    }

    pub fn stage1_kind(&self) -> &'static str {
        match self.stage1 {
            Stage1::R45 => "r45",
            Stage1::R48 => "r48",
            Stage1::Combined { .. } => "combined",
            Stage1::Split { .. } => "split",
        }
    }

    /// Structural checks that need no file.
    pub fn check(&self) -> Result<(), String> {
        if self.schema != STEMS_MANIFEST_SCHEMA {
            return Err(format!("unknown manifest schema {:?}", self.schema));
        }
        check_id(&self.id)?;
        if self.channels != 2 {
            return Err(format!(
                "{} channels; only stereo models run",
                self.channels
            ));
        }
        if self.sample_rate != 44_100 {
            return Err(format!(
                "model rate {} Hz; the engine runs 44.1 kHz models",
                self.sample_rate
            ));
        }
        if !(32..=4096).contains(&self.hop)
            || !(PART_HOP as u32).is_multiple_of(self.hop) && self.stage2.is_some()
        {
            return Err(format!("hop {} out of range", self.hop));
        }
        if !self.stage1.is_native_bundle() && self.alignment != self.hop {
            return Err(format!(
                "alignment {} differs from the hop {}: only one-hop alignment is supported",
                self.alignment, self.hop
            ));
        }
        let most = if self.stage2.is_some() {
            MAX_STEMS + 1 - PART_MASKS
        } else {
            MAX_STEMS
        };
        if self.stems.len() < 2 || self.stems.len() > most {
            return Err(format!(
                "{} first-stage stems; 2 to {most} supported",
                self.stems.len()
            ));
        }
        let mut seen = std::collections::BTreeSet::new();
        for s in &self.stems {
            if !seen.insert(*s) {
                return Err(format!("stem {} listed twice", s.as_str()));
            }
        }
        if !self.stems.contains(&self.residual) {
            return Err("the residual stem is not one of the stems".into());
        }
        let file_ok = |f: &str| -> Result<(), String> {
            check_rel_path(f)?;
            if !f.ends_with(".onnx") {
                return Err(format!("{f}: only .onnx graphs are accepted"));
            }
            if !self.files.contains_key(f) {
                return Err(format!("{f}: no hash in the manifest"));
            }
            Ok(())
        };
        match &self.stage1 {
            Stage1::R45 | Stage1::R48 => {
                let valid_stems = self.stems == StemsLayout::Six.stems()
                    || (matches!(self.stage1, Stage1::R45)
                        && self.stems == StemsLayout::Four.stems());
                if crate::bundled::native_slot(self).is_none()
                    || self.hop != crate::tensor::HOP as u32
                    || self.residual != StemName::Other
                    || self.stage2.is_some()
                    || !valid_stems
                {
                    return Err("invalid native stems bundle".into());
                }
            }
            Stage1::Combined { file, states } => {
                file_ok(file)?;
                check_states(states)?;
            }
            Stage1::Split {
                specialists,
                merge,
                merge_inputs,
            } => {
                if specialists.is_empty() || specialists.len() >= MAX_STEMS {
                    return Err(format!(
                        "a split model needs 1 to {} specialists",
                        MAX_STEMS - 1
                    ));
                }
                file_ok(merge)?;
                let mut produced = BTreeMap::new();
                let mut listed = std::collections::BTreeSet::new();
                for sp in specialists {
                    file_ok(&sp.file)?;
                    check_states(&sp.states)?;
                    // The stems each specialist makes: its list, or the
                    // first-stage stem it is named after (a name that is
                    // no such stem is a label only, run on tract).
                    let own = if sp.stems.is_empty() {
                        sp.stem_names()
                            .filter(|v| {
                                v.iter()
                                    .all(|s| self.stems.contains(s) && *s != self.residual)
                            })
                            .unwrap_or_default()
                    } else {
                        sp.stems.clone()
                    };
                    for s in &own {
                        if !self.stems.contains(s) || *s == self.residual {
                            return Err(format!(
                                "specialist {} makes {}, which is not a specialist stem",
                                sp.name,
                                s.as_str()
                            ));
                        }
                        if !listed.insert(*s) {
                            return Err(format!("stem {} listed twice", s.as_str()));
                        }
                    }
                    for o in &sp.outputs {
                        if produced.insert(o.clone(), sp.name.clone()).is_some() {
                            return Err(format!("merge input {o} comes from two specialists"));
                        }
                    }
                }
                let mut used = std::collections::BTreeSet::new();
                for i in merge_inputs {
                    if !produced.contains_key(i) {
                        return Err(format!("merge input {i} comes from no specialist"));
                    }
                    if !used.insert(i.clone()) {
                        return Err(format!("merge input {i} listed twice"));
                    }
                }
                if used.len() != produced.len() {
                    return Err("a specialist output is not a merge input".into());
                }
                for sp in specialists {
                    for c in &sp.context {
                        if context_source(specialists, c)
                            .is_none_or(|(i, _)| std::ptr::eq(&specialists[i], sp))
                        {
                            return Err(format!(
                                "specialist {}: context {c} is no other specialist's state",
                                sp.name
                            ));
                        }
                        if sp.states.iter().any(|s| s.input == *c)
                            || sp.context.iter().filter(|x| *x == c).count() > 1
                        {
                            return Err(format!("specialist {}: context {c} twice", sp.name));
                        }
                    }
                    if sp.context.len() > 16 {
                        return Err(format!("specialist {}: too many context inputs", sp.name));
                    }
                }
            }
        }
        if let Some(p) = &self.stage2 {
            file_ok(&p.file)?;
            if !self.stems.contains(&p.input) || p.input != self.residual {
                return Err("the partition must split the residual stem".into());
            }
            if p.outputs.len() != PART_MASKS || p.outputs.last() != Some(&p.input) {
                return Err(
                    "the partition returns two stems and the remainder (named as its input)".into(),
                );
            }
            for o in &p.outputs[..PART_MASKS - 1] {
                if self.stems.contains(o) || *o == p.input {
                    return Err(format!("partition output {} is already a stem", o.as_str()));
                }
            }
            if p.state_shape.iter().product::<usize>() > 1 << 20 || p.state_shape.is_empty() {
                return Err("partition state shape out of range".into());
            }
        }
        for f in self.files.keys() {
            check_rel_path(f)?;
        }
        Ok(())
    }
}

/// The one specialist (index) and state whose input is named `input`
/// (`None` if none or several).
pub fn context_source<'a>(
    specialists: &'a [Specialist],
    input: &str,
) -> Option<(usize, &'a StatePair)> {
    let mut it = specialists
        .iter()
        .enumerate()
        .flat_map(|(i, sp)| sp.states.iter().map(move |s| (i, s)))
        .filter(|(_, s)| s.input == input);
    match (it.next(), it.next()) {
        (Some(one), None) => Some(one),
        _ => None,
    }
}

fn check_states(states: &[StatePair]) -> Result<(), String> {
    if states.len() > 64 {
        return Err(format!("{} states; at most 64", states.len()));
    }
    Ok(())
}

/// Model IDs: 1 to 64 of `[a-z0-9._-]`, not starting with a dot.
pub fn check_id(id: &str) -> Result<(), String> {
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

/// A relative path inside a model folder: `/`-separated plain names.
pub fn check_rel_path(p: &str) -> Result<(), String> {
    let ok = !p.is_empty()
        && p.len() <= 200
        && p.split('/').all(|c| {
            !c.is_empty()
                && c != "."
                && c != ".."
                && c.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        });
    if ok {
        Ok(())
    } else {
        Err(format!("invalid file path {p:?} in the model"))
    }
}
