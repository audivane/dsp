//! Native measurement and design apps, and their shared export library.
//! Only discover exports here. The engine validates them on explicit apply.

use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Companion {
    Roomcal,
    SpeakerLab,
}

impl Companion {
    fn name(self) -> &'static str {
        match self {
            Self::Roomcal => "Roomcal",
            Self::SpeakerLab => "Speaker Lab",
        }
    }

    fn executable(self) -> String {
        let base = match self {
            Self::Roomcal => "audivane-roomcal",
            Self::SpeakerLab => "audivane-speaker-lab",
        };
        format!("{base}{}", std::env::consts::EXE_SUFFIX)
    }

    fn find_in(self, path: Option<&OsStr>, home: Option<&Path>) -> Option<PathBuf> {
        let exe = self.executable();
        path.into_iter()
            .flat_map(std::env::split_paths)
            .chain(home.map(|h| h.join(".local/bin")))
            .filter(|d| d.is_absolute())
            .map(|d| d.join(&exe))
            .find(|p| {
                fs::metadata(p).is_ok_and(|m| {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        if m.permissions().mode() & 0o111 == 0 {
                            return false;
                        }
                    }
                    m.is_file()
                })
            })
    }

    fn find(self) -> Option<PathBuf> {
        self.find_in(
            std::env::var_os("PATH").as_deref(),
            std::env::home_dir().as_deref(),
        )
    }

    pub fn open(self) -> Result<(), String> {
        let exe = self
            .find()
            .ok_or_else(|| format!("{} is not installed.", self.name()))?;
        let mut child =
            launch(&exe).map_err(|e| format!("Could not start {}. {e}", self.name()))?;
        // Each companion owns its own window and can outlive DSP.
        std::thread::spawn(move || {
            if let Ok(status) = child.wait()
                && !status.success()
            {
                log::warn!("{} exited with {status}", self.name());
            }
        });
        Ok(())
    }
}

