//! Paired devices: `<config_dir>/web-devices.json`, owner-only, holding
//! SHA-256 hashes of the tokens, never the tokens.

use crate::pairing::random_bytes;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::{Path, PathBuf};

pub const MAX_NAME: usize = 40;
/// `last_seen` is written to disk at most this often per device.
const SEEN_WRITE_S: u64 = 600;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub token_sha256: String,
    pub created: u64,
    pub last_seen: u64,
}

#[derive(Serialize, Deserialize, Default)]
struct File {
    #[serde(default)]
    devices: Vec<Device>,
}

pub fn now_s() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn hash_token(token: &str) -> String {
    let d = Sha256::digest(token.as_bytes());
    d.iter().map(|b| format!("{b:02x}")).collect()
}

fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// A name from the user agent: "iPhone", "Windows computer".
pub fn guess_name(user_agent: &str) -> &'static str {
    let ua = user_agent;
    if ua.contains("iPhone") {
        "iPhone"
    } else if ua.contains("iPad") {
        "iPad"
    } else if ua.contains("Android") {
        if ua.contains("Mobile") {
            "Android phone"
        } else {
            "Android tablet"
        }
    } else if ua.contains("CrOS") {
        "Chromebook"
    } else if ua.contains("Windows") {
        "Windows computer"
    } else if ua.contains("Macintosh") || ua.contains("Mac OS X") {
        "Mac"
    } else if ua.contains("Linux") {
        "Linux computer"
    } else {
        "Browser"
    }
}

/// Trimmed, without control characters, at most 40 characters. None when
/// nothing is left.
pub fn clean_name(name: &str) -> Option<String> {
    let n: String = name
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .chars()
        .take(MAX_NAME)
        .collect();
    let n = n.trim().to_string();
    (!n.is_empty()).then_some(n)
}

pub struct DeviceStore {
    path: PathBuf,
    devices: Vec<Device>,
}

