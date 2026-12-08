//! `avdsp service`: the engine running in the background for this user.
//!
//! Linux: the systemd user unit `audivane-dsp.service` (`systemctl --user`).
//! Windows: the per-user scheduled task that runs the engine's supervisor
//! (`audivane_platform::service`), registered on first use.

use anyhow::Result;
use clap::Subcommand;

#[derive(clap::Args, Debug)]
pub struct ServiceArgs {
    #[command(subcommand)]
    pub command: ServiceCommand,
}

#[derive(Subcommand, Debug, Clone, Copy)]
pub enum ServiceCommand {
    /// Show whether the engine runs and whether it starts at login (exit 3
    /// when it does not run, like `systemctl status`).
    Status,
    /// Start the engine.
    Start,
    /// Stop the engine (it restores what it changed first).
    Stop,
    /// Stop the engine and start it again.
    Restart,
    /// Start the engine every time you log in (it does not start it now).
    Enable,
    /// Do not start the engine at login (it does not stop it now).
    Disable,
    /// Windows: register the engine's scheduled task for this user, with
    /// the start at login on (or off with --no-login). `start` registers it
    /// when needed, so this is only for installers and tests.
    Install {
        /// Register it without the start at login.
        #[arg(long)]
        no_login: bool,
    },
    /// Windows: stop the engine and remove its scheduled task.
    Uninstall,
}

pub fn run(args: ServiceArgs) -> Result<i32> {
    imp::run(args.command)
}

#[cfg(not(windows))]
mod imp {
    use super::ServiceCommand;
    use anyhow::{Context, Result, bail};

    const UNIT: &str = "audivane-dsp.service";

    pub fn run(command: ServiceCommand) -> Result<i32> {
        let verb = match command {
            ServiceCommand::Status => "status",
            ServiceCommand::Start => "start",
            ServiceCommand::Stop => "stop",
            ServiceCommand::Restart => "restart",
            ServiceCommand::Enable => "enable",
            ServiceCommand::Disable => "disable",
            ServiceCommand::Install { .. } | ServiceCommand::Uninstall => bail!(
                "on Linux the package installs and removes the engine's systemd user unit \
                 ({UNIT}); use `avdsp service enable` or `disable` for the start at login"
            ),
        };
        let mut cmd = std::process::Command::new("systemctl");
        cmd.args(["--user", verb, UNIT]);
        if verb == "status" {
            cmd.arg("--no-pager");
        }
        let status = cmd
            .status()
            .context("cannot run systemctl (is this a systemd system?)")?;
        Ok(status.code().unwrap_or(1))
    }
}

#[cfg(windows)]
mod imp {
    use super::ServiceCommand;
    use anyhow::{Result, anyhow};
    use audivane_platform::service::{log_path, task};

    fn checked(r: Result<String, String>) -> Result<i32> {
        let done = r.map_err(|e| anyhow!(e))?;
        println!("{done}");
        Ok(0)
    }

    pub fn run(command: ServiceCommand) -> Result<i32> {
        match command {
            ServiceCommand::Status => status(),
            ServiceCommand::Start => checked(task::start(
                &task::default_supervisor().map_err(|e| anyhow!(e))?,
            )),
            ServiceCommand::Stop => checked(task::stop()),
            ServiceCommand::Restart => checked(task::restart(
                &task::default_supervisor().map_err(|e| anyhow!(e))?,
            )),
            ServiceCommand::Enable | ServiceCommand::Disable => {
                let on = matches!(command, ServiceCommand::Enable);
                let supervisor = task::default_supervisor().map_err(|e| anyhow!(e))?;
                task::set_at_logon(&supervisor, on).map_err(|e| anyhow!(e))?;
                println!(
                    "the engine {} at login",
                    if on { "starts" } else { "no longer starts" }
                );
                Ok(0)
            }
            ServiceCommand::Install { no_login } => {
                let supervisor = task::default_supervisor().map_err(|e| anyhow!(e))?;
                task::install(&supervisor, !no_login).map_err(|e| anyhow!(e))?;
                println!(
                    "registered the task \"{}\" ({})",
                    task::name().map_err(|e| anyhow!(e))?,
                    if no_login {
                        "start it with `avdsp service start`"
                    } else {
                        "it starts the engine at login"
                    }
                );
                Ok(0)
            }
            ServiceCommand::Uninstall => {
                if task::uninstall().map_err(|e| anyhow!(e))? {
                    println!("stopped the engine and removed its task");
                } else {
                    println!("there is no engine task for this user");
                }
                Ok(0)
            }
        }
    }

    fn status() -> Result<i32> {
        let name = task::name().map_err(|e| anyhow!(e))?;
        let Some(info) = task::query().map_err(|e| anyhow!(e))? else {
            if task::engine_answers() {
                println!("task:      none (the engine runs, started some other way)");
                return Ok(0);
            }
            println!("task:      none; `avdsp service start` registers and starts it");
            return Ok(3);
        };
        println!("task:      {name}");
        if let Some(c) = &info.command {
            println!("runs:      {c}");
        }
        println!("at login:  {}", if info.at_logon { "yes" } else { "no" });
        let (answers, supervised) = (task::engine_answers(), task::supervisor_running());
        let state = match (answers, supervised) {
            (true, true) => "running",
            (true, false) => "running, but not from its task",
            (false, true) => "starting, or not answering",
            (false, false) => "stopped",
        };
        println!("engine:    {state}");
        if let Some(log) = log_path() {
            println!("log:       {}", log.display());
        }
        if !answers && !supervised {
            if let Some(reason) = audivane_platform::service::last_logged_error() {
                println!("last error: {reason}");
            }
            return Ok(3);
        }
        Ok(if answers { 0 } else { 3 })
    }
}
