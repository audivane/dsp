use super::super::firewall_linux;
use super::super::setup::{Ceiling, Out};
use anyhow::Result;
use serde_json::Value;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// A character device in `/dev/snd`.
#[derive(Clone, Debug)]
pub(in crate::web) struct Node {
    pub path: PathBuf,
    /// The owning group's name.
    pub group: String,
    /// Permission bits.
    pub mode: u32,
}

/// The system, as the steps see it.
pub(in crate::web) trait Host {
    /// Run a program and wait for it.
    fn run(&self, program: &str, args: &[&str]) -> Out;
    /// `$XDG_RUNTIME_DIR`, when set.
    fn runtime_dir(&self) -> Option<PathBuf>;
    fn exists(&self, path: &Path) -> bool;
    /// The sound card control devices (`/dev/snd/controlC*`).
    fn sound_controls(&self) -> Vec<Node>;
    /// Whether this process can open `path` for reading and writing.
    fn can_open(&self, path: &Path) -> bool;
    /// Set the engine's volume ceiling when `set` is given, then return the
    /// ceiling in force. Waits up to `wait` for the engine to answer.
    fn ceiling(&self, set: Option<Ceiling>, wait: Duration) -> Result<Option<f64>, String>;
    /// The gateway's `pair` reply. Waits up to `wait` for its admin socket.
    fn pair(&self, invert: bool, wait: Duration) -> Result<Value, String>;
    /// The port the gateway listens on, from its status. Waits up to `wait`
    /// for its admin socket.
    fn gateway_port(&self, wait: Duration) -> Result<u16, String>;
    /// The port in `web.json`, or the default.
    fn configured_port(&self) -> u16;
    /// A text file's contents.
    fn read(&self, path: &Path) -> Option<String>;
    /// Whether `path` is known not to exist (false when that cannot be
    /// told, as behind a folder this login cannot search).
    fn missing(&self, path: &Path) -> bool;
    /// A program's absolute path in the system's own folders.
    fn which(&self, program: &str) -> Option<String>;
    /// Standard input and output are both a terminal.
    fn is_terminal(&self) -> bool;
    /// Ask a yes or no question on the terminal. Yes is the default.
    fn ask(&self, question: &str) -> bool;
    /// Run a program on the terminal's input and error output, so sudo can
    /// ask for the password there. Its standard output is captured.
    fn run_attached(&self, program: &str, args: &[&str]) -> Out;
    /// The firewall record in this user's state folder
    /// (`firewall_linux::RECORD`), when it can be read.
    fn record(&self) -> Option<String>;
    /// Write the firewall record, or (None) remove it. A failure is logged
    /// and otherwise ignored.
    fn set_record(&self, text: Option<&str>);
}

/// A host for `--json`: no terminal, so nothing is asked and root goes
/// through `pkexec`.
pub(super) struct Quiet<'a>(pub(super) &'a dyn Host);

impl Host for Quiet<'_> {
    fn run(&self, program: &str, args: &[&str]) -> Out {
        self.0.run(program, args)
    }
    fn runtime_dir(&self) -> Option<PathBuf> {
        self.0.runtime_dir()
    }
    fn exists(&self, path: &Path) -> bool {
        self.0.exists(path)
    }
    fn sound_controls(&self) -> Vec<Node> {
        self.0.sound_controls()
    }
    fn can_open(&self, path: &Path) -> bool {
        self.0.can_open(path)
    }
    fn ceiling(&self, set: Option<Ceiling>, wait: Duration) -> Result<Option<f64>, String> {
        self.0.ceiling(set, wait)
    }
    fn pair(&self, invert: bool, wait: Duration) -> Result<Value, String> {
        self.0.pair(invert, wait)
    }
    fn gateway_port(&self, wait: Duration) -> Result<u16, String> {
        self.0.gateway_port(wait)
    }
    fn configured_port(&self) -> u16 {
        self.0.configured_port()
    }
    fn read(&self, path: &Path) -> Option<String> {
        self.0.read(path)
    }
    fn missing(&self, path: &Path) -> bool {
        self.0.missing(path)
    }
    fn which(&self, program: &str) -> Option<String> {
        self.0.which(program)
    }
    fn is_terminal(&self) -> bool {
        false
    }
    fn ask(&self, _question: &str) -> bool {
        false
    }
    fn run_attached(&self, program: &str, args: &[&str]) -> Out {
        self.0.run(program, args)
    }
    fn record(&self) -> Option<String> {
        self.0.record()
    }
    fn set_record(&self, text: Option<&str>) {
        self.0.set_record(text)
    }
}

/// The real system.
pub(super) struct RealHost;

impl Host for RealHost {
    fn run(&self, program: &str, args: &[&str]) -> Out {
        super::super::setup::run_program(program, args)
    }

