//! What the session watcher changed on the system, kept on disk so a
//! crash can be repaired on the next start: the default endpoints before
//! system mode took them, and the apps whose endpoint it persisted.

use super::backend::{Defaults, Role};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::Path;

/// The default endpoints as they were before system mode took them.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DefaultSnapshot {
    /// Endpoint ids this daemon made the default. A role is only given
    /// back while it still points at one of them; a choice the user made
    /// since is never overwritten.
    pub written: Vec<String>,
    pub console: Option<String>,
    pub multimedia: Option<String>,
}

impl DefaultSnapshot {
    pub fn taken(defaults: &Defaults, ours: &str) -> Self {
        Self {
            written: vec![ours.to_string()],
            console: defaults.console.clone(),
            multimedia: defaults.multimedia.clone(),
        }
    }

    pub fn previous(&self, role: Role) -> Option<&str> {
        match role {
            Role::Console => self.console.as_deref(),
            Role::Multimedia => self.multimedia.as_deref(),
        }
    }

    pub fn wrote(&self, id: Option<&str>) -> bool {
        id.is_some_and(|id| self.written.iter().any(|w| w.eq_ignore_ascii_case(id)))
    }
}

/// One app whose endpoints this daemon persisted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "StoredAppRoute")]
pub struct AppRoute {
    pub exe: String,
    pub roles: BTreeMap<Role, AppRoleRoute>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppRoleRoute {
    /// `None` means the app followed the default for this role.
    pub previous: Option<String>,
    pub written: String,
    /// A previously written endpoint that could still be set while its
    /// replacement is pending.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub replacing: Option<String>,
    #[serde(default)]
    pub pending: bool,
}

impl AppRoleRoute {
    pub fn wrote(&self, id: Option<&str>) -> bool {
        id.is_some_and(|id| {
            id.eq_ignore_ascii_case(&self.written)
                || self
                    .replacing
                    .as_ref()
                    .is_some_and(|old| id.eq_ignore_ascii_case(old))
        })
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum StoredAppRoute {
    PerRole {
        exe: String,
        roles: BTreeMap<Role, AppRoleRoute>,
    },
    Legacy {
        exe: String,
        previous: Option<String>,
        written: String,
    },
}

impl From<StoredAppRoute> for AppRoute {
    fn from(route: StoredAppRoute) -> Self {
        match route {
            StoredAppRoute::PerRole { exe, roles } => Self { exe, roles },
            StoredAppRoute::Legacy {
                exe,
                previous,
                written,
            } => {
                log::warn!("old app-route journal for {exe} only recorded the Multimedia role");
                Self {
                    exe,
                    roles: BTreeMap::from([(
                        Role::Multimedia,
                        AppRoleRoute {
                            previous,
                            written,
                            replacing: None,
                            pending: false,
                        },
                    )]),
                }
            }
        }
    }
}

/// Every app this daemon routed, by executable key (the lowercased path).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppJournal {
    pub apps: BTreeMap<String, AppRoute>,
}

/// Atomically write `value` as JSON (temp file in the same directory,
/// flushed, then renamed over the old one).
pub fn save<T: Serialize>(path: &Path, value: &T) -> std::io::Result<()> {
    let json = serde_json::to_vec_pretty(value)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "restore.json".into());
    let tmp = path.with_file_name(format!(".{name}.tmp.{}", std::process::id()));
    let result = (|| {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(&json)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Read a journal; `None` when there is none or it cannot be read (logged).
pub fn load<T: for<'de> Deserialize<'de>>(path: &Path) -> Option<T> {
    let text = fs::read_to_string(path).ok()?;
    match serde_json::from_str(&text) {
        Ok(value) => Some(value),
        Err(err) => {
            log::warn!("ignoring unreadable {}: {err}", path.display());
            None
        }
    }
}

pub fn remove(path: &Path) {
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => log::warn!("cannot remove {}: {err}", path.display()),
    }
}
