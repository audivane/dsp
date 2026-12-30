//! Settings (`web.json`) and the folders the gateway uses.

use anyhow::{Context, Result};
use serde::Deserialize;
use std::path::{Path, PathBuf};

pub const DEFAULT_PORT: u16 = 7380;
pub const SETTINGS_FILE: &str = "web.json";
pub const DEVICES_FILE: &str = "web-devices.json";
pub const ADMIN_SOCKET: &str = "audivane-web.sock";

/// `<config_dir>/web.json`. A missing file means the defaults.
#[derive(Deserialize, Debug, Clone, PartialEq)]
#[serde(default)]
pub struct Settings {
    pub port: u16,
    pub extra_hosts: Vec<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            port: DEFAULT_PORT,
            extra_hosts: Vec::new(),
        }
    }
}

impl Settings {
    /// Read best effort: a broken file is logged and the defaults are used.
    pub fn load(config_dir: &Path) -> Self {
        let path = config_dir.join(SETTINGS_FILE);
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Self::default(),
            Err(e) => {
                log::warn!("{}: {e}; using the defaults", path.display());
                return Self::default();
            }
        };
        match serde_json::from_str::<Settings>(&text) {
            Ok(mut s) => {
                s.extra_hosts = s
                    .extra_hosts
                    .iter()
                    .map(|h| h.trim().trim_end_matches('.').to_ascii_lowercase())
                    .filter(|h| !h.is_empty())
                    .collect();
                if s.port == 0 {
                    s.port = DEFAULT_PORT;
                }
                s
            }
            Err(e) => {
                log::warn!("{}: {e}; using the defaults", path.display());
                Self::default()
            }
        }
    }
}

/// Where the gateway keeps its files, from `audivane_platform::paths`.
#[derive(Debug, Clone)]
pub struct Dirs {
    /// Settings and paired devices.
    pub config: PathBuf,
    /// Uploaded files (`<data_dir>/files`).
    pub files: PathBuf,
    /// The admin socket's folder.
    pub runtime: PathBuf,
}

impl Dirs {
    pub fn from_platform() -> Result<Self> {
        use audivane_platform::paths;
        let config =
            paths::config_dir().context("no home folder: cannot find the config folder")?;
        let data = paths::data_dir().context("no home folder: cannot find the data folder")?;
        let runtime = paths::runtime_dir().context(
            "no runtime folder (XDG_RUNTIME_DIR is not set): cannot place the admin socket",
        )?;
        Ok(Self {
            config,
            files: data.join("files"),
            runtime,
        })
    }

    pub fn admin_socket(&self) -> PathBuf {
        self.runtime.join(ADMIN_SOCKET)
    }

    pub fn devices_file(&self) -> PathBuf {
        self.config.join(DEVICES_FILE)
    }
}

/// Create a folder only the owner can enter (mode 0700 on Unix; on Windows
/// the folder's access list is limited to the user).
pub fn private_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        match std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
        {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)?;
        audivane_platform::transport::restrict_dir_to_owner(dir)
    }
}
