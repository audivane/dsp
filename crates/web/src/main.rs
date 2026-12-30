//! `audivane-web [--ui DIR] [--port N] [--socket PATH]`
//!
//! On Windows it is a program without a console window, started by its
//! scheduled task at logon: it writes its log to `web.log` in the state
//! folder. Started from a terminal, it writes there instead.

#![cfg_attr(windows, windows_subsystem = "windows")]

use std::path::PathBuf;

const USAGE: &str = "usage: audivane-web [--ui DIR] [--port N] [--socket PATH]

  --ui DIR       the built web UI (default: the packaged one)
  --port N       listen on port N (default: web.json, else 7380)
  --socket PATH  the engine socket (default: the engine's own)";

fn parse() -> Result<audivane_web::Args, String> {
    let mut args = audivane_web::Args::default();
    let mut it = std::env::args_os().skip(1);
    while let Some(a) = it.next() {
        let a = a.to_string_lossy().into_owned();
        let mut value = || it.next().ok_or_else(|| format!("{a} needs a value"));
        match a.as_str() {
            "--ui" => args.ui = Some(PathBuf::from(value()?)),
            "--socket" => args.socket = Some(PathBuf::from(value()?)),
            "--port" => {
                let v = value()?;
                let p = v
                    .to_string_lossy()
                    .parse::<u16>()
                    .ok()
                    .filter(|p| *p != 0)
                    .ok_or("--port needs a number from 1 to 65535")?;
                args.port = Some(p);
            }
            "--version" | "-V" => {
                println!("audivane-web {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            "--help" | "-h" => {
                println!("{USAGE}");
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument {other}")),
        }
    }
    Ok(args)
}

fn main() {
    let mut log =
        env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"));
    log.format_timestamp(None);
    #[cfg(windows)]
    win::log_target(&mut log);
    log.init();
    let args = match parse() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("audivane-web: {e}\n\n{USAGE}");
            std::process::exit(2);
        }
    };
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("avweb")
        .enable_all()
        .build()
        .expect("start the async runtime");
    if let Err(e) = rt.block_on(audivane_web::run(args)) {
        // Windows: the log is the only place a task's error shows.
        #[cfg(windows)]
        log::error!("{e:#}");
        eprintln!("audivane-web: {e:#}");
        std::process::exit(1);
    }
}

#[cfg(windows)]
mod win {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE,
        SetStdHandle,
    };

    /// Write to the terminal that started the program, if one did:
    /// attach to its console and point the standard handles that have
    /// nowhere to go at it. False without a terminal (the task).
    fn attach_terminal() -> bool {
        // SAFETY: plain Win32 calls; the console handle is leaked on
        // purpose, as the standard handles it becomes live as long as the
        // process.
        unsafe {
            if AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
                return false;
            }
            for which in [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
                let h = GetStdHandle(which);
                if (h.is_null() || h == windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE)
                    && let Ok(f) = std::fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .open("CONOUT$")
                {
                    SetStdHandle(which, f.as_raw_handle());
                    std::mem::forget(f);
                }
            }
        }
        true
    }

    /// Without a terminal the log goes to `web.log` in the state folder,
    /// with times; one over 1 MiB becomes `web.log.1` first.
    pub fn log_target(log: &mut env_logger::Builder) {
        if attach_terminal() {
            return;
        }
        let Some(path) = audivane_platform::service::web::log_path() else {
            return;
        };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if std::fs::metadata(&path)
            .is_ok_and(|m| m.len() > audivane_platform::service::LOG_ROTATE_BYTES)
        {
            let _ = std::fs::rename(&path, path.with_extension("log.1"));
        }
        if let Ok(f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        {
            log.format_timestamp_secs();
            log.target(env_logger::Target::Pipe(Box::new(f)));
        }
    }
}