fn launch(exe: &Path) -> std::io::Result<std::process::Child> {
    let mut cmd = Command::new(exe);
    for key in crate::appimage::APPIMAGE_ENV {
        cmd.env_remove(key);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopLibrary {
    roomcal: bool,
    speaker_lab: bool,
    speaker: Vec<String>,
    pub(crate) physical: Vec<String>,
    brir: Vec<String>,
    hrtf: Vec<String>,
    headphone: Vec<String>,
}

fn data_home(xdg: Option<PathBuf>, home: Option<PathBuf>) -> Option<PathBuf> {
    xdg.filter(|p| p.is_absolute()).or_else(|| {
        home.filter(|p| p.is_absolute())
            .map(|h| h.join(".local/share"))
    })
}

pub fn discover() -> DesktopLibrary {
    let data = data_home(
        std::env::var_os("XDG_DATA_HOME").map(PathBuf::from),
        std::env::home_dir(),
    );
    discover_in(data)
}

fn discover_in(data: Option<PathBuf>) -> DesktopLibrary {
    let root = data
        .map(|d| d.join("audivane"))
        .filter(|p| directory(p))
        .map(|p| p.join("library"))
        .filter(|p| directory(p));
    let files = |kind, ext, channels| {
        root.as_ref()
            .map(|p| entries(&p.join(kind), ext, channels))
            .unwrap_or_default()
    };
    DesktopLibrary {
        roomcal: Companion::Roomcal.find().is_some(),
        speaker_lab: Companion::SpeakerLab.find().is_some(),
        speaker: files("speaker", "json", None),
        physical: files("physical", "json", None),
        brir: files("brir", "wav", Some(4)),
        hrtf: {
            // Roomcal saves both the SOFA dataset and the selected HRIR pair here.
            let mut responses = files("hrtf", "sofa", None);
            responses.extend(files("hrtf", "wav", Some(4)));
            responses.sort_unstable();
            responses
        },
        headphone: files("headphone", "wav", Some(2)),
    }
}

fn directory(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|m| m.is_dir())
}

fn entries(dir: &Path, extension: &str, channels: Option<u16>) -> Vec<String> {
    if !directory(dir) {
        return Vec::new();
    }
    let Ok(read) = dir.read_dir() else {
        return Vec::new();
    };
    let mut paths = Vec::new();
    for entry in read.flatten() {
        let path = entry.path();
        if !path
            .extension()
            .is_some_and(|s| s.eq_ignore_ascii_case(extension))
            || !entry.file_type().is_ok_and(|t| t.is_file())
            || channels.is_some_and(|n| !wav_channels(&path, n))
        {
            continue;
        }
        if let Ok(path) = path.into_os_string().into_string() {
            paths.push(path);
        }
    }
    paths.sort_unstable();
    paths
}

// Inspect only the header. A stereo headphone EQ must never be offered as
// a four-path speaker-to-ear response (LL, LR, RL, RR), or vice versa.
fn wav_channels(path: &Path, channels: u16) -> bool {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let Ok(file) = options.open(path) else {
        return false;
    };
    hound::WavReader::new(std::io::BufReader::new(file))
        .is_ok_and(|r| r.spec().channels == channels && r.duration() > 0)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn only_installed_desktop_launchers_are_used_without_arguments() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let local = home.join(".local/bin");
        fs::create_dir_all(&local).unwrap();
        let path = std::env::join_paths([Path::new(""), Path::new("."), home]).unwrap();
        let find = |app: Companion| app.find_in(Some(&path), Some(home));
        let make = |dir: &Path, name| {
            let p = dir.join(name);
            fs::write(&p, "#!/bin/sh\ntest \"$#\" = 0\n").unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
            p
        };
        make(home, "roomcal");
        assert_eq!(find(Companion::Roomcal), None);
        let first = make(home, "audivane-roomcal");
        let fallback = make(&local, "audivane-roomcal");
        assert_eq!(find(Companion::Roomcal), Some(first.clone()));
        fs::set_permissions(first, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(find(Companion::Roomcal), Some(fallback));
        let speaker = make(&local, "audivane-speaker-lab");
        assert_eq!(find(Companion::SpeakerLab), Some(speaker.clone()));
        assert!(launch(&speaker).unwrap().wait().unwrap().success());
        assert!(serde_json::from_str::<Companion>(r#""other""#).is_err());
    }

    #[test]
    fn library_skips_links_directories_and_other_formats() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        assert_eq!(data_home(Some(d.into()), None).as_deref(), Some(d));
        assert_eq!(
            data_home(Some("relative".into()), Some(d.into())),
            Some(d.join(".local/share"))
        );
        fs::create_dir(d.join("other.json")).unwrap();
        for name in ["z.JSON", "a.json", "old.json.tmp", "test.sofa"] {
            fs::write(d.join(name), "{}").unwrap();
        }
        symlink(d.join("a.json"), d.join("link.json")).unwrap();
        symlink(d, d.join("speaker")).unwrap();
        assert_eq!(
            entries(d, "json", None),
            [
                d.join("a.json").to_str().unwrap(),
                d.join("z.JSON").to_str().unwrap()
            ]
        );
        assert_eq!(entries(d, "sofa", None).len(), 1);
        assert!(entries(&d.join("speaker"), "json", None).is_empty());
        assert!(entries(&d.join("missing"), "json", None).is_empty());
    }

    #[test]
    fn only_matching_recorded_channels_are_listed() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("audivane/library");
        let d = root.join("hrtf");
        fs::create_dir_all(&d).unwrap();
        for channels in [1, 2, 4] {
            let spec = hound::WavSpec {
                channels,
                sample_rate: 48000,
                bits_per_sample: 32,
                sample_format: hound::SampleFormat::Float,
            };
            let mut w = hound::WavWriter::create(d.join(format!("{channels}.WAV")), spec).unwrap();
            for _ in 0..channels {
                w.write_sample(0.1_f32).unwrap();
            }
            w.finalize().unwrap();
        }
        fs::write(d.join("broken.wav"), "invalid").unwrap();
        symlink(d.join("4.WAV"), d.join("link.wav")).unwrap();
        fs::write(d.join("angles.sofa"), b"fixture").unwrap();
        let library = discover_in(Some(tmp.path().to_owned()));
        assert_eq!(
            library.hrtf,
            [
                d.join("4.WAV").to_str().unwrap(),
                d.join("angles.sofa").to_str().unwrap()
            ]
        );
        assert!(library.brir.is_empty());
        for n in [2, 4] {
            assert_eq!(
                entries(&d, "wav", Some(n)),
                [d.join(format!("{n}.WAV")).to_str().unwrap()]
            );
        }
    }
}
