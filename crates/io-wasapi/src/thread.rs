//! Scheduling for the audio threads: MMCSS "Pro Audio" (the Windows
//! counterpart of rtkit `SCHED_FIFO`) and the 1 ms system timer.
//!
//! MMCSS raises a registered thread into the real-time priority band
//! while it runs, and throttles (never kills) one that overruns, so there
//! is no counterpart to the Linux `RLIMIT_RTTIME` backstop. The render
//! thread joins it before `Start`; channel and follower threads join the
//! same task.
//!
//! The timer matters for waits with a timeout. Windows rounds timeouts up
//! to the timer interval, 15.6 ms by default. The render loop's own wait
//! wakes on the stream event, but a timed wait elsewhere on the audio path
//! (the dsp-core channel workers' bounded `WaitOnAddress` for a late lane)
//! sleeps a whole timer tick, many periods. [`TimerResolution`] asks for
//! 1 ms for the process while audio runs.

use windows::Win32::Foundation::HANDLE;
use windows::Win32::Media::{TIMERR_NOERROR, timeBeginPeriod, timeEndPeriod};
use windows::Win32::System::Threading::{
    AVRT_PRIORITY_HIGH, AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW,
    AvSetMmThreadPriority,
};
use windows::core::w;

use crate::com::os;
use crate::error::Result;

/// The calling thread's MMCSS "Pro Audio" registration, at high priority
/// within the task. Reverted on drop (on the same thread: the type is not
/// `Send`).
#[must_use = "the thread leaves MMCSS when this is dropped"]
pub struct Mmcss {
    handle: HANDLE,
    task_index: u32,
    _not_send: std::marker::PhantomData<*const ()>,
}

impl Mmcss {
    /// Join "Pro Audio" on the calling thread.
    pub fn pro_audio() -> Result<Self> {
        let mut task_index = 0u32;
        // SAFETY: registers the calling thread; the handle is reverted in
        // Drop on this thread.
        let handle = unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task_index) }
            .map_err(|e| os("AvSetMmThreadCharacteristics(Pro Audio)", &e))?;
        // A failure here leaves the task's normal priority: still MMCSS.
        let _ = unsafe { AvSetMmThreadPriority(handle, AVRT_PRIORITY_HIGH) };
        Ok(Self {
            handle,
            task_index,
            _not_send: std::marker::PhantomData,
        })
    }

    /// The MMCSS task index (shared by threads of one task).
    pub fn task_index(&self) -> u32 {
        self.task_index
    }
}

impl Drop for Mmcss {
    fn drop(&mut self) {
        // SAFETY: the handle came from AvSetMmThreadCharacteristicsW on
        // this thread.
        let _ = unsafe { AvRevertMmThreadCharacteristics(self.handle) };
    }
}

/// A process-wide request for a `ms` millisecond system timer, released on
/// drop. Requests nest; Windows uses the finest one any holder asked for.
/// Since Windows 10 2004 the request affects only this process; Windows 11
/// may ignore it for a process whose windows are all hidden or minimized,
/// which the daemon (no windows) is not.
#[must_use = "the timer request is released when this is dropped"]
pub struct TimerResolution {
    ms: u32,
}

impl TimerResolution {
    pub fn new(ms: u32) -> Option<Self> {
        // SAFETY: plain call, balanced in Drop (the guard exists only when
        // it succeeded).
        if unsafe { timeBeginPeriod(ms) } == TIMERR_NOERROR {
            Some(Self { ms })
        } else {
            None
        }
    }
}

impl Drop for TimerResolution {
    fn drop(&mut self) {
        // SAFETY: balances the successful timeBeginPeriod.
        unsafe { timeEndPeriod(self.ms) };
    }
}
