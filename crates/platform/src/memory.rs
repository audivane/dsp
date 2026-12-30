//! Memory a stem model import and the loaded model need.
//!
//! Two kinds of checks use these numbers. Before any graph is read, the
//! pre-read gate and the web gateway's upload-start gate compare a cheap
//! early estimate from the graph files' sizes: the import allows twice the
//! graph bytes plus 16 MiB, and the loaded model three times the graph bytes
//! plus 16 MiB, calibrated from measured imports and loads of the bundled
//! model. The import's real bound is the per-graph gate in `check_into`:
//! `wire::check` walks a graph's encoding before decoding and returns the
//! bytes decoding would allocate ([`wire_decoded_bound`] is only its refusal
//! limit: four times the file plus 64 MiB). Before each graph is decoded the
//! import adds its actual wire cost to the costs of the graphs decoded so
//! far, the raw bytes of the largest graph for the copy, and the loaded-model
//! estimate. After the shape check the final gate adds the model's state and
//! activation bytes. Every gate keeps a quarter of the memory reported
//! available free.

/// Largest decoded size `wire::check` allows as a multiple of the graph file,
/// and its fixed margin per graph. A refusal limit only, not an estimate.
pub const WIRE_FACTOR: u64 = 4;
pub const WIRE_MARGIN_BYTES: u64 = 64 << 20;
/// Measured early import footprint: twice the graph bytes plus 16 MiB.
pub const IMPORT_GRAPH_FACTOR: u64 = 2;
pub const IMPORT_BASE_BYTES: u64 = 16 << 20;
/// Measured loaded-model footprint: three times the graph bytes plus 16 MiB
/// (on the bundled model at Full precision, 135.5 MB for 47,000,324 bytes of
/// graphs).
pub const MODEL_GRAPH_FACTOR: u64 = 3;
pub const MODEL_BASE_BYTES: u64 = 16 << 20;
/// The share of available memory kept free when comparing an estimate: a
/// quarter.
pub const SAFETY_MARGIN_DIVISOR: u64 = 4;

/// Estimated memory for an import, from the graph files' sizes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemoryEstimate {
    /// Total bytes of the graph files.
    pub graph_bytes: u64,
    /// Number of graph files.
    pub graphs: usize,
    /// Raw bytes of the largest graph file, for the copy allowance while a
    /// graph is read and recognized.
    pub copy_bytes: u64,
    /// Cheap early memory estimate for the import: twice the graph bytes
    /// plus 16 MiB (the per-graph gate applies the actual wire costs).
    pub import_bytes: u64,
    /// Peak memory the loaded model needs, before the state and activation
    /// sizes the shape check finds are added.
    pub model_bytes: u64,
    /// Import plus loaded model.
    pub total_bytes: u64,
}

/// The largest decoded size `wire::check` allows for a graph file of
/// `file_bytes` bytes.
pub fn wire_decoded_bound(file_bytes: u64) -> u64 {
    file_bytes
        .saturating_mul(WIRE_FACTOR)
        .saturating_add(WIRE_MARGIN_BYTES)
}

/// Estimate the memory an import and its loaded model need from the graph
/// files' sizes, for the cheap early refusal before any graph is read.
/// `None` when no graph file is declared.
pub fn estimate(graph_sizes: &[u64]) -> Option<MemoryEstimate> {
    if graph_sizes.is_empty() {
        return None;
    }
    let mut graph_bytes = 0u64;
    let mut copy_bytes = 0u64;
    for &len in graph_sizes {
        graph_bytes = graph_bytes.saturating_add(len);
        copy_bytes = copy_bytes.max(len);
    }
    let import_bytes = graph_bytes
        .saturating_mul(IMPORT_GRAPH_FACTOR)
        .saturating_add(IMPORT_BASE_BYTES);
    let model_bytes = graph_bytes
        .saturating_mul(MODEL_GRAPH_FACTOR)
        .saturating_add(MODEL_BASE_BYTES);
    Some(MemoryEstimate {
        graph_bytes,
        graphs: graph_sizes.len(),
        copy_bytes,
        import_bytes,
        model_bytes,
        total_bytes: import_bytes.saturating_add(model_bytes),
    })
}

fn mib(bytes: u64) -> u64 {
    bytes.div_ceil(1 << 20)
}

/// Refuse when `needed` bytes do not fit the available memory with the safety
/// margin (a quarter kept free). `None` when the system's memory cannot be
/// read.
pub fn check(needed: u64, available: Option<u64>) -> Result<(), String> {
    let Some(available) = available else {
        return Ok(());
    };
    let margin = available / SAFETY_MARGIN_DIVISOR;
    let usable = available.saturating_sub(margin);
    if needed > usable {
        return Err(format!(
            "Importing this model needs about {} MB of memory, but this computer has only {} MB \
             available for it (keeping a quarter of the {} MB reported available as a safety margin).",
            mib(needed),
            mib(usable),
            mib(available)
        ));
    }
    Ok(())
}

/// [`check`] for an estimate.
pub fn check_estimate(est: &MemoryEstimate, available: Option<u64>) -> Result<(), String> {
    check(est.total_bytes, available)
}

/// The system's available physical memory in bytes: Linux `/proc/meminfo`
/// `MemAvailable`, Windows `GlobalMemoryStatusEx().ullAvailPhys`. `None` when
/// it cannot be read.
#[cfg(target_os = "linux")]
pub fn available_memory() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("MemAvailable:") {
            let kb: u64 = rest.split_whitespace().next()?.parse().ok()?;
            return kb.checked_mul(1024).filter(|&b| b > 0);
        }
    }
    None
}

/// See [`available_memory`] on Linux.
#[cfg(windows)]
pub fn available_memory() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: the struct is zeroed with its length set, as the call needs.
    let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    if unsafe { GlobalMemoryStatusEx(&mut status) } == 0 {
        return None;
    }
    Some(status.ullAvailPhys).filter(|&bytes| bytes > 0)
}

/// On wasm the host's `WebAssembly.Memory` maximum is the memory available
/// to the module (never larger than what the browser granted).
#[cfg(target_os = "wasi")]
pub fn available_memory() -> Option<u64> {
    let bytes = crate::host::memory_max_bytes();
    (bytes > 0).then_some(bytes)
}

#[cfg(not(any(target_os = "linux", windows, target_os = "wasi")))]
pub fn available_memory() -> Option<u64> {
    None
}
