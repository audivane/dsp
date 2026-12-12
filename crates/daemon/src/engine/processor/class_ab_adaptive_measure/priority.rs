//! Scheduling priority of the callback thread and the channel worker, set up
//! as the engine sets up its audio thread and channel workers, and the
//! per-run record of what each thread actually had.

use super::csv;
use audivane_dsp_core::chain::workers::{LanePool, WorkerHook};
use audivane_io_alsa::{
    current_tid, helper_thread_demotions, overload_signals, silence_alsa_lib_on_this_thread,
    thread_is_realtime, thread_policy_name,
};
use audivane_io_pw::ResearchAudioThreadGuard;
use clap::ValueEnum;
use std::io::{self, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, ValueEnum)]
pub(super) enum Priority {
    /// Real-time through rtkit, as the engine's audio thread and workers.
    Rt,
    /// Normal scheduling, as without rtkit.
    Normal,
}

impl Priority {
    pub fn label(self) -> &'static str {
        match self {
            Self::Rt => "rt",
            Self::Normal => "normal",
        }
    }
}

/// A one-worker pool for the stereo chain, as playback attaches it. With
/// `rt` each worker starts as the engine's do (`workers::research_worker_start`:
/// rtkit promotion, `SIGXCPU` registration, run guard between jobs); at
/// normal priority it starts with no hook, as the in-process harness always
/// did. `tid` receives the worker's thread id.
pub(super) fn worker_pool(priority: Priority, tid: &Arc<AtomicI32>) -> io::Result<Arc<LanePool>> {
    let tid = Arc::clone(tid);
    let pool = LanePool::spawn(1, move |index| {
        tid.store(current_tid(), Ordering::Release);
        WorkerStart(match priority {
            Priority::Rt => Some(crate::engine::workers::research_worker_start(index)),
            Priority::Normal => None,
        })
    })?;
    if !pool.wait_started(Duration::from_secs(10)) {
        return Err(io::Error::other("the channel worker did not start in 10 s"));
    }
    Ok(pool)
}

struct WorkerStart<H>(Option<H>);

impl<H: WorkerHook> WorkerHook for WorkerStart<H> {
    fn between_jobs(&mut self) {
        if let Some(hook) = &mut self.0 {
            hook.between_jobs();
        }
    }
}

/// A thread's policy and real-time priority, read back from the kernel.
#[derive(Clone, Copy)]
pub(super) struct Policy {
    name: &'static str,
    realtime: bool,
    rtprio: i32,
}

impl Policy {
    pub fn of(tid: i32) -> Self {
        let mut param = libc::sched_param { sched_priority: 0 };
        // SAFETY: sched_getparam into a local.
        let rtprio = if unsafe { libc::sched_getparam(tid, &mut param) } == 0 {
            param.sched_priority
        } else {
            -1
        };
        Self {
            name: thread_policy_name(tid),
            realtime: thread_is_realtime(tid),
            rtprio,
        }
    }
}

/// The callback thread's half: built on the callback thread before its first
/// callback (after its allocations). With `rt` it promotes the thread as the
/// engine's driver does (`RtLoopGuard::start`) and registers it as the
/// thread the `SIGXCPU` handler demotes.
pub(super) struct CallbackPriority {
    requested: Priority,
    guard: ResearchAudioThreadGuard,
    tid: i32,
    worker_tid: i32,
    start: Policy,
    worker_start: Policy,
    signals_before: u64,
    helper_demotions_before: u64,
    first_demotion_block: Option<usize>,
    first_helper_demotion_block: Option<usize>,
}

impl CallbackPriority {
    pub fn start(requested: Priority, worker_tid: i32) -> Self {
        silence_alsa_lib_on_this_thread();
        let signals_before = overload_signals();
        let helper_demotions_before = helper_thread_demotions();
        let guard = ResearchAudioThreadGuard::start(match requested {
            Priority::Rt => Some(crate::engine::DEFAULT_RT_PRIORITY),
            Priority::Normal => None,
        });
        Self {
            requested,
            guard,
            tid: current_tid(),
            worker_tid,
            start: Policy::of(0),
            worker_start: Policy::of(worker_tid),
            signals_before,
            helper_demotions_before,
            first_demotion_block: None,
            first_helper_demotion_block: None,
        }
    }

    /// After each callback's wait, before its render: the engine's
    /// per-iteration overload hook (run guard, `SIGXCPU` bookkeeping).
    #[inline]
    pub fn on_iteration(&mut self, block: usize) {
        self.guard.on_iteration();
        if self.first_demotion_block.is_none() && self.guard.demotions() > 0 {
            self.first_demotion_block = Some(block);
        }
        if self.first_helper_demotion_block.is_none()
            && helper_thread_demotions() != self.helper_demotions_before
        {
            self.first_helper_demotion_block = Some(block);
        }
    }

