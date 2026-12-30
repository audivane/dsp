//! The machine: its kernel rates, its RAM and the budgets they set.

use audivane_dsp_core::upsampling::cpu_bench::KernelRates;
use audivane_dsp_core::upsampling::design;
use std::sync::OnceLock;

/// The share of one core the upsampler may take: 90 % on native, 60 % in
/// the browser (S1 measured 0.5 scalar and 0.6 with SIMD128; the browser has
/// no real-time scheduling and a deep-lead overload guard).
#[cfg(target_os = "wasi")]
pub const RT_BUDGET: f64 = 0.6;
/// The share of one core the upsampler may take: 90 % on native.
#[cfg(not(target_os = "wasi"))]
pub const RT_BUDGET: f64 = 0.9;

/// Channels the engine runs.
pub(super) const CHANNELS: usize = 2;

static MACHINE: OnceLock<KernelRates> = OnceLock::new();

/// This machine's kernel rates, measured on first use (about 0.2 s, off
/// the audio thread) and kept for the daemon's lifetime.
pub fn machine() -> &'static KernelRates {
    MACHINE.get_or_init(|| {
        let (rates, floored) =
            settle_rates(audivane_dsp_core::upsampling::cpu_bench::measure(), || {
                std::thread::sleep(REMEASURE_AFTER);
                audivane_dsp_core::upsampling::cpu_bench::measure()
            });
        log::info!(
            "CPU benchmark: {:.1} G multiply-adds/s in cache, {:.1} G streamed, FFT \
             2048 points {:.1} us ({:.0} ms); upsampler budget {:.1} G multiply-adds/s; \
             design workspace {:.2} GiB{}",
            2.0 * rates.reference_rate() / 1e9,
            2.0 * rates.dot_rate(8 << 20) / 1e9,
            rates.fft_seconds(2048) * 1e6,
            rates.elapsed.as_secs_f64() * 1e3,
            sustained_macs(&rates) / 1e9,
            design::budget::design_workspace() as f64 / GIB,
            if floored {
                " (measured under the floor even when measured again: the machine was busy \
                 or throttled; using the floor, the overload fallback covers the rest)"
            } else {
                ""
            }
        );
        design::fractional::set_machine_rates(&rates);
        rates
    })
}

/// Measurements after the first one that came out under
/// [`KernelRates::floor`] (a busy boot, a CPU still at its lowest clock).
const REMEASURES: usize = 2;
/// Wait before measuring again.
const REMEASURE_AFTER: std::time::Duration = std::time::Duration::from_millis(250);

/// The rates the admission check uses from a first measurement: when it
/// is under the floor anywhere, measured again ([`REMEASURES`] times at
/// most, `again`) and the best of each kept; what is still under the floor
/// is raised to it, so a busy start never makes the check refuse ordinary
/// designs (a machine that really is that slow overloads, and the
/// fallback handles it). Returns the rates and whether the floor was used.
fn settle_rates(first: KernelRates, mut again: impl FnMut() -> KernelRates) -> (KernelRates, bool) {
    let floor = KernelRates::floor();
    let mut rates = first;
    for _ in 0..REMEASURES {
        if !rates.below(&floor) {
            return (rates, false);
        }
        rates = rates.best_of(&again());
    }
    if rates.below(&floor) {
        return (rates.at_least(&floor), true);
    }
    (rates, false)
}

const GIB: f64 = (1u64 << 30) as f64;

/// The machine's total RAM in bytes (`GlobalMemoryStatusEx`), `None` when
/// it cannot be read.
#[cfg(windows)]
pub fn total_ram() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: the struct is zeroed with its length set, as the call needs.
    let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    if unsafe { GlobalMemoryStatusEx(&mut status) } == 0 {
        return None;
    }
    Some(status.ullTotalPhys).filter(|&bytes| bytes > 0)
}

/// The machine's total RAM in bytes (`sysinfo`), `None` when it cannot be
/// read.
#[cfg(target_os = "linux")]
pub fn total_ram() -> Option<u64> {
    // SAFETY: `sysinfo` only writes the struct it is given.
    let mut info: libc::sysinfo = unsafe { std::mem::zeroed() };
    if unsafe { libc::sysinfo(&mut info) } != 0 {
        return None;
    }
    let unit = u64::from(info.mem_unit.max(1));
    (info.totalram as u64)
        .checked_mul(unit)
        .filter(|&bytes| bytes > 0)
}

/// The machine's total memory in bytes: the host's maximum wasm memory on
/// wasm.
#[cfg(target_os = "wasi")]
pub fn total_ram() -> Option<u64> {
    let bytes = audivane_platform::host::memory_max_bytes();
    (bytes > 0).then_some(bytes)
}

/// The design workspace cap for `ram`: a quarter of total RAM within the
/// floor and ceiling, capped at half of the module's wasm memory maximum on
/// wasm so the cap can never exceed what the instance can allocate.
fn workspace_for_ram(ram: Option<u64>) -> u64 {
    let cap = design::budget::design_workspace_for_ram(ram);
    #[cfg(target_os = "wasi")]
    if let Some(ram) = ram {
        return cap.min(ram / 2);
    }
    cap
}

/// Set the design workspace cap from the machine's total RAM
/// ([`design::budget::design_workspace_for_ram`]: total, not free memory,
/// so the cap and the rate masks stay the same for the daemon's lifetime),
/// once, before any design is validated. Returns the cap.
pub fn init_design_workspace() -> u64 {
    let ram = total_ram();
    let cap = design::budget::set_design_workspace(workspace_for_ram(ram));
    match ram {
        Some(ram) => log::info!(
            "design workspace {:.2} GiB (a quarter of {:.1} GiB of RAM, within {:.1} to {:.0} \
             GiB)",
            cap as f64 / GIB,
            ram as f64 / GIB,
            design::budget::DESIGN_WORKSPACE_FLOOR as f64 / GIB,
            design::budget::DESIGN_WORKSPACE_CEILING as f64 / GIB
        ),
        None => log::warn!(
            "cannot read the total RAM: design workspace {:.2} GiB, the floor",
            cap as f64 / GIB
        ),
    }
    cap
}

/// The limits published in `status.limits`: the design library's tap
/// limits, this process's design workspace cap and [`RT_BUDGET`].
pub fn engine_limits() -> audivane_protocol::ipc::EngineLimits {
    audivane_protocol::ipc::EngineLimits {
        max_kernel_taps: design::budget::MAX_KERNEL_TAPS as u64,
        intermediate_max_taps: design::budget::max_intermediate_taps() as u64,
        design_workspace_bytes: design::budget::design_workspace(),
        cpu_share: RT_BUDGET,
    }
}

/// Measure the machine now on a background thread, so the first client
/// change does not wait for it.
pub fn warm() {
    let _ = std::thread::Builder::new()
        .name("avdsp-cpu-bench".into())
        .spawn(machine);
}

/// Equivalent multiply-adds per second (both channels) the upsampler may
/// use in real time.
pub fn sustained_macs(rates: &KernelRates) -> f64 {
    RT_BUDGET * CHANNELS as f64 * rates.reference_rate()
}

/// This machine's kernel rates once measured ([`machine`]), without
/// measuring: what the config validation prices a fallback with.
pub fn measured() -> Option<&'static KernelRates> {
    MACHINE.get()
}
