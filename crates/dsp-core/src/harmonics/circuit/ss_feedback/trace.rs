use std::cell::RefCell;

/// Columns of a trace row: physical input V, positive and negative rail
/// magnitudes, VAS V, VAS base V, pre-coil output V, last accepted speaker V
/// relative to idle, emitted V, charged evaluations, status (0 accepted,
/// 1 failed, 2 skipped), recovery active, damped point, factorizations,
/// strict and relaxed inner accepts, largest accepted inner KCL (A).
pub const TRACE_COLUMNS: usize = 16;

thread_local! {
    pub(super) static COUNTS: RefCell<[f64; 4]> = const { RefCell::new([0.0; 4]) };
    pub(super) static TRACE: RefCell<Vec<[f64; TRACE_COLUMNS]>> = const { RefCell::new(Vec::new()) };
}

/// This thread's trace rows since the last call, and a fresh count.
pub fn take_trace() -> Vec<[f64; TRACE_COLUMNS]> {
    COUNTS.with(|counts| *counts.borrow_mut() = [0.0; 4]);
    TRACE.with(|trace| std::mem::take(&mut *trace.borrow_mut()))
}