    fn runtime_dir(&self) -> Option<PathBuf> {
        std::env::var_os("XDG_RUNTIME_DIR")
            .filter(|d| !d.is_empty())
            .map(PathBuf::from)
    }

    fn exists(&self, path: &Path) -> bool {
        path.exists()
    }

    fn sound_controls(&self) -> Vec<Node> {
        use std::os::unix::fs::MetadataExt;
        let Ok(dir) = std::fs::read_dir("/dev/snd") else {
            return Vec::new();
        };
        let mut nodes: Vec<Node> = dir
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("controlC"))
            .filter_map(|e| {
                let m = e.metadata().ok()?;
                let gid = m.gid().to_string();
                let name = self.run("getent", &["group", &gid]).stdout;
                let group = name
                    .split(':')
                    .next()
                    .filter(|g| !g.is_empty())
                    .unwrap_or(&gid);
                Some(Node {
                    path: e.path(),
                    group: group.to_string(),
                    mode: m.mode() & 0o7777,
                })
            })
            .collect();
        nodes.sort_by(|a, b| a.path.cmp(&b.path));
        nodes
    }

    fn can_open(&self, path: &Path) -> bool {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .is_ok()
    }

    fn ceiling(&self, set: Option<Ceiling>, wait: Duration) -> Result<Option<f64>, String> {
        super::super::setup::engine_ceiling(set, wait)
    }

    fn pair(&self, invert: bool, wait: Duration) -> Result<Value, String> {
        super::super::setup::gateway_pair(invert, wait)
    }

    fn gateway_port(&self, wait: Duration) -> Result<u16, String> {
        super::super::setup::gateway_port(wait)
    }

    fn configured_port(&self) -> u16 {
        super::super::setup::configured_port()
    }

    fn read(&self, path: &Path) -> Option<String> {
        std::fs::read_to_string(path).ok()
    }

    fn missing(&self, path: &Path) -> bool {
        path.try_exists().is_ok_and(|e| !e)
    }

    fn which(&self, program: &str) -> Option<String> {
        use std::os::unix::fs::PermissionsExt;
        // The system's own folders, not `PATH`: the result runs as root, and
        // a folder the user can write to must not supply it. (ufw also sits
        // in `/usr/sbin`, which many logins do not have on `PATH`.)
        ["/usr/bin", "/usr/sbin", "/bin", "/sbin"]
            .iter()
            .map(|d| Path::new(d).join(program))
            .find(|p| {
                std::fs::metadata(p)
                    .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            })
            .and_then(|p| p.to_str().map(str::to_string))
    }

    fn is_terminal(&self) -> bool {
        use std::io::IsTerminal;
        std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
    }

    fn ask(&self, question: &str) -> bool {
        use std::io::BufRead;
        let mut stdout = std::io::stdout();
        let _ = write!(stdout, "{question} [Y/n] ");
        let _ = stdout.flush();
        let mut line = String::new();
        match std::io::stdin().lock().read_line(&mut line) {
            Ok(0) | Err(_) => {
                let _ = writeln!(stdout);
                false
            }
            Ok(_) => matches!(line.trim().to_ascii_lowercase().as_str(), "" | "y" | "yes"),
        }
    }

    fn run_attached(&self, program: &str, args: &[&str]) -> Out {
        use std::process::{Command, Stdio};
        match Command::new(program)
            .args(args)
            .stdin(Stdio::inherit())
            .stderr(Stdio::inherit())
            .stdout(Stdio::piped())
            .output()
        {
            Ok(o) => Out {
                code: o.status.code(),
                stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
                stderr: String::new(),
            },
            Err(e) => Out {
                code: None,
                stdout: String::new(),
                stderr: format!("{program}: {e}"),
            },
        }
    }

    fn record(&self) -> Option<String> {
        let dir = audivane_platform::paths::state_dir()?;
        std::fs::read_to_string(dir.join(firewall_linux::RECORD)).ok()
    }

    fn set_record(&self, text: Option<&str>) {
        let Some(dir) = audivane_platform::paths::state_dir() else {
            eprintln!("No state folder for the firewall record (no home folder is set).");
            return;
        };
        let path = dir.join(firewall_linux::RECORD);
        let done = match text {
            Some(text) => {
                // A new file, then a rename: never half a record.
                let tmp = dir.join(format!("{}.tmp", firewall_linux::RECORD));
                std::fs::create_dir_all(&dir)
                    .and_then(|()| std::fs::write(&tmp, text))
                    .and_then(|()| std::fs::rename(&tmp, &path))
            }
            None => match std::fs::remove_file(&path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                r => r,
            },
        };
        if let Err(e) = done {
            eprintln!(
                "Could not update the firewall record {}: {e}",
                path.display()
            );
        }
    }
}
