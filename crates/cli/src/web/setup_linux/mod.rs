//! `avdsp web setup`, `avdsp web check` and `avdsp web off` on Linux.
//!
//! A headless box has no desktop login, so the engine and the gateway run
//! as systemd user services kept alive by lingering. The steps, in order:
//!
//! 1. The systemd user manager and the user bus exist.
//! 2. PipeWire and WirePlumber are installed for this user (the engine's
//!    unit pulls them in, so they need not run yet).
//! 3. The user can open the sound devices without a seat: logind grants
//!    the `uaccess` ACL only to a local desktop session, so the user needs
//!    the group that owns `/dev/snd` (`audio`). On a desktop the devices
//!    open through the login's ACL already, so there it is only a note.
//! 4. rtkit answers on the system bus. The engine asks it for real-time
//!    priority (`crates/io-alsa/src/rt.rs`) and has no other way to get it.
//!    `check` does not start it: an installed rtkit that D-Bus starts on
//!    demand passes.
//! 5. Lingering is on, so the user manager starts at boot.
//! 6. Both units are enabled and started.
//! 7. The volume ceiling is set or shown.
//! 8. The firewall lets the gateway's port in, or setup opens it after
//!    asking (see `firewall_linux`). Setup changes the firewall only for a
//!    port the gateway itself named in this run, so a failed start never
//!    opens another program's port.
//! 9. The gateway's pairing output.
//!
//! `check` runs the same steps and changes nothing: where setup would act
//! it says what setup would do, and in place of the pairing output it
//! checks that the gateway answers.
//!
//! Each failed check prints its fix and the next step runs where it can.
//! Everything touching the system goes through [`Host`], so the tests run
//! the steps against fakes.

mod check;
mod firewall;
mod gateway;
mod host;
mod service;

use super::setup::{CheckArgs, FixArgs, OffArgs, SetupArgs};
use anyhow::Result;
use check::{run_check, run_setup};
pub(super) use host::Host;
use host::RealHost;
use service::{run_fix, run_off};
use std::time::Duration;

const ENGINE_UNIT: &str = "audivane-dsp.service";
const WEB_UNIT: &str = "audivane-web.service";
/// How long to wait for the engine and the gateway to answer after a start.
const START_WAIT: Duration = Duration::from_secs(20);

pub fn setup(args: SetupArgs) -> Result<i32> {
    let stdout = std::io::stdout();
    Ok(run_setup(&RealHost, &args, stdout.lock()))
}

pub fn check(args: CheckArgs) -> Result<i32> {
    let stdout = std::io::stdout();
    Ok(run_check(&RealHost, args.json, stdout.lock()))
}

pub fn off(args: OffArgs) -> Result<i32> {
    let stdout = std::io::stdout();
    Ok(run_off(
        &RealHost,
        args.firewall(),
        args.json,
        stdout.lock(),
    ))
}

pub fn fix(args: FixArgs) -> Result<i32> {
    let stdout = std::io::stdout();
    Ok(run_fix(&RealHost, &args, stdout.lock()))
}
