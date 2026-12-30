//! `avdsp web`: pair phones and other computers with the web gateway, list
//! and unpair them. A thin client of the gateway's admin socket
//! (`<runtime dir>/audivane-web.sock`, owner-only); the gateway keeps the
//! pairing state.
//!
//! `avdsp web setup` and `avdsp web off` turn the box on and off for the
//! gateway: see [`setup`] (shared) and its per-platform halves.

use anyhow::{Context, Result, bail};
use audivane_platform::transport::Stream;
use clap::Subcommand;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[cfg(windows)]
mod firewall;
#[cfg(target_os = "linux")]
mod firewall_linux;
mod setup;
#[cfg(target_os = "linux")]
mod setup_linux;
#[cfg(windows)]
mod setup_windows;

const ADMIN_SOCKET: &str = "audivane-web.sock";

#[derive(clap::Args, Debug)]
pub struct WebArgs {
    #[command(subcommand)]
    pub command: WebCommand,
}

#[derive(Subcommand, Debug)]
pub enum WebCommand {
    /// Show a pairing code with its link and QR code. Open the link (or scan
    /// the code) on the phone or computer to pair; the code works once, for
    /// ten minutes.
    Pair {
        /// Draw the QR code for a light terminal background.
        #[arg(long)]
        invert: bool,
    },
    /// List the paired devices.
    Devices,
    /// Unpair a device by its id (see `avdsp web devices`), or `all`.
    Revoke {
        /// A device id, or `all`.
        id: String,
    },
    /// Show whether the gateway runs, its addresses and paired devices.
    Status,
    /// Make this computer a headless Audivane box: check the sound setup,
    /// keep your services running without a login, start the engine and the
    /// gateway, then show a pairing code. Safe to run again.
    Setup(setup::SetupArgs),
    /// Show what this computer still needs before a phone can control it.
    /// Changes nothing.
    Check(setup::CheckArgs),
    /// Run one step of `setup`, as setup runs it after a yes, and report
    /// it: what `check --json` marks `can_fix`, and `on` for the desktop
    /// app's Turn on.
    Fix(setup::FixArgs),
    /// Stop the gateway and do not start it at boot. The engine, paired
    /// devices and uploaded files stay as they are.
    Off(setup::OffArgs),
    /// The Windows installer's steps for the gateway.
    #[command(hide = true)]
    Installer {
        #[arg(value_enum)]
        step: setup::InstallerStep,
    },
}

pub fn run(args: WebArgs) -> Result<i32> {
    match args.command {
        WebCommand::Setup(a) => return setup::setup(a),
        WebCommand::Check(a) => return setup::check(a),
        WebCommand::Fix(a) => return setup::fix(a),
        WebCommand::Off(a) => return setup::off(a),
        WebCommand::Installer { step } => return setup::installer(step),
        _ => {}
    }
    let path = admin_socket()?;
    let (method, params) = match &args.command {
        WebCommand::Pair { invert } => ("pair", Some(json!({"invert": invert}))),
        WebCommand::Devices => ("devices", None),
        WebCommand::Revoke { id } => ("revoke", Some(json!({"id": id}))),
        WebCommand::Status => ("status", None),
        WebCommand::Setup(_)
        | WebCommand::Check(_)
        | WebCommand::Fix(_)
        | WebCommand::Off(_)
        | WebCommand::Installer { .. } => {
            unreachable!("handled above")
        }
    };
    #[allow(unused_mut)]
    let mut reply = call(&path, method, params)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    #[cfg(windows)]
    if matches!(args.command, WebCommand::Pair { .. })
        && !audivane_platform::service::web::console_draws_half_blocks()
    {
        reply["qr_text"] = Value::String(String::new());
        println!(
            "This console cannot draw the QR code; open the link on the phone. Windows Terminal can draw it."
        );
    }
    let text = match args.command {
        WebCommand::Pair { .. } => format_pair(&reply),
        WebCommand::Devices => format_devices(&reply, now),
        WebCommand::Revoke { id } if id == "all" => "Unpaired every device.\n".to_string(),
        WebCommand::Revoke { .. } => "Unpaired.\n".to_string(),
        WebCommand::Status => format_status(&reply),
        WebCommand::Setup(_)
        | WebCommand::Check(_)
        | WebCommand::Fix(_)
        | WebCommand::Off(_)
        | WebCommand::Installer { .. } => {
            unreachable!("handled above")
        }
    };
    print!("{text}");
    Ok(0)
}

pub(crate) fn admin_socket() -> Result<PathBuf> {
    let dir = audivane_platform::paths::runtime_dir()
        .context("no runtime folder (XDG_RUNTIME_DIR is not set)")?;
    Ok(dir.join(ADMIN_SOCKET))
}