    /// On the callback thread after its last callback.
    pub fn finish(self) -> PriorityRecord {
        let end = Policy::of(0);
        let worker_end = Policy::of(self.worker_tid);
        let signals = overload_signals() - self.signals_before;
        let helper_demotions = helper_thread_demotions() - self.helper_demotions_before;
        let status = match self.requested {
            Priority::Rt if !self.start.realtime || !self.worker_start.realtime => "not_granted",
            Priority::Rt
                if signals > 0
                    || self.guard.demotions() > 0
                    || helper_demotions > 0
                    || !end.realtime
                    || !worker_end.realtime =>
            {
                "demoted"
            }
            Priority::Normal if self.start.realtime || self.worker_start.realtime => {
                "unexpected_rt"
            }
            _ => "ok",
        };
        PriorityRecord {
            requested: self.requested,
            promoted: self.guard.promoted(),
            tid: self.tid,
            worker_tid: self.worker_tid,
            start: self.start,
            end,
            worker_start: self.worker_start,
            worker_end,
            signals,
            demotions: self.guard.demotions(),
            failed_demotions: self.guard.failed_demotions(),
            helper_demotions,
            naps: self.guard.naps(),
            first_demotion_block: self.first_demotion_block,
            first_helper_demotion_block: self.first_helper_demotion_block,
            rttime: rttime_limits(),
            status,
        }
    }
}

/// The process's `RLIMIT_RTTIME` (soft, hard) in microseconds now; `None`
/// when unlimited (no promotion set it).
fn rttime_limits() -> Option<(u64, u64)> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit into a local.
    if unsafe { libc::getrlimit(libc::RLIMIT_RTTIME, &mut limit) } != 0
        || limit.rlim_max == libc::RLIM_INFINITY
    {
        return None;
    }
    Some((limit.rlim_cur, limit.rlim_max))
}

pub(super) struct PriorityRecord {
    requested: Priority,
    promoted: bool,
    tid: i32,
    worker_tid: i32,
    start: Policy,
    end: Policy,
    worker_start: Policy,
    worker_end: Policy,
    signals: u64,
    demotions: u64,
    failed_demotions: u64,
    helper_demotions: u64,
    naps: u64,
    first_demotion_block: Option<usize>,
    first_helper_demotion_block: Option<usize>,
    rttime: Option<(u64, u64)>,
    pub status: &'static str,
}

impl PriorityRecord {
    pub fn write(&self, dir: &Path) -> io::Result<()> {
        let mut out = csv(
            dir,
            "priority.csv",
            concat!(
                "requested,status,promoted,callback_tid,callback_policy_start,callback_rtprio_start,",
                "callback_policy_end,callback_rtprio_end,worker_tid,worker_policy_start,worker_rtprio_start,",
                "worker_policy_end,worker_rtprio_end,sigxcpu,audio_demotions,failed_demotions,",
                "helper_demotions,run_guard_naps,first_demotion_block,first_helper_demotion_block,",
                "rttime_soft_us,rttime_hard_us",
            ),
        )?;
        let optional = |n: Option<usize>| n.map_or_else(String::new, |n| n.to_string());
        let (soft, hard) = self
            .rttime
            .map_or((String::new(), String::new()), |(s, h)| {
                (s.to_string(), h.to_string())
            });
        writeln!(
            out,
            "{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{soft},{hard}",
            self.requested.label(),
            self.status,
            u8::from(self.promoted),
            self.tid,
            self.start.name,
            self.start.rtprio,
            self.end.name,
            self.end.rtprio,
            self.worker_tid,
            self.worker_start.name,
            self.worker_start.rtprio,
            self.worker_end.name,
            self.worker_end.rtprio,
            self.signals,
            self.demotions,
            self.failed_demotions,
            self.helper_demotions,
            self.naps,
            optional(self.first_demotion_block),
            optional(self.first_helper_demotion_block),
        )?;
        out.flush()
    }

    pub fn summary(&self) -> String {
        format!(
            "priority {} {}: callback {} {} -> {} {}, worker {} {} -> {} {}, sigxcpu {}, demotions {} (helper {})",
            self.requested.label(),
            self.status,
            self.start.name,
            self.start.rtprio,
            self.end.name,
            self.end.rtprio,
            self.worker_start.name,
            self.worker_start.rtprio,
            self.worker_end.name,
            self.worker_end.rtprio,
            self.signals,
            self.demotions,
            self.helper_demotions,
        )
    }
}

/// `--probe-rt`: promote a callback thread and a channel worker as a run at
/// `rt` would, print what each got, and say whether both are real-time.
pub(super) fn probe_rt() -> anyhow::Result<bool> {
    let worker_tid = Arc::new(AtomicI32::new(0));
    let pool = worker_pool(Priority::Rt, &worker_tid)?;
    let tid = worker_tid.load(Ordering::Acquire);
    let record = std::thread::Builder::new()
        .name("classab-callback".into())
        .spawn(move || {
            let mut priority = CallbackPriority::start(Priority::Rt, tid);
            // One short wait and iteration, as a callback would.
            std::thread::sleep(Duration::from_millis(20));
            priority.on_iteration(0);
            priority.finish()
        })?
        .join()
        .map_err(|_| anyhow::anyhow!("the probe thread panicked"))?;
    drop(pool);
    println!("{}", record.summary());
    println!(
        "rtkit_rttime_max_us={}",
        audivane_io_alsa::rtkit_rttime_max_usec().map_or_else(|| "none".into(), |v| v.to_string())
    );
    let (soft, hard) = record
        .rttime
        .map_or(("none".into(), "none".into()), |(s, h)| {
            (s.to_string(), h.to_string())
        });
    println!("rlimit_rttime_soft_us={soft} rlimit_rttime_hard_us={hard}");
    let granted = record.start.realtime && record.worker_start.realtime;
    println!("rt_granted={}", u8::from(granted));
    Ok(granted && record.status == "ok")
}
