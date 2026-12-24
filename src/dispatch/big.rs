//! Big-object path.
#![allow(unused_imports)]
use super::*;
use crate::classical::TcacheEngine;
use crate::profiles::AllocPolicy;
use crate::{class, experimental, os, stats};
use core::alloc::Layout;

/// Big-object path: backed by `os` (`LargeSegmentPool` / `mmap` / `mremap`, or
/// `System` fallback) with a small thread-local reuse cache in `classical`.
#[inline(never)]
pub(crate) unsafe fn big_alloc_for<P: AllocPolicy + TcacheEngine>(layout: Layout) -> *mut u8 {
    // Fork handlers must exist before this thread takes a page-pool lock, even
    // in a process that has only ever made large allocations.
    crate::fork_support::maybe_install();
    let sys_layout = match big_sys_layout(layout) {
        Some(l) => l,
        None => return core::ptr::null_mut(),
    };
    if let Some(p) = P::tcache_large_pop(sys_layout.size(), sys_layout.align()) {
        stats::note_alloc(layout.size());
        return p;
    }
    // SAFETY: non-empty size, power-of-two align; os backend handles alignment.
    let p = unsafe { os::big_alloc_for::<P>(sys_layout) };
    if !p.is_null() {
        stats::note_alloc(layout.size());
    }
    p
}

#[cold]
#[inline(never)]
pub(crate) unsafe fn big_alloc_zeroed_for<P: AllocPolicy + TcacheEngine>(
    layout: Layout,
) -> *mut u8 {
    // Fork handlers must exist before this thread takes a page-pool lock, even
    // when the process has only ever made zeroed large allocations.
    crate::fork_support::maybe_install();
    let sys_layout = match big_sys_layout(layout) {
        Some(l) => l,
        None => return core::ptr::null_mut(),
    };
    if let Some(p) = P::tcache_large_pop(sys_layout.size(), sys_layout.align()) {
        // Cached blocks may contain stale data; zero only the requested bytes.
        // SAFETY: `p` has at least `sys_layout.size() >= layout.size()` bytes.
        unsafe { core::ptr::write_bytes(p, 0, layout.size()) };
        stats::note_alloc(layout.size());
        return p;
    }
    // SAFETY: non-empty size, power-of-two align; os::big_alloc_zeroed preserves
    // OS clean zero pages when un-dirtied.
    let p = unsafe { os::big_alloc_zeroed_for::<P>(sys_layout, layout.size()) };
    if !p.is_null() {
        stats::note_alloc(layout.size());
    }
    p
}

#[inline(never)]
pub(crate) unsafe fn big_dealloc_for<P: AllocPolicy + TcacheEngine>(ptr: *mut u8, layout: Layout) {
    let sys_layout = match big_sys_layout(layout) {
        Some(l) => l,
        None => return,
    };
    stats::note_dealloc(layout.size());
    if P::tcache_large_push(ptr, sys_layout.size(), sys_layout.align()) {
        return;
    }
    // SAFETY: `ptr` came from `os::big_alloc(sys_layout)`.
    unsafe { os::big_dealloc_for::<P>(ptr, sys_layout) };
}

/// Grow/shrink an allocation strictly in place (without moving `ptr`) when possible.
#[cfg(feature = "c-abi")]
pub(crate) unsafe fn try_realloc_in_place(
    ptr: *mut u8,
    old_layout: Layout,
    new_size: usize,
) -> Option<*mut u8> {
    unsafe { try_realloc_in_place_for::<crate::Yimalloc>(ptr, old_layout, new_size) }
}

#[cfg(feature = "c-abi")]
pub(crate) unsafe fn try_realloc_in_place_for<P: AllocPolicy + TcacheEngine>(
    ptr: *mut u8,
    old_layout: Layout,
    new_size: usize,
) -> Option<*mut u8> {
    let old_norm = old_layout.size().max(1);
    let new_norm = new_size.max(1);
    let old_class = class::class_for_layout(old_norm, old_layout.align(), BIG_MAX);
    let new_class = class::class_for_layout(new_norm, old_layout.align(), BIG_MAX);
    if old_class.is_some() && old_class == new_class {
        stats::note_realloc(old_norm, new_norm);
        return Some(ptr);
    }
    if old_class.is_some() || new_class.is_some() {
        return None;
    }
    let old_valid = Layout::from_size_align(old_norm, old_layout.align()).ok()?;
    let old_sys = big_sys_layout(old_valid)?;
    let new_layout = Layout::from_size_align(new_norm, old_layout.align()).ok()?;
    let new_sys = big_sys_layout(new_layout)?;
    if old_sys == new_sys {
        stats::note_realloc(old_norm, new_norm);
        return Some(ptr);
    }
    if unsafe { os::try_big_realloc_in_place_for::<P>(ptr, old_sys, new_sys) } {
        stats::note_realloc(old_norm, new_norm);
        return Some(ptr);
    }
    None
}