fn not_running(path: &Path) -> anyhow::Error {
    let hint = if cfg!(target_os = "linux") {
        " Turn it on with `avdsp web setup`, or start it with `systemctl --user start audivane-web`."
    } else if cfg!(windows) {
        " Turn it on with `avdsp web setup`."
    } else {
        ""
    };
    anyhow::anyhow!(
        "the web gateway is not running (nothing answers at {}).{hint}",
        path.display()
    )
}

/// One request on the admin socket.
pub(crate) fn call(path: &Path, method: &str, params: Option<Value>) -> Result<Value> {
    let stream = Stream::connect(path).map_err(|_| not_running(path))?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    let mut req = json!({"id": 1, "method": method});
    if let Some(p) = params {
        req["params"] = p;
    }
    let mut writer = stream.try_clone()?;
    writeln!(writer, "{req}")?;
    writer.flush()?;
    let mut line = String::new();
    BufReader::new(stream)
        .read_line(&mut line)
        .context("no answer from the web gateway")?;
    let reply: Value =
        serde_json::from_str(line.trim()).context("a bad answer from the web gateway")?;
    if let Some(e) = reply.get("error") {
        let message = e.get("message").and_then(Value::as_str).unwrap_or("error");
        bail!("{message}");
    }
    Ok(reply.get("ok").cloned().unwrap_or(Value::Null))
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

/// The QR code, the links, then the address and code to type by hand.
pub(crate) fn format_pair(v: &Value) -> String {
    let code = s(v, "code");
    let mut out = String::new();
    out.push_str(s(v, "qr_text"));
    let urls: Vec<&str> = v
        .get("urls")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    for u in &urls {
        out.push_str(u);
        out.push('\n');
    }
    if let Some(first) = urls.first() {
        let origin = first.split("/p/").next().unwrap_or(first);
        let spaced = if code.len() == 6 {
            format!("{} {}", &code[..3], &code[3..])
        } else {
            code.to_string()
        };
        out.push_str(&format!("Or open {origin} and enter {spaced}\n"));
    }
    let minutes = v.get("expires_in_s").and_then(Value::as_u64).unwrap_or(600) / 60;
    out.push_str(&format!("The code works once, for {minutes} minutes.\n"));
    out
}

fn ago(t: u64, now: u64) -> String {
    let d = now.saturating_sub(t);
    match d {
        0..60 => "just now".into(),
        60..3600 => format!("{} min ago", d / 60),
        3600..86_400 => format!("{} h ago", d / 3600),
        _ => format!("{} days ago", d / 86_400),
    }
}

pub(crate) fn format_devices(v: &Value, now: u64) -> String {
    let list = v.as_array().cloned().unwrap_or_default();
    if list.is_empty() {
        return "No paired devices. Pair one with `avdsp web pair`.\n".into();
    }
    let width = list
        .iter()
        .map(|d| s(d, "name").chars().count())
        .max()
        .unwrap_or(4)
        .max(4);
    let mut out = format!(
        "{:<width$}  {:<8}  {:<14}  {}\n",
        "Name", "Id", "Last seen", "Paired"
    );
    for d in &list {
        let seen = if d.get("online").and_then(Value::as_bool) == Some(true) {
            "online now".to_string()
        } else {
            ago(d.get("last_seen").and_then(Value::as_u64).unwrap_or(0), now)
        };
        let created = ago(d.get("created").and_then(Value::as_u64).unwrap_or(0), now);
        out.push_str(&format!(
            "{:<width$}  {:<8}  {:<14}  {}\n",
            s(d, "name"),
            s(d, "id"),
            seen,
            created
        ));
    }
    out
}

pub(crate) fn format_status(v: &Value) -> String {
    let port = v.get("port").and_then(Value::as_u64).unwrap_or(0);
    let engine = s(v, "engine");
    let mut out = format!(
        "Web gateway {} on port {port}, engine {}.\n",
        s(v, "version"),
        if engine == "up" {
            "running"
        } else {
            "not running"
        }
    );
    let addrs: Vec<&str> = v
        .get("addresses")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    for a in &addrs {
        out.push_str(&format!("Open http://{a}:{port}\n"));
    }
    let host = s(v, "hostname");
    if !host.is_empty() {
        let short = host.split('.').next().unwrap_or(host);
        out.push_str(&format!(
            "Or http://{short}.local:{port} where the network resolves it\n"
        ));
    }
    let n = v.get("devices").and_then(Value::as_u64).unwrap_or(0);
    out.push_str(&match n {
        0 => "No paired devices. Pair one with `avdsp web pair`.\n".to_string(),
        1 => "1 paired device.\n".to_string(),
        n => format!("{n} paired devices.\n"),
    });
    out
}