impl DeviceStore {
    /// Read best effort: an unreadable file is logged and starts empty
    /// (it is replaced on the next change).
    pub fn load(path: &Path) -> Self {
        let devices = match std::fs::read_to_string(path) {
            Ok(text) => match serde_json::from_str::<File>(&text) {
                Ok(f) => f.devices,
                Err(e) => {
                    log::warn!("{}: {e}; no devices are paired", path.display());
                    Vec::new()
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => {
                log::warn!("{}: {e}; no devices are paired", path.display());
                Vec::new()
            }
        };
        Self {
            path: path.to_path_buf(),
            devices,
        }
    }

    pub fn list(&self) -> &[Device] {
        &self.devices
    }

    fn save(&self) -> std::io::Result<()> {
        let dir = self.path.parent().unwrap_or(Path::new("."));
        std::fs::create_dir_all(dir)?;
        let text = serde_json::to_vec_pretty(&File {
            devices: self.devices.clone(),
        })
        .expect("devices serialize");
        // The temporary file is created owner-only from creation (0600 on
        // Unix; on Windows the owner-only DACL is set before the write and
        // kept by the atomic rename over the old file).
        let mut builder = tempfile::Builder::new();
        builder.prefix(".web-devices.").suffix(".tmp");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o600));
        }
        let mut tmp = builder.tempfile_in(dir)?;
        audivane_platform::transport::restrict_file_to_owner(tmp.path())?;
        tmp.write_all(&text)?;
        tmp.as_file().sync_all()?;
        tmp.persist(&self.path).map_err(|e| e.error)?;
        Ok(())
    }

    /// Pair a new device: returns it and its token (shown to the browser
    /// once, as the cookie).
    pub fn add(&mut self, name: &str, now: u64) -> std::io::Result<(Device, String)> {
        let token = URL_SAFE_NO_PAD.encode(random_bytes::<32>());
        let id = loop {
            let id = URL_SAFE_NO_PAD.encode(random_bytes::<6>());
            if !self.devices.iter().any(|d| d.id == id) {
                break id;
            }
        };
        let device = Device {
            id,
            name: clean_name(name).unwrap_or_else(|| "Browser".into()),
            token_sha256: hash_token(&token),
            created: now,
            last_seen: now,
        };
        self.devices.push(device.clone());
        if let Err(e) = self.save() {
            self.devices.pop();
            return Err(e);
        }
        Ok((device, token))
    }

    /// The device holding `token`, its `last_seen` moved to `now`.
    pub fn authenticate(&mut self, token: &str, now: u64) -> Option<Device> {
        let h = hash_token(token);
        let mut found = None;
        for (i, d) in self.devices.iter().enumerate() {
            if same(d.token_sha256.as_bytes(), h.as_bytes()) {
                found = Some(i);
            }
        }
        let i = found?;
        let stale = now.saturating_sub(self.devices[i].last_seen) >= SEEN_WRITE_S;
        self.devices[i].last_seen = now.max(self.devices[i].last_seen);
        if stale && let Err(e) = self.save() {
            log::warn!("cannot save {}: {e}", self.path.display());
        }
        Some(self.devices[i].clone())
    }

    pub fn rename(&mut self, id: &str, name: &str) -> Result<(), String> {
        let name = clean_name(name).ok_or("A device needs a name.")?;
        let d = self
            .devices
            .iter_mut()
            .find(|d| d.id == id)
            .ok_or("No device has that id.")?;
        let old = std::mem::replace(&mut d.name, name);
        if let Err(e) = self.save() {
            if let Some(d) = self.devices.iter_mut().find(|d| d.id == id) {
                d.name = old;
            }
            return Err(format!("Cannot save the device list: {e}"));
        }
        Ok(())
    }

    /// Forget devices: one id, or every device for `None`. Returns the ids
    /// removed.
    pub fn revoke(&mut self, id: Option<&str>) -> Result<Vec<String>, String> {
        let before = self.devices.clone();
        let removed: Vec<String> = self
            .devices
            .iter()
            .filter(|d| id.is_none_or(|i| d.id == i))
            .map(|d| d.id.clone())
            .collect();
        if removed.is_empty() {
            return match id {
                Some(_) => Err("No device has that id.".into()),
                None => Ok(removed),
            };
        }
        self.devices.retain(|d| !removed.contains(&d.id));
        if let Err(e) = self.save() {
            self.devices = before;
            return Err(format!("Cannot save the device list: {e}"));
        }
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_stored_as_hashes_and_survive_a_reload() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("web-devices.json");
        let mut s = DeviceStore::load(&path);
        let (d, token) = s.add("  My\u{7}phone  ", 100).unwrap();
        assert_eq!(d.name, "Myphone");
        assert_eq!(URL_SAFE_NO_PAD.decode(&token).unwrap().len(), 32);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains(&token));
        assert!(text.contains(&hash_token(&token)));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let mut s = DeviceStore::load(&path);
        assert_eq!(s.authenticate(&token, 200).unwrap().id, d.id);
        assert!(s.authenticate("nope", 200).is_none());
        s.rename(&d.id, "Kitchen").unwrap();
        assert!(s.rename(&d.id, " \n ").is_err());
        assert_eq!(DeviceStore::load(&path).list()[0].name, "Kitchen");
        assert_eq!(s.revoke(Some(&d.id)).unwrap(), vec![d.id.clone()]);
        assert!(s.authenticate(&token, 300).is_none());
        assert!(s.revoke(Some(&d.id)).is_err());
        assert!(DeviceStore::load(&path).list().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn an_atomic_replace_keeps_the_devices_file_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("web-devices.json");
        // An older file with looser permissions is replaced, not chmodded.
        std::fs::write(&path, "{}").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let mut s = DeviceStore::load(&path);
        let (d, token) = s.add("Phone", 100).unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        s.rename(&d.id, "Laptop").unwrap();
        assert_eq!(mode(&path), 0o600);
        assert!(s.authenticate(&token, 100 + SEEN_WRITE_S).is_some());
        assert_eq!(mode(&path), 0o600);
        // No temporary file is left behind.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn names_are_guessed_and_capped() {
        assert_eq!(
            guess_name("Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X)"),
            "iPhone"
        );
        assert_eq!(
            guess_name("Mozilla/5.0 (Windows NT 10.0; Win64; x64)"),
            "Windows computer"
        );
        assert_eq!(
            guess_name("Mozilla/5.0 (Linux; Android 15; Pixel) Mobile"),
            "Android phone"
        );
        assert_eq!(clean_name(&"x".repeat(60)).unwrap().len(), MAX_NAME);
        assert_eq!(clean_name(" \t"), None);
    }
}
