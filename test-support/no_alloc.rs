//! Counts heap operations on the current test thread while armed.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

/// A system allocator that counts operations on armed test threads.
pub(super) struct Counting {
    on_operation: Option<fn()>,
}

impl Counting {
    /// The hook can count operations on additional threads, even when disarmed.
    pub(super) const fn new(on_operation: Option<fn()>) -> Self {
        Self { on_operation }
    }

    fn note(&self) {
        let _ = ARMED.try_with(|armed| {
            if armed.get() {
                COUNT.with(|c| c.set(c.get() + 1));
            }
        });
        if let Some(on_operation) = self.on_operation {
            on_operation();
        }
    }
}

thread_local! {
    static ARMED: Cell<bool> = const { Cell::new(false) };
    static COUNT: Cell<usize> = const { Cell::new(0) };
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        self.note();
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        self.note();
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        self.note();
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        self.note();
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

/// Reset and start the current thread's counter.
pub(super) fn arm() {
    COUNT.with(|c| c.set(0));
    ARMED.with(|a| a.set(true));
}

/// Stop counting before assertions and return the number of heap operations.
pub(super) fn disarm() -> usize {
    ARMED.with(|a| a.set(false));
    COUNT.with(Cell::get)
}
