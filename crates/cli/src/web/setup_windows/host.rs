#[cfg(windows)]
use super::super::firewall;
use super::super::setup::{Ceiling, Out};
use audivane_platform::service::TaskInfo;
use serde_json::Value;
use std::time::Duration;

/// The system, as the steps see it.
pub(super) trait Host {
    /// The user's name and SID.
    fn user(&self) -> Result<(String, String), String>;
    fn engine_task(&self) -> Result<Option<TaskInfo>, String>;
    /// Register the engine's task with its logon start on (or turn it on).
    fn engine_at_logon(&self) -> Result<(), String>;
    fn engine_start(&self) -> Result<(), String>;
    /// The engine answers within `wait`.
    fn engine_answers(&self, wait: Duration) -> bool;
    /// The installed `audivane-web.exe`.
    fn web_program(&self) -> Result<String, String>;
    /// The supervisor next to the installed gateway (`audivane-web.exe`).
    fn web_supervisor(&self, program: &str) -> String;
    fn web_task(&self) -> Result<Option<TaskInfo>, String>;
    /// Register the gateway's task with its logon start on.
    fn web_install(&self, program: &str) -> Result<(), String>;
    fn web_run(&self) -> Result<(), String>;
    /// End the gateway its task runs and wait for the program to exit.
    fn web_end(&self, program: &str) -> Result<(), String>;
    /// End the gateway and remove its task; false when there was none.
    fn web_remove(&self, program: &str) -> Result<bool, String>;
    /// The gateway's port (`web.json`).
    fn port(&self) -> u16;
    /// Run a Windows PowerShell script (not elevated).
    fn powershell(&self, script: &str) -> Out;
    /// Windows signs in to an account on its own after a restart.
    fn autologon(&self) -> bool;
    /// The console can draw the QR code's half blocks.
    fn draws_qr(&self) -> bool;
    fn ceiling(&self, set: Option<Ceiling>, wait: Duration) -> Result<Option<f64>, String>;
    fn pair(&self, invert: bool, wait: Duration) -> Result<Value, String>;
    /// The running gateway's port. Waits up to `wait` for its admin socket.
    fn gateway_port(&self, wait: Duration) -> Result<u16, String>;
}

/// `reg query` output for a value of 1 (`AutoAdminLogon    REG_SZ    1`).
pub(super) fn reg_value_is_one(text: &str) -> bool {
    text.lines().any(|l| {
        let w: Vec<&str> = l.split_whitespace().collect();
        w.len() == 3 && w[0].eq_ignore_ascii_case("AutoAdminLogon") && w[2] == "1"
    })
}

/// The real system.
#[cfg(windows)]
pub(super) struct RealHost;

#[cfg(windows)]
impl Host for RealHost {
    fn user(&self) -> Result<(String, String), String> {
        use audivane_platform::service::task;
        let name = std::env::var("USERNAME").map_err(|_| "USERNAME is not set".to_string())?;
        Ok((name, task::user_id()?))
    }

    fn engine_task(&self) -> Result<Option<TaskInfo>, String> {
        audivane_platform::service::task::query()
    }

    fn engine_at_logon(&self) -> Result<(), String> {
        use audivane_platform::service::task;
        task::set_at_logon(&task::default_supervisor()?, true)
    }

    fn engine_start(&self) -> Result<(), String> {
        use audivane_platform::service::task;
        task::start(&task::default_supervisor()?).map(drop)
    }

    fn engine_answers(&self, wait: Duration) -> bool {
        super::super::setup::wait_until(wait, || {
            if audivane_platform::service::task::engine_answers() {
                Ok(())
            } else {
                Err(String::new())
            }
        })
        .is_ok()
    }

    fn web_program(&self) -> Result<String, String> {
        audivane_platform::service::web::default_program().map(|p| p.to_string_lossy().into_owned())
    }

    fn web_supervisor(&self, program: &str) -> String {
        audivane_platform::service::web::supervisor_for(std::path::Path::new(program))
            .to_string_lossy()
            .into_owned()
    }

    fn web_task(&self) -> Result<Option<TaskInfo>, String> {
        audivane_platform::service::web::query()
    }

    fn web_install(&self, program: &str) -> Result<(), String> {
        audivane_platform::service::web::install(std::path::Path::new(program)).map(drop)
    }

    fn web_run(&self) -> Result<(), String> {
        audivane_platform::service::web::run()
    }

    fn web_end(&self, program: &str) -> Result<(), String> {
        audivane_platform::service::web::end(std::path::Path::new(program))
    }

    fn web_remove(&self, program: &str) -> Result<bool, String> {
        audivane_platform::service::web::remove(std::path::Path::new(program))
    }

    fn port(&self) -> u16 {
        super::super::setup::configured_port()
    }

    fn powershell(&self, script: &str) -> Out {
        let args = firewall::args(script);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        super::super::setup::run_program(firewall::POWERSHELL, &args)
    }

    fn autologon(&self) -> bool {
        let o = super::super::setup::run_program(
            "reg.exe",
            &[
                "query",
                r"HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon",
                "/v",
                "AutoAdminLogon",
            ],
        );
        o.ok() && reg_value_is_one(&o.stdout)
    }

    fn draws_qr(&self) -> bool {
        audivane_platform::service::web::console_draws_half_blocks()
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
}
