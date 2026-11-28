//! `x-transfer` placeholder: not implemented in this project wave.
//!
//! It forwards to the classical allocator so every feature combination builds
//! and produces correct allocations. Statistics are updated exactly once by
//! `classical`, so this alias must not call them again.

use core::alloc::Layout;

/// # Safety
/// Delegates to `classical::alloc`; the caller must uphold that function's
/// preconditions (valid class index for `layout`).
pub(crate) unsafe fn alloc(layout: Layout, idx: u8) -> *mut u8 {
    // SAFETY: caller guarantees the same preconditions classical requires.
    unsafe { crate::classical::alloc(layout, idx) }
}

/// # Safety
/// Delegates to `classical::dealloc`; `ptr` must be a live block from this route.
pub(crate) unsafe fn dealloc(ptr: *mut u8, layout: Layout) {
    // SAFETY: caller guarantees the same preconditions classical requires.
    unsafe { crate::classical::dealloc(ptr, layout) };
}
