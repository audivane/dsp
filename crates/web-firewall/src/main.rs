//! `audivane-web-firewall open <port>` or `audivane-web-firewall close
//! <port>`: open or close the web gateway's TCP port in firewalld or ufw.
//!
//! Runs as root, through `sudo` or `pkexec` (polkit action
//! `org.audivane.dsp.web-firewall`), so its inputs are kept small:
//!
//! - The arguments are exactly `open <port>` or `close <port>`, the port in
//!   plain decimal from 1024 to 65535. Anything else exits 2.
//! - It reads no environment, no files and no standard input.
//! - It runs only `firewall-cmd` or `ufw`, found in `/usr/bin` or
//!   `/usr/sbin`, with fixed argument lists, no shell, an empty
//!   environment apart from a fixed `PATH` and `LC_ALL=C`, standard input
//!   closed and `/` as the working folder.
//!
//! It prints one JSON line (see `Outcome::to_json`) and exits 0, or 1 when a
//! firewall command failed (the line says which and what was changed by
//! then).

use audivane_web_firewall::{Kind, Ran, apply, parse_args};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

/// The only folders a firewall program is taken from.
const DIRS: [&str; 2] = ["/usr/sbin", "/usr/bin"];

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let Some((action, port)) = parse_args(&args) else {
        eprintln!("usage: audivane-web-firewall open|close <port, 1024 to 65535>");
        return ExitCode::from(2);
    };
    let outcome = apply(action, port, &mut |kind, args| {
        find(kind).map(|program| run(&program, args))
    });
    println!("{}", outcome.to_json(action, port));
    if outcome.error.is_some() {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

/// The firewall's program in the system's own folders.
fn find(kind: Kind) -> Option<PathBuf> {
    DIRS.iter()
        .map(|d| Path::new(d).join(kind.program()))
        .find(|p| executable(p))
}

#[cfg(unix)]
fn executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn executable(path: &Path) -> bool {
    path.is_file()
}

fn run(program: &Path, args: &[String]) -> Ran {
    match Command::new(program)
        .args(args)
        .env_clear()
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .env("LC_ALL", "C")
        .current_dir("/")
        .stdin(Stdio::null())
        .output()
    {
        Ok(o) => Ran {
            code: o.status.code(),
            stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
        },
        Err(e) => Ran {
            code: None,
            stdout: String::new(),
            stderr: e.to_string(),
        },
    }
}
