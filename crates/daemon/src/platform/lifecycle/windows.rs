use crate::control::ShutdownFlag;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::Console::{
    CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT,
    SetConsoleCtrlHandler,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, MSG, RegisterClassW,
    WM_ENDSESSION, WM_QUERYENDSESSION, WNDCLASSW, WS_OVERLAPPED,
};

/// How long an end-of-session or console-close handler holds the process
/// for the teardown. Windows allows about 5 s for both.
const END_WAIT: Duration = Duration::from_millis(4500);

static SHUTDOWN: OnceLock<Arc<ShutdownFlag>> = OnceLock::new();
static FINISHED: AtomicBool = AtomicBool::new(false);

pub(super) fn finished() {
    FINISHED.store(true, Ordering::Release);
}

/// Ask for the shutdown, then hold the calling thread until the teardown
/// is done or `END_WAIT` ran out.
fn request_and_wait() {
    if let Some(s) = SHUTDOWN.get() {
        s.request();
    }
    let until = Instant::now() + END_WAIT;
    while !FINISHED.load(Ordering::Acquire) && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(20));
    }
}

unsafe extern "system" fn on_console(kind: u32) -> windows_sys::core::BOOL {
    match kind {
        CTRL_C_EVENT | CTRL_BREAK_EVENT => {
            log::info!("console interrupt, shutting down");
            if let Some(s) = SHUTDOWN.get() {
                s.request();
            }
            1
        }
        // The process ends when this returns: wait for the teardown.
        CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT => {
            log::info!("console closing or session ending, shutting down");
            request_and_wait();
            1
        }
        _ => 0,
    }
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_QUERYENDSESSION => 1,
        WM_ENDSESSION => {
            if wp != 0 {
                log::info!("session ending, shutting down");
                request_and_wait();
            }
            0
        }
        // SAFETY: the default handling for every other message.
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

/// A hidden top-level window (message-only windows do not get the
/// session broadcasts) pumped on its own thread.
fn spawn_session_window() -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("avdsp-session".into())
        .spawn(|| {
            let class: Vec<u16> = "AudivaneDspSession\0".encode_utf16().collect();
            // SAFETY: a window class and window owned by this thread, with a
            // static NUL-terminated name and a valid window procedure; the
            // loop pumps this thread's messages until the process ends.
            unsafe {
                let instance = GetModuleHandleW(std::ptr::null());
                let mut wc: WNDCLASSW = std::mem::zeroed();
                wc.lpfnWndProc = Some(window_proc);
                wc.hInstance = instance;
                wc.lpszClassName = class.as_ptr();
                if RegisterClassW(&wc) == 0 {
                    log::warn!(
                        "cannot register the session window: {}",
                        std::io::Error::last_os_error()
                    );
                    return;
                }
                let hwnd = CreateWindowExW(
                    0,
                    class.as_ptr(),
                    class.as_ptr(),
                    WS_OVERLAPPED,
                    0,
                    0,
                    0,
                    0,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    instance,
                    std::ptr::null(),
                );
                if hwnd.is_null() {
                    log::warn!(
                        "cannot create the session window: {}",
                        std::io::Error::last_os_error()
                    );
                    return;
                }
                let mut msg: MSG = std::mem::zeroed();
                while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                    DispatchMessageW(&msg);
                }
            }
        })?;
    Ok(())
}

pub(super) fn install_shutdown_handlers(shutdown: Arc<ShutdownFlag>) -> std::io::Result<()> {
    let _ = SHUTDOWN.set(shutdown);
    // SAFETY: registers a handler with the right signature for the process.
    if unsafe { SetConsoleCtrlHandler(Some(on_console), 1) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    spawn_session_window()
}

pub(super) fn restart_self() -> anyhow::Result<()> {
    use audivane_platform::service::{RESTART_EXIT_CODE, SUPERVISED_ENV};
    // Run by the scheduled task's supervisor: it starts the engine again
    // when it exits with this code, inside the task.
    if std::env::var_os(SUPERVISED_ENV).is_some() {
        finished();
        std::process::exit(RESTART_EXIT_CODE);
    }
    let exe = std::env::current_exe()?;
    std::process::Command::new(&exe)
        .args(std::env::args_os().skip(1))
        .spawn()
        .map_err(|err| anyhow::anyhow!("cannot restart {}: {err}", exe.display()))?;
    Ok(())
}
