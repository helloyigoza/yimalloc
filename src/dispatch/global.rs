//! Raw dispatch and GlobalAlloc.
#![allow(unused_imports)]
use super::*;
use crate::classical::TcacheEngine;
use crate::profiles::AllocPolicy;
use crate::{class, os, stats};
use core::alloc::{GlobalAlloc, Layout};

/// Dispatcher used by both `GlobalAlloc` and the benchmark API.
///
/// # Safety
/// `layout` must be non-empty; the caller must pair each pointer with the same
/// layout at deallocation time.
#[inline(always)]
pub(crate) unsafe fn raw_alloc(layout: Layout) -> *mut u8 {
    unsafe { raw_alloc_for::<crate::Yimalloc>(layout) }
}

#[inline(always)]
pub(crate) unsafe fn raw_alloc_for<P: AllocPolicy + TcacheEngine>(layout: Layout) -> *mut u8 {
    let p = unsafe { raw_alloc_impl_for::<P>(layout) };
    #[cfg(feature = "profile")]
    {
        if p.is_null() {
            crate::profile::note_alloc_fail();
        } else {
            crate::profile::note_alloc(layout.size(), layout.align());
        }
    }
    p
}

#[inline(always)]
pub(crate) fn use_experiment_route<P: AllocPolicy>() -> bool {
    P::USE_EXPERIMENTS && has_experiment()
}

/// Unprofiled allocation dispatcher shared by profiled entry points and
/// internal paths (e.g. `GlobalAlloc::alloc_zeroed` and `realloc` under
/// experiments) that account at their outermost operation boundary.
///
/// # Safety
/// Same contract as [`raw_alloc`].
#[inline(always)]
pub(crate) unsafe fn raw_alloc_impl_for<P: AllocPolicy + TcacheEngine>(layout: Layout) -> *mut u8 {
    let size = layout.size();
    let align = layout.align();

    if !use_experiment_route::<P>() {
        if let Some(c) = class::class_for_layout(size, align, BIG_MAX) {
            // SAFETY: `c < SMALL_CLASSES` and its natural alignment covers `align`.
            return unsafe { P::tcache_alloc_small(size, c) };
        }
        // SAFETY: non-empty layout outside small classes.
        return unsafe { big_alloc_for::<P>(layout) };
    }

    if size <= BIG_MAX && align <= 16 {
        let idx = class::class_index(size) as u8;
        #[cfg(any(
            feature = "x-freelist",
            feature = "x-slab",
            feature = "x-arena",
            feature = "x-bitmap"
        ))]
        {
            // SAFETY: align <= 16 and `idx` is this layout's class.
            let p = unsafe { experiment_alloc(layout, idx) };
            if !p.is_null() {
                return p;
            }
        }
        // SAFETY: `idx` is valid and `align <= 16 <= class_align(idx)`.
        return unsafe { P::tcache_alloc_small(size, usize::from(idx)) };
    }

    if let Some(c) = class::class_for_layout(size, align, BIG_MAX) {
        // SAFETY: over-aligned small request handled by classical.
        return unsafe { P::tcache_alloc_small(size, c) };
    }

    // SAFETY: non-empty big layout.
    unsafe { big_alloc_for::<P>(layout) }
}

/// # Safety
/// `ptr` must be a live result of `raw_alloc` with the same `layout`.
#[inline(always)]
pub(crate) unsafe fn raw_dealloc(ptr: *mut u8, layout: Layout) {
    unsafe { raw_dealloc_for::<crate::Yimalloc>(ptr, layout) }
}

/// # Safety
/// `ptr` must be a live result of `raw_alloc_for::<P>` with the same `layout`.
#[inline(always)]
pub(crate) unsafe fn raw_dealloc_for<P: AllocPolicy + TcacheEngine>(ptr: *mut u8, layout: Layout) {
    if ptr.is_null() {
        return;
    }
    #[cfg(feature = "profile")]
    crate::profile::note_dealloc(layout.size());
    unsafe { raw_dealloc_impl_for::<P>(ptr, layout) };
}

