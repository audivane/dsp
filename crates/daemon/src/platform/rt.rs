//! Real-time priority and the overload guard for the engine's own threads
//! (channel workers, followers).
//!
//! - Linux: rtkit promotion, `SIGXCPU` demotion and [`RunGuard`]'s naps
//!   (`audivane-io-alsa`).
//! - Windows: promotion joins the thread to the MMCSS "Pro Audio" task
//!   for the thread's life (MMCSS keeps its own share for the rest of the
//!   system, so there is no overload guard). The audio thread belongs to
//!   `audivane-io-win` and is not followed here.
//! - Elsewhere: nothing. Promotion fails (threads run at normal
//!   priority), there is no audio thread to follow and the guard never
//!   naps.

#[cfg(target_os = "linux")]
pub use audivane_io_alsa::rt::MAX_RUN_WITHOUT_SLEEP;
#[cfg(target_os = "linux")]
pub use audivane_io_alsa::{
    Demotion, RunGuard, audio_thread_tid, current_tid, demote_current_thread, demote_thread,
    install_overload_guard, promote_current_thread_rt, promote_thread_rt, register_helper_thread,
    thread_is_realtime, thread_policy_name, try_promote_current_thread_rt,
    unregister_helper_thread,
};

#[cfg(not(target_os = "linux"))]
pub use none::*;

#[cfg(not(target_os = "linux"))]
mod none {
    use std::time::Duration;

    /// The longest run without a sleep before [`RunGuard`] would nap.
    pub const MAX_RUN_WITHOUT_SLEEP: Duration = Duration::from_millis(50);

    #[cfg(not(windows))]
    const NO_RT: &str = "no real-time priority on this platform yet";

    /// What [`demote_thread`] did.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Demotion {
        NotRealtime,
        Demoted,
        Failed,
    }

    /// A guard that never naps (no overload backstop to stay under).
    #[derive(Debug)]
    pub struct RunGuard {
        _private: (),
    }

    impl Default for RunGuard {
        fn default() -> Self {
            Self::new(MAX_RUN_WITHOUT_SLEEP)
        }
    }

    impl RunGuard {
        pub fn new(_max_run: Duration) -> Self {
            Self { _private: () }
        }

        pub fn check(&mut self) -> bool {
            false
        }
    }

    pub fn install_overload_guard() -> Result<(), &'static str> {
        Ok(())
    }

    /// No audio thread registers here: 0.
    pub fn audio_thread_tid() -> i32 {
        0
    }

    #[cfg(not(windows))]
    pub fn current_tid() -> i32 {
        0
    }

    #[cfg(not(windows))]
    pub fn register_helper_thread() -> Option<i32> {
        None
    }

    pub fn unregister_helper_thread(_tid: i32) {}

    pub fn thread_is_realtime(_tid: i32) -> bool {
        false
    }

    #[cfg(not(windows))]
    pub fn thread_policy_name(_tid: i32) -> &'static str {
        "normal"
    }

    #[cfg(not(windows))]
    pub fn promote_current_thread_rt(_priority: u32) -> Result<u32, &'static str> {
        Err(NO_RT)
    }

    pub fn promote_thread_rt(_tid: i32, _priority: u32) -> Result<u32, &'static str> {
        Err("cannot promote another thread here")
    }

    #[cfg(not(windows))]
    pub fn try_promote_current_thread_rt(_priority: u32) -> Option<u32> {
        None
    }

    pub fn demote_thread(_tid: i32) -> Demotion {
        Demotion::NotRealtime
    }

    pub fn demote_current_thread() -> bool {
        false
    }
}

#[cfg(windows)]
pub use mmcss::*;

#[cfg(windows)]
mod mmcss {
    use audivane_io_wasapi::Mmcss;
    use std::cell::RefCell;

    thread_local! {
        /// This thread's MMCSS registration, reverted when the thread ends.
        static TASK: RefCell<Option<Mmcss>> = const { RefCell::new(None) };
    }

    /// The Win32 thread id.
    pub fn current_tid() -> i32 {
        // SAFETY: no arguments, no failure.
        (unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() }) as i32
    }

    /// Every worker may be promoted (no signal registry to fill).
    pub fn register_helper_thread() -> Option<i32> {
        Some(current_tid())
    }

    pub fn thread_policy_name(_tid: i32) -> &'static str {
        "MMCSS Pro Audio"
    }

    /// Join MMCSS "Pro Audio" (high priority) on the calling thread. The
    /// returned priority is the MMCSS task index.
    pub fn promote_current_thread_rt(_priority: u32) -> Result<u32, &'static str> {
        TASK.with(|t| {
            let mut t = t.borrow_mut();
            if let Some(m) = t.as_ref() {
                return Ok(m.task_index());
            }
            let m = Mmcss::pro_audio().map_err(|_| "MMCSS refused the thread")?;
            let index = m.task_index();
            *t = Some(m);
            Ok(index)
        })
    }

    pub fn try_promote_current_thread_rt(priority: u32) -> Option<u32> {
        promote_current_thread_rt(priority).ok()
    }
}