/// Grow/shrink a big block in place via `os::big_realloc` (`LargeSegmentPool` or `mremap`).
pub(crate) unsafe fn big_realloc_system_for<P: AllocPolicy + TcacheEngine>(
    ptr: *mut u8,
    layout: Layout,
    new_size: usize,
) -> *mut u8 {
    let old_norm = layout.size().max(1);
    let old_layout = match Layout::from_size_align(old_norm, layout.align()) {
        Ok(l) => l,
        Err(_) => return core::ptr::null_mut(),
    };
    let old_sys = match big_sys_layout(old_layout) {
        Some(l) => l,
        None => return core::ptr::null_mut(),
    };
    let new_layout = match Layout::from_size_align(new_size, layout.align()) {
        Ok(l) => l,
        Err(_) => return core::ptr::null_mut(),
    };
    let new_sys = match big_sys_layout(new_layout) {
        Some(l) => l,
        None => return core::ptr::null_mut(),
    };
    if old_sys == new_sys {
        stats::note_realloc(old_norm, new_size);
        return ptr;
    }
    if unsafe { os::try_big_realloc_in_place_for::<P>(ptr, old_sys, new_sys) } {
        stats::note_realloc(old_norm, new_size);
        return ptr;
    }
    let copy = layout.size().min(new_size);
    // Relocation: prefer a matching TLS-cached large block, reusing the old
    // block in the cache instead of returning it to the OS. Same
    // domain (`big_sys_layout` size/align) as `big_alloc`/`big_dealloc`; stats
    // are only touched by the single `note_realloc` below.
    if let Some(new_ptr) = P::tcache_large_pop(new_sys.size(), new_sys.align()) {
        // SAFETY: `new_ptr` has `new_sys.size() >= copy` bytes and is distinct
        // from `ptr` (it was cached, not live); `ptr` has `layout.size() >= copy`.
        unsafe { core::ptr::copy_nonoverlapping(ptr, new_ptr, copy) };
        if !P::tcache_large_push(ptr, old_sys.size(), old_sys.align()) {
            // SAFETY: `ptr` came from `os::big_alloc(old_sys)`.
            unsafe { os::big_dealloc_for::<P>(ptr, old_sys) };
        }
        stats::note_realloc(old_norm, new_size);
        return new_ptr;
    }
    // SAFETY: `ptr` came from `os::big_alloc(old_sys)` and `new_sys` is valid.
    let p = unsafe { os::big_realloc_for::<P>(ptr, old_sys, new_sys, copy) };
    if !p.is_null() {
        stats::note_realloc(old_norm, new_size);
    }
    p
}

#[cfg(any(
    feature = "x-freelist",
    feature = "x-slab",
    feature = "x-arena",
    feature = "x-bitmap"
))]
#[cfg_attr(feature = "hardening", allow(dead_code))]
pub(crate) unsafe fn experiment_alloc(layout: Layout, idx: u8) -> *mut u8 {
    #[cfg(feature = "x-freelist")]
    {
        unsafe { experimental::freelist::alloc(layout, idx) }
    }
    #[cfg(all(not(feature = "x-freelist"), feature = "x-slab"))]
    {
        return unsafe { experimental::slab::alloc(layout, idx) };
    }
    #[cfg(all(
        not(feature = "x-freelist"),
        not(feature = "x-slab"),
        feature = "x-arena"
    ))]
    {
        return unsafe { experimental::arena::alloc(layout, idx) };
    }
    #[cfg(all(
        not(feature = "x-freelist"),
        not(feature = "x-slab"),
        not(feature = "x-arena"),
        feature = "x-bitmap"
    ))]
    {
        unsafe { experimental::bitmap::alloc(layout, idx) }
    }
}

#[cfg(any(
    feature = "x-freelist",
    feature = "x-slab",
    feature = "x-arena",
    feature = "x-bitmap"
))]
#[cfg_attr(feature = "hardening", allow(dead_code))]
pub(crate) unsafe fn experiment_dealloc(ptr: *mut u8, layout: Layout) {
    #[cfg(feature = "x-freelist")]
    {
        unsafe { experimental::freelist::dealloc(ptr, layout) };
    }
    #[cfg(all(not(feature = "x-freelist"), feature = "x-slab"))]
    {
        unsafe { experimental::slab::dealloc(ptr, layout) };
        return;
    }
    #[cfg(all(
        not(feature = "x-freelist"),
        not(feature = "x-slab"),
        feature = "x-arena"
    ))]
    {
        unsafe { experimental::arena::dealloc(ptr, layout) };
        return;
    }
    #[cfg(all(
        not(feature = "x-freelist"),
        not(feature = "x-slab"),
        not(feature = "x-arena"),
        feature = "x-bitmap"
    ))]
    {
        unsafe { experimental::bitmap::dealloc(ptr, layout) };
    }
}
