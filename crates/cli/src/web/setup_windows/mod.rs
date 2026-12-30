//! `avdsp web setup`, `avdsp web check`, `avdsp web off` and the
//! installer's gateway steps on Windows.
//!
//! Windows has no session-less services for a user: the engine and the
//! gateway run in the user's signed-in session, each from a per-user
//! scheduled task at logon. A box without a screen signs in on its own and
//! is controlled from a phone. The steps, in order:
//!
//! 1. The engine's task exists and starts it at sign-in, and the engine
//!    answers.
//! 2. Whether Windows signs in on its own after a restart (a note).
//! 3. The Windows Firewall rule (one UAC prompt when it must change), and
//!    whether the network is Private. It goes before the gateway starts, so
//!    Windows never shows its own "allow access" prompt for the gateway.
//! 4. The gateway's task, registered and started.
//! 5. The volume ceiling is set or shown.
//! 6. The gateway's pairing output.
//!
//! `check` runs the same steps and changes nothing: where setup would act
//! it says what setup would do, and in place of the pairing output it
//! checks that the gateway answers. `--firewall skip` leaves the firewall
//! alone in `setup` and `off`.
//!
//! Each failed check prints its fix and the next step runs where it can.
//! Everything touching the system goes through [`Host`], so the tests run
//! the steps against fakes on every OS.

mod engine;
mod firewall;
mod gateway;
mod host;
mod off;
mod run;

use std::time::Duration;

#[cfg(windows)]
use super::setup::SetupArgs;
#[cfg(windows)]
use super::setup::{CheckArgs, FixArgs, InstallerStep, OffArgs};

/// How long to wait for the engine and the gateway to answer after a start.
const START_WAIT: Duration = Duration::from_secs(20);
const ENGINE_LOG: &str = r"%LOCALAPPDATA%\Audivane\DSP\engine.log";
const WEB_LOG: &str = r"%LOCALAPPDATA%\Audivane\DSP\web.log";

#[cfg(windows)]
pub fn setup(args: SetupArgs) -> anyhow::Result<i32> {
    let stdout = std::io::stdout();
    Ok(run::run_setup(&host::RealHost, &args, stdout.lock()))
}

#[cfg(windows)]
pub fn check(args: CheckArgs) -> anyhow::Result<i32> {
    let stdout = std::io::stdout();
    Ok(run::run_check(&host::RealHost, args.json, stdout.lock()))
}

#[cfg(windows)]
pub fn off(args: OffArgs) -> anyhow::Result<i32> {
    let stdout = std::io::stdout();
    Ok(off::run_off(
        &host::RealHost,
        args.firewall(),
        args.json,
        stdout.lock(),
    ))
}

#[cfg(windows)]
pub fn fix(args: FixArgs) -> anyhow::Result<i32> {
    let stdout = std::io::stdout();
    Ok(run::run_fix(&host::RealHost, &args, stdout.lock()))
}

#[cfg(windows)]
pub fn installer(step: InstallerStep) -> anyhow::Result<i32> {
    let stdout = std::io::stdout();
    Ok(off::run_installer(&host::RealHost, step, stdout.lock()))
}