/// Unprofiled deallocation dispatcher shared by profiled entry points and
/// internal paths that account at their outermost operation boundary.
///
/// # Safety
/// Same contract as [`raw_dealloc`].
#[inline(always)]
pub(crate) unsafe fn raw_dealloc_impl_for<P: AllocPolicy + TcacheEngine>(
    ptr: *mut u8,
    layout: Layout,
) {
    if ptr.is_null() {
        return;
    }
    let size = layout.size();
    let align = layout.align();

    if !use_experiment_route::<P>() {
        if let Some(c) = class::class_for_layout(size, align, BIG_MAX) {
            // SAFETY: matches `raw_alloc` routing.
            unsafe { P::tcache_dealloc_small(ptr, size, c) };
            return;
        }
        // SAFETY: matches `raw_alloc` big path.
        unsafe { big_dealloc_for::<P>(ptr, layout) };
        return;
    }

    if size <= BIG_MAX && align <= 16 {
        #[cfg(any(
            feature = "x-freelist",
            feature = "x-slab",
            feature = "x-arena",
            feature = "x-bitmap"
        ))]
        {
            // SAFETY: pointer came from the active experiment or classical fallback.
            unsafe { experiment_dealloc(ptr, layout) };
            return;
        }
    }

    if let Some(c) = class::class_for_layout(size, align, BIG_MAX) {
        // SAFETY: matches `raw_alloc` over-aligned classical path.
        unsafe { P::tcache_dealloc_small(ptr, size, c) };
        return;
    }

    // SAFETY: matches `raw_alloc` big path.
    unsafe { big_dealloc_for::<P>(ptr, layout) };
}

#[inline]
pub(crate) unsafe fn global_alloc_for<P: AllocPolicy + TcacheEngine>(layout: Layout) -> *mut u8 {
    let layout = if layout.size() == 0 {
        match Layout::from_size_align(1, layout.align()) {
            Ok(l) => l,
            Err(_) => {
                #[cfg(feature = "profile")]
                crate::profile::note_alloc_fail();
                return core::ptr::null_mut();
            }
        }
    } else {
        layout
    };
    // SAFETY: layout is non-empty; GlobalAlloc caller upholds pairing rules.
    unsafe { raw_alloc_for::<P>(layout) }
}

#[inline]
pub(crate) unsafe fn global_dealloc_for<P: AllocPolicy + TcacheEngine>(
    ptr: *mut u8,
    layout: Layout,
) {
    if ptr.is_null() {
        return;
    }
    let layout = if layout.size() == 0 {
        match Layout::from_size_align(1, layout.align()) {
            Ok(l) => l,
            Err(_) => return,
        }
    } else {
        layout
    };
    // SAFETY: pointer came from this allocator with the same layout.
    unsafe { raw_dealloc_for::<P>(ptr, layout) };
}

#[inline]
pub(crate) unsafe fn global_alloc_zeroed_for<P: AllocPolicy + TcacheEngine>(
    layout: Layout,
) -> *mut u8 {
    let norm_layout = if layout.size() == 0 {
        match Layout::from_size_align(1, layout.align()) {
            Ok(l) => l,
            Err(_) => {
                #[cfg(feature = "profile")]
                crate::profile::note_alloc_zeroed(1, layout.align(), false);
                return core::ptr::null_mut();
            }
        }
    } else {
        layout
    };
    let class = class::class_for_layout(norm_layout.size(), norm_layout.align(), BIG_MAX);
    let Some(c) = class else {
        // SAFETY: non-empty big layout routed directly to big zeroed path.
        let p = unsafe { big_alloc_zeroed_for::<P>(norm_layout) };
        #[cfg(feature = "profile")]
        crate::profile::note_alloc_zeroed(norm_layout.size(), norm_layout.align(), !p.is_null());
        return p;
    };
    let p = if !use_experiment_route::<P>() {
        // SAFETY: `c` is the class for this layout.
        unsafe { P::tcache_alloc_small(norm_layout.size(), c) }
    } else {
        // SAFETY: experiments may own the small route; use the unprofiled
        // dispatcher because `alloc_zeroed` accounts the operation once.
        unsafe { raw_alloc_impl_for::<P>(norm_layout) }
    };
    if p.is_null() {
        #[cfg(feature = "profile")]
        crate::profile::note_alloc_zeroed(norm_layout.size(), norm_layout.align(), false);
        return p;
    }
    // SAFETY: p has at least layout.size() writable bytes.
    unsafe { core::ptr::write_bytes(p, 0, layout.size()) };
    #[cfg(feature = "profile")]
    crate::profile::note_alloc_zeroed(norm_layout.size(), norm_layout.align(), true);
    p
}

