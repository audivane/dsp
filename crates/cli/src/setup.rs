//! `avdsp setup` (hidden): the per-user steps the Windows installer runs
//! after copying the files and before removing them
//! (`packaging/windows/hooks.nsh`). See `audivane_platform::install`.
//!
//! - `install`: put the `bin` folder on the user's PATH, register the
//!   engine's scheduled task, start the app in the tray at login, and start
//!   the engine, each as the last uninstall left it (all on for a first
//!   install).
//! - `uninstall`: save those choices, stop the engine, remove its task, the
//!   PATH entry and the Run value. The config stays; the uninstaller
//!   removes it only when asked to.
//!
//! Every step runs even when an earlier one fails; the exit code is 1 if
//! any failed. The installer shows the output in its details list.

use anyhow::Result;
use clap::Subcommand;

#[derive(clap::Args, Debug)]
pub struct SetupArgs {
    #[command(subcommand)]
    pub command: SetupCommand,
}

#[derive(Subcommand, Debug, Clone, Copy)]
pub enum SetupCommand {
    /// After the installer copied the files.
    Install,
    /// Before the uninstaller removes the files.
    Uninstall,
}

pub fn run(args: SetupArgs) -> Result<i32> {
    imp::run(args.command)
}

#[cfg(not(windows))]
mod imp {
    use super::SetupCommand;
    use anyhow::{Result, bail};

    pub fn run(_command: SetupCommand) -> Result<i32> {
        bail!(
            "`avdsp setup` is for the Windows installer; Linux packages set up the engine themselves"
        )
    }
}

#[cfg(windows)]
mod imp {
    use super::SetupCommand;
    use anyhow::{Context, Result, bail};
    use audivane_platform::autostart;
    use audivane_platform::install::{
        APP_EXE, Choices, add_to_user_path, choices_path, remove_from_user_path,
    };
    use audivane_platform::service::{SUPERVISOR_EXE, task};
    use std::path::{Path, PathBuf};

    /// Runs the steps and remembers whether any failed.
    #[derive(Default)]
    struct Steps {
        failed: bool,
    }

    impl Steps {
        fn run(&mut self, what: &str, r: Result<String, String>) {
            match r {
                Ok(done) => println!("{done}"),
                Err(e) => {
                    self.failed = true;
                    println!("{what}: {e}");
                }
            }
        }

        fn code(&self) -> i32 {
            i32::from(self.failed)
        }
    }

    /// This program's folder (the install's `bin`).
    fn bin_dir() -> Result<PathBuf> {
        let exe = std::env::current_exe().context("cannot find this program")?;
        let exe = exe.canonicalize().unwrap_or(exe);
        let dir = exe.parent().context("this program has no folder")?;
        Ok(plain(dir))
    }

    /// Without the `\\?\` prefix `canonicalize` adds, which PATH and Task
    /// Scheduler entries do not use.
    fn plain(p: &Path) -> PathBuf {
        let s = p.to_string_lossy();
        match s.strip_prefix(r"\\?\") {
            Some(rest) if !rest.starts_with("UNC\\") => PathBuf::from(rest),
            _ => p.to_path_buf(),
        }
    }

    pub fn run(command: SetupCommand) -> Result<i32> {
        let bin = bin_dir()?;
        match command {
            SetupCommand::Install => install(&bin),
            SetupCommand::Uninstall => uninstall(&bin),
        }
    }

    fn install(bin: &Path) -> Result<i32> {
        let supervisor = bin.join(SUPERVISOR_EXE);
        if !supervisor.is_file() {
            bail!("{} is missing", supervisor.display());
        }
        let app = bin.parent().map(|d| d.join(APP_EXE));
        let saved = choices_path().filter(|p| p.is_file());
        let choices = saved
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .map_or_else(Choices::default, |t| Choices::parse(&t));
        if saved.is_some() {
            println!("restoring the previous install's settings");
        }
        let mut steps = Steps::default();

        steps.run(
            "PATH",
            add_to_user_path(bin).map(|added| {
                if added {
                    format!("added {} to your PATH", bin.display())
                } else {
                    format!("{} is on your PATH already", bin.display())
                }
            }),
        );
        steps.run(
            "engine task",
            task::install(&supervisor, choices.engine_at_logon).and_then(|()| {
                Ok(format!(
                    "registered the task \"{}\" ({})",
                    task::name()?,
                    if choices.engine_at_logon {
                        "starts the engine at login"
                    } else {
                        "start at login off"
                    }
                ))
            }),
        );
        let app_at_logon = match (&app, choices.app_at_logon) {
            (Some(app), true) if app.is_file() => {
                autostart::enable(app).map(|()| "the app starts in the tray at login".to_string())
            }
            (Some(_), true) => Err(format!("{APP_EXE} is missing")),
            _ => autostart::disable().map(|()| "the app does not start at login".to_string()),
        };
        steps.run("start at login", app_at_logon);
        if choices.engine_running {
            steps.run("engine", task::start(&supervisor));
        }
        if let Some(p) = saved
            && !steps.failed
        {
            let _ = std::fs::remove_file(p);
        }
        Ok(steps.code())
    }

    fn uninstall(bin: &Path) -> Result<i32> {
        let mut steps = Steps::default();
        let choices = Choices {
            engine_at_logon: task::at_logon().unwrap_or(false),
            engine_running: task::supervisor_running() || task::engine_answers(),
            app_at_logon: autostart::is_enabled(),
        };
        steps.run(
            "saving settings",
            choices_path()
                .ok_or_else(|| "there is no local app data folder".to_string())
                .and_then(|p| {
                    if let Some(dir) = p.parent() {
                        std::fs::create_dir_all(dir)
                            .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
                    }
                    std::fs::write(&p, choices.render())
                        .map_err(|e| format!("cannot write {}: {e}", p.display()))?;
                    Ok(format!(
                        "saved the start-at-login settings in {}",
                        p.display()
                    ))
                }),
        );
        // An engine started some other way (by hand from this folder)
        // would keep its files in use.
        if choices.engine_running {
            steps.run("engine", task::stop());
        }
        steps.run(
            "engine task",
            task::uninstall().map(|removed| {
                if removed {
                    "removed the engine's task".to_string()
                } else {
                    "there was no engine task".to_string()
                }
            }),
        );
        steps.run(
            "PATH",
            remove_from_user_path(bin).map(|removed| {
                if removed {
                    format!("removed {} from your PATH", bin.display())
                } else {
                    format!("{} was not on your PATH", bin.display())
                }
            }),
        );
        steps.run(
            "start at login",
            autostart::disable().map(|()| "removed the app's start at login".to_string()),
        );
        Ok(steps.code())
    }
}
