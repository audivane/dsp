use crate::control::ShutdownFlag;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};

pub(super) fn restart_self() -> anyhow::Result<()> {
    use std::os::unix::process::CommandExt;
    let mut exe = std::env::current_exe()?;
    // A package upgrade may have replaced the binary: /proc/self/exe then
    // reads "<path> (deleted)"; run the new file at the same path.
    if let Some(path) = exe.to_str().and_then(|p| p.strip_suffix(" (deleted)")) {
        exe = PathBuf::from(path);
    }
    let err = std::process::Command::new(&exe)
        .args(std::env::args_os().skip(1))
        .exec();
    anyhow::bail!("cannot restart {}: {err}", exe.display())
}

pub(super) fn finished() {}

/// Write end of the self-pipe used by the signal handlers.
static SIGNAL_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_signal(_signal: libc::c_int) {
    let fd = SIGNAL_FD.load(Ordering::Relaxed);
    if fd >= 0 {
        let byte = 0u8;
        // write(2) is async-signal-safe; a full pipe is harmless.
        unsafe {
            libc::write(fd, (&raw const byte).cast(), 1);
        }
    }
}

/// SIGTERM/SIGINT -> shutdown latch. The handler only writes one byte to a
/// pipe; a helper thread does the actual work.
pub(super) fn install_shutdown_handlers(shutdown: Arc<ShutdownFlag>) -> std::io::Result<()> {
    let mut fds = [0i32; 2];
    // SAFETY: plain syscall with a valid array of two ints.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    SIGNAL_FD.store(fds[1], Ordering::SeqCst);
    // SAFETY: the handler is async-signal-safe (an atomic load and write(2)).
    unsafe {
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
    }
    let read_fd = fds[0];
    std::thread::Builder::new()
        .name("avdsp-signals".into())
        .spawn(move || {
            let mut byte = 0u8;
            loop {
                // SAFETY: reading into a one-byte buffer from our pipe.
                let n = unsafe { libc::read(read_fd, (&raw mut byte).cast(), 1) };
                if n == 1 {
                    log::info!("signal received, shutting down");
                    shutdown.request();
                    return;
                }
                if n < 0 {
                    let err = std::io::Error::last_os_error();
                    if err.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    log::warn!("signal pipe read failed: {err}");
                    return;
                }
                return;
            }
        })?;
    Ok(())
}