#[inline]
pub(crate) unsafe fn global_realloc_for<P: AllocPolicy + TcacheEngine>(
    ptr: *mut u8,
    layout: Layout,
    new_size: usize,
) -> *mut u8 {
    if ptr.is_null() {
        let new_layout = match Layout::from_size_align(new_size.max(1), layout.align()) {
            Ok(l) => l,
            Err(_) => {
                #[cfg(feature = "profile")]
                crate::profile::note_alloc_fail();
                return core::ptr::null_mut();
            }
        };
        // SAFETY: null input; delegate to alloc with normalized size.
        let p = unsafe { global_alloc_for::<P>(new_layout) };
        #[cfg(feature = "profile")]
        if !p.is_null() {
            crate::profile::note_realloc_null_success();
        }
        return p;
    }
    let new_size = new_size.max(1);
    let old_norm = layout.size().max(1);

    let old_class = class::class_for_layout(old_norm, layout.align(), BIG_MAX);
    let new_class = class::class_for_layout(new_size, layout.align(), BIG_MAX);

    // Fast path: both requests resolve to the exact same size class.
    if old_class.is_some() && old_class == new_class {
        stats::note_realloc(old_norm, new_size);
        #[cfg(feature = "profile")]
        crate::profile::note_realloc_success(old_norm, new_size, layout.align());
        return ptr;
    }

    // Big -> big: resized through the `os` backend (`LargeSegmentPool`
    // in-place growth/shrink, or `mremap` for standalone mappings).
    if old_class.is_none() && new_class.is_none() {
        // SAFETY: both layouts route to the big path.
        let p = unsafe { big_realloc_system_for::<P>(ptr, layout, new_size) };
        #[cfg(feature = "profile")]
        if p.is_null() {
            crate::profile::note_realloc_fail();
        } else {
            crate::profile::note_realloc_success(old_norm, new_size, layout.align());
        }
        return p;
    }

    let new_layout = match Layout::from_size_align(new_size, layout.align()) {
        Ok(l) => l,
        Err(_) => {
            #[cfg(feature = "profile")]
            crate::profile::note_realloc_fail();
            return core::ptr::null_mut();
        }
    };
    // Validate the normalized old layout before allocating anything so an
    // impossible invalid layout cannot leak a newly allocated block.
    let old_layout = match Layout::from_size_align(old_norm, layout.align()) {
        Ok(l) => l,
        Err(_) => {
            #[cfg(feature = "profile")]
            crate::profile::note_realloc_fail();
            return core::ptr::null_mut();
        }
    };
    let new_ptr = if !use_experiment_route::<P>() {
        match new_class {
            // SAFETY: `c` is the class for the new layout.
            Some(c) => unsafe { P::tcache_alloc_small(new_size, c) },
            // SAFETY: non-small new layout uses the big path.
            None => unsafe { big_alloc_for::<P>(new_layout) },
        }
    } else {
        // SAFETY: experiments may own the small route; unprofiled because
        // `realloc` accounts the logical transition once at the end.
        unsafe { raw_alloc_impl_for::<P>(new_layout) }
    };
    if new_ptr.is_null() {
        #[cfg(feature = "profile")]
        crate::profile::note_realloc_fail();
        return core::ptr::null_mut();
    }
    let copy = layout.size().min(new_size);
    // SAFETY: both blocks have at least `copy` valid bytes and are distinct.
    unsafe { core::ptr::copy_nonoverlapping(ptr, new_ptr, copy) };
    if !use_experiment_route::<P>() {
        match old_class {
            // SAFETY: pointer came from this allocator with the old class.
            Some(c) => unsafe { P::tcache_dealloc_small(ptr, old_norm, c) },
            // SAFETY: pointer came from the big path with the old layout.
            None => unsafe { big_dealloc_for::<P>(ptr, old_layout) },
        }
    } else {
        // SAFETY: pointer came from this allocator with the original layout.
        unsafe { raw_dealloc_impl_for::<P>(ptr, old_layout) };
    }
    #[cfg(feature = "profile")]
    crate::profile::note_realloc_success(old_norm, new_size, layout.align());
    new_ptr
}

