//! The crash marker: which model the stage is loading or playing, kept in
//! the models folder (`<data>/stems/.active.json`). It is written when a
//! load starts and removed when the stage stops cleanly (turned off, a
//! model that failed or fell behind, the engine shutting down). Found at
//! start-up, it means the engine stopped unexpectedly with that model in
//! use: the host does not load it again until the user asks (any
//! `set_stems`), and status says why.

use audivane_protocol::ipc::StemsLayout;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const FILE: &str = ".active.json";

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
struct Record {
    model: String,
    layout: StemsLayout,
}

/// Models folders whose marker this process has read: only the first host
/// on a folder (the engine's start-up) inherits one, never one this process
/// wrote.
static SEEN: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

pub(super) struct Marker {
    path: Option<PathBuf>,
    /// What is on disk now (`None`: nothing).
    on_disk: Option<Record>,
    /// This process wrote it.
    ours: bool,
}

impl Marker {
    /// The marker in `root` (`None`: no models folder, no marker), and the
    /// model a previous run left in it.
    pub(super) fn open(root: Option<&Path>) -> (Marker, Option<String>) {
        let path = root.map(|r| r.join(FILE));
        let mut m = Marker {
            path: path.clone(),
            on_disk: None,
            ours: false,
        };
        let Some(path) = path else {
            return (m, None);
        };
        {
            let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
            if seen.contains(&path) {
                return (m, None);
            }
            seen.push(path.clone());
        }
        let found = std::fs::read(&path).ok().and_then(|b| {
            serde_json::from_slice::<Record>(&b)
                .map_err(|e| log::warn!("stems: ignoring {}: {e}", path.display()))
                .ok()
        });
        if let Some(r) = &found {
            log::warn!(
                "stems: the engine stopped unexpectedly while model {} was in use; it is not loaded again until stems are retried",
                r.model
            );
        }
        m.on_disk = found.clone();
        (m, found.map(|r| r.model))
    }

    /// Record `model` in `layout` as loading or playing.
    pub(super) fn set(&mut self, model: &str, layout: StemsLayout) {
        let rec = Record {
            model: model.to_string(),
            layout,
        };
        if self.ours && self.on_disk.as_ref() == Some(&rec) {
            return;
        }
        let Some(path) = &self.path else { return };
        let res = (|| -> std::io::Result<()> {
            let dir = path.parent().expect("marker path has a parent");
            std::fs::create_dir_all(dir)?;
            let tmp = dir.join(format!("{FILE}.{}.tmp", std::process::id()));
            std::fs::write(&tmp, serde_json::to_vec(&rec)?)?;
            std::fs::rename(&tmp, path)
        })();
        match res {
            Ok(()) => {
                self.on_disk = Some(rec);
                self.ours = true;
            }
            Err(e) => log::warn!("stems: cannot write {}: {e}", path.display()),
        }
    }

    /// No model in use (turned off, or stopped cleanly).
    pub(super) fn clear(&mut self) {
        if self.on_disk.is_none() {
            return;
        }
        if let Some(path) = &self.path
            && let Err(e) = std::fs::remove_file(path)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            log::warn!("stems: cannot remove {}: {e}", path.display());
            return;
        }
        self.on_disk = None;
        self.ours = false;
    }

    /// The engine stops cleanly: remove what this process wrote (a marker
    /// it inherited and held back stays, so the model is still held back
    /// at the next start).
    pub(super) fn release(&mut self) {
        if self.ours {
            self.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use audivane_stems::fixtures::TempDir;

    #[test]
    fn a_marker_left_by_an_earlier_run_is_reported_once() {
        let root = TempDir::new("stems-marker");
        // An earlier run's marker.
        std::fs::write(
            root.path().join(FILE),
            br#"{"model":"four-000000000000","layout":"four"}"#,
        )
        .unwrap();
        let (mut m, held) = Marker::open(Some(root.path()));
        assert_eq!(held.as_deref(), Some("four-000000000000"));
        // A second host on the same folder in this process does not
        // inherit it.
        assert_eq!(Marker::open(Some(root.path())).1, None);
        // A clean stop keeps what it did not write.
        m.release();
        assert!(root.path().join(FILE).is_file());
        m.set("four-111111111111", StemsLayout::Four);
        m.release();
        assert!(!root.path().join(FILE).exists());
    }
}
