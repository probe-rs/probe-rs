//! Ends the process when it uses too much memory.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicIsize, Ordering::Relaxed};

/// Counts the memory of the process if it has a limit.
pub struct LimitedAllocator;

/// Without a limit, nothing is counted.
const NO_LIMIT: isize = isize::MAX;

static LIMIT: AtomicIsize = AtomicIsize::new(NO_LIMIT);

/// The memory allocated minus the memory freed since the process got its limit. This can be
/// negative, because the process can free older memory.
static USED: AtomicIsize = AtomicIsize::new(0);

/// Exits with [`EXIT_CODE`] when the process allocates more than `limit` bytes from now on.
pub fn set_limit(limit: u64) {
    LIMIT.store(isize::try_from(limit).unwrap_or(NO_LIMIT), Relaxed);
}

/// The exit code of a process that reached its limit.
pub const EXIT_CODE: u8 = 4;

fn count(change: isize) {
    let limit = LIMIT.load(Relaxed);
    if limit != NO_LIMIT && USED.fetch_add(change, Relaxed).saturating_add(change) > limit {
        // The exit can allocate too.
        LIMIT.store(NO_LIMIT, Relaxed);
        std::process::exit(EXIT_CODE.into());
    }
}

// SAFETY: All methods pass their arguments on to the system allocator, and return its result.
unsafe impl GlobalAlloc for LimitedAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(layout.size() as isize);
        // SAFETY: The caller upholds the contract.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count(layout.size() as isize);
        // SAFETY: The caller upholds the contract.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count(new_size as isize - layout.size() as isize);
        // SAFETY: The caller upholds the contract.
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        count(-(layout.size() as isize));
        // SAFETY: The caller upholds the contract.
        unsafe { System.dealloc(ptr, layout) }
    }
}
