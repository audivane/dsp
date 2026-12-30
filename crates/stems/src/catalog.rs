//! Every model the engine can use: the user's imports ([`crate::store`])
//! and the read-only models bundled with the app ([`crate::bundled`]).
//! Bundled IDs are reserved, so neither source shadows the other.

use crate::bundled::{self, Slot};
use crate::manifest::Manifest;
use crate::store;
use audivane_protocol::ipc::StemsModelInfo;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Default)]
pub struct Models {
    /// Imported models, one folder each (`None`: no data folder).
    pub user: Option<PathBuf>,
    /// The bundled model's folder (`None`: not shipped here).
    pub bundled: Option<PathBuf>,
}

/// A model ready to describe or load.
pub struct Found {
    /// The folder its graphs are in.
    pub dir: PathBuf,
    pub manifest: Manifest,
}

impl Models {
    /// The engine's models: imports in the data folder and the bundle
    /// next to the engine.
    pub fn discover(data_dir: Option<&Path>) -> Models {
        Models {
            user: data_dir.map(|d| d.join("stems")),
            bundled: bundled::find_dir(),
        }
    }

    fn bundled_slots(&self) -> impl Iterator<Item = (&Path, Slot)> {
        self.bundled
            .as_deref()
            .into_iter()
            .filter(|root| !(cfg!(target_os = "wasi") && bundled::is_absent_or_empty(root)))
            .flat_map(|root| bundled::slots(root).iter().map(move |&slot| (root, slot)))
    }

    fn find_slot(root: &Path, slot: Slot) -> Result<Found, String> {
        let manifest = bundled::slot_manifest(root, slot)
            .map_err(|e| format!("the bundled model is damaged ({e})"))?;
        Ok(Found {
            dir: root.to_owned(),
            manifest,
        })
    }

    /// Describe all bundled models without scanning imports or reading weights.
    pub fn warm_bundled(&self) {
        for (root, slot) in self.bundled_slots() {
            let _ = Self::find_slot(root, slot);
        }
    }

    /// Bundled models first, then the imports (best effort).
    pub fn list(&self) -> Vec<StemsModelInfo> {
        let mut out = Vec::new();
        for (root, slot) in self.bundled_slots() {
            out.push(match Self::find_slot(root, slot) {
                Ok(f) => {
                    let mut i = store::info(&f.manifest, None);
                    i.bundled = true;
                    i
                }
                Err(e) => StemsModelInfo {
                    id: slot.id().into(),
                    name: slot.name().into(),
                    notice: String::new(),
                    layouts: Vec::new(),
                    stage1: String::new(),
                    alignment: 0,
                    sample_rate: 0,
                    bytes: 0,
                    bundled: true,
                    error: Some(format!("{e}; reinstall the app")),
                },
            });
        }
        if let Some(root) = &self.user {
            out.extend(store::list(root));
        }
        out
    }

    /// A model's folder and manifest. Graphs are not read (a bundled
    /// model's description is cached after its first read).
    pub fn find(&self, id: &str) -> Result<Found, String> {
        if bundled::is_bundled_id(id) {
            let (root, slot) = self
                .bundled_slots()
                .find(|(_, slot)| slot.id() == id)
                .ok_or_else(|| format!("model {id} is not bundled with this installation"))?;
            Self::find_slot(root, slot)
        } else {
            let root = self.user.as_ref().ok_or("no data folder for stem models")?;
            Ok(Found {
                dir: root.join(id),
                manifest: store::read(root, id)?,
            })
        }
    }

    /// Remove an imported model (bundled ones are read-only).
    pub fn remove(&self, id: &str) -> Result<(), String> {
        if bundled::is_bundled_id(id) {
            return Err("the bundled model cannot be removed".into());
        }
        let root = self.user.as_ref().ok_or("no data folder for stem models")?;
        store::remove(root, id)
    }
}