unsafe impl GlobalAlloc for Yimalloc {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: GlobalAlloc contract forwarded verbatim.
        unsafe { global_alloc_for::<Yimalloc>(layout) }
    }

    #[inline]
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: GlobalAlloc contract forwarded verbatim.
        unsafe { global_dealloc_for::<Yimalloc>(ptr, layout) }
    }

    #[inline]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: GlobalAlloc contract forwarded verbatim.
        unsafe { global_alloc_zeroed_for::<Yimalloc>(layout) }
    }

    #[inline]
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: GlobalAlloc contract forwarded verbatim.
        unsafe { global_realloc_for::<Yimalloc>(ptr, layout, new_size) }
    }
}

/// Run `f` with the internal instance of the allocator.
///
/// The allocator is a stateless ZST with process-global internals, so there is
/// no per-instance state to enter or leave: this is a thin passthrough kept for
/// API compatibility and for call sites that want to express intent.
pub fn with_allocator<R>(f: impl FnOnce() -> R) -> R {
    f()
}

/// Allocate for benchmarking without going through the process global allocator.
#[inline(always)]
pub fn benchmark_alloc(size: usize, align: usize) -> *mut u8 {
    let layout = match Layout::from_size_align(size.max(1), align.max(1)) {
        Ok(l) => l,
        Err(_) => {
            #[cfg(feature = "profile")]
            crate::profile::note_alloc_fail();
            return core::ptr::null_mut();
        }
    };
    // SAFETY: layout is non-empty and valid; caller pairs with benchmark_dealloc.
    unsafe { raw_alloc(layout) }
}

/// Free a pointer returned by `benchmark_alloc`.
///
/// # Safety
/// `p` must be null or a live pointer returned by `benchmark_alloc(size, align)`
/// (or `benchmark_realloc`) that has not yet been freed.
#[inline(always)]
pub unsafe fn benchmark_dealloc(p: *mut u8, size: usize, align: usize) {
    if p.is_null() {
        return;
    }
    let layout = match Layout::from_size_align(size.max(1), align.max(1)) {
        Ok(l) => l,
        Err(_) => return,
    };
    // SAFETY: pointer came from raw_alloc with this layout.
    unsafe { raw_dealloc(p, layout) };
}

/// Reallocate a pointer returned by `benchmark_alloc` (mirrors `GlobalAlloc::realloc`).
///
/// # Safety
/// `p` must be null or a live pointer returned by `benchmark_alloc(old_size, align)`
/// (or `benchmark_realloc`) that has not yet been freed.
#[inline(always)]
pub unsafe fn benchmark_realloc(
    p: *mut u8,
    old_size: usize,
    align: usize,
    new_size: usize,
) -> *mut u8 {
    let layout = match Layout::from_size_align(old_size.max(1), align.max(1)) {
        Ok(l) => l,
        Err(_) => return core::ptr::null_mut(),
    };
    // SAFETY: layout is valid; caller pairs with benchmark_alloc/benchmark_dealloc.
    unsafe { Yimalloc.realloc(p, layout, new_size) }
}
