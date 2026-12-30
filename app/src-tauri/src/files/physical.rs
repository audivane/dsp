//! Only library members can supply a desktop design. Bind edits to the exact
//! validated source so replacing a file during the save dialog fails closed.
use super::{Result, io};
use audivane_dsp_core::coupled_fit::{
    MAX_PROFILE_BYTES,
    physical::{PhysicalDesign, PhysicalProfile},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{fs::File, io::Read, sync::atomic::AtomicBool};

#[derive(Serialize)]
pub struct Inspection {
    design: PhysicalDesign,
    digest: String,
    compensated: bool,
    vented: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Selection {
    pub design: PhysicalDesign,
    digest: String,
}

struct Hashed(File, Sha256);
impl Read for Hashed {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.0.read(buf)?;
        self.1.update(&buf[..n]);
        Ok(n)
    }
}

fn load(path: &str, library: &[String], cancel: &AtomicBool) -> Result<(PhysicalProfile, String)> {
    if !library.iter().any(|p| p == path) {
        return Err("Choose a physical design from the Speaker Lab library.".into());
    }
    let mut options = File::options();
    options.read(true);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path).map_err(io)?;
    let meta = file.metadata().map_err(io)?;
    if !meta.is_file() || meta.len() > MAX_PROFILE_BYTES as u64 {
        return Err("Choose a regular physical design file up to 64 MiB.".into());
    }
    let mut source = Hashed(file, Sha256::new());
    let profile = PhysicalProfile::read(&mut source, cancel)
        .map_err(|e| format!("Invalid Speaker Lab design: {e}"))?;
    Ok((profile, format!("{:x}", source.1.finalize())))
}

pub fn inspect(path: &str) -> Result<Inspection> {
    let (profile, digest) = load(
        path,
        &crate::companions::discover().physical,
        &AtomicBool::new(false),
    )?;
    Ok(Inspection {
        design: profile.design(),
        compensated: profile.has_destination(),
        vented: profile.vented(),
        digest,
    })
}

impl Selection {
    pub(super) fn resolve(
        &self,
        path: &str,
        library: &[String],
        cancel: &AtomicBool,
    ) -> Result<PhysicalProfile> {
        let (profile, digest) = load(path, library, cancel)?;
        if self.digest != digest {
            return Err("The physical design changed. Reselect it in Virtual speaker.".into());
        }
        Ok(profile)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn only_the_inspected_library_source_can_be_used_for_an_export() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Tower.json");
        let path = path.to_str().unwrap();
        let library = [path.to_owned()];
        let cancel = AtomicBool::new(false);
        let data = include_str!("../../../../test-support/fixtures/physical.json");
        fs::write(path, data).unwrap();
        assert!(load(path, &[], &cancel).is_err());
        let (source, digest) = load(path, &library, &cancel).unwrap();
        let selected = Selection {
            design: source.design(),
            digest,
        };
        assert!(selected.resolve(path, &library, &cancel).is_ok());
        assert_eq!(fs::read_to_string(path).unwrap(), data);
        fs::write(path, data.replace("2200.0", "1900.0")).unwrap();
        assert!(selected.resolve(path, &library, &cancel).is_err());
        fs::write(path, r#"{"version":"coupled-fit-1"}"#).unwrap();
        assert!(load(path, &library, &cancel).is_err());
        File::create(path)
            .unwrap()
            .set_len(MAX_PROFILE_BYTES as u64 + 1)
            .unwrap();
        assert!(load(path, &library, &cancel).is_err());
    }
}
