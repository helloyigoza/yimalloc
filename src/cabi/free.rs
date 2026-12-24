//! `free` submodule.
#[allow(unused_imports)]
use super::*;

/// C `malloc_usable_size(ptr)`.
///
/// # Safety
/// `ptr` must be null or a live pointer previously returned by this C ABI.
#[inline]
pub unsafe fn yi_c_malloc_usable_size(ptr: *mut u8) -> usize {
    if ptr.is_null() {
        return 0;
    }
    let addr = ptr as usize;
    if fast_small_tracked() {
        match os::seg_bitmap_tag(addr) {
            os::SEG_TAG_SMALL => {
                if let Some((size, _, _)) = unsafe { classical::cabi_small_info(ptr) } {
                    return size;
                }
            }
            os::SEG_TAG_LARGE => {
                if let Some(usable) = unsafe { os::large_seg_usable_size(addr) } {
                    return usable;
                }
            }
            _ => {}
        }
    }
    if let Some((size, align)) = map_get(addr) {
        if let Some(c) = class::class_for_layout(size, align, BIG_MAX) {
            return class::class_size(c);
        }
        return crate::big_usable_size(size, align);
    }
    0
}

/// C `realloc(ptr, new_size)`.
///
/// # Safety
/// `ptr` must be null or a live pointer previously returned by this C ABI.
#[inline]
pub unsafe fn yi_c_realloc(ptr: *mut u8, new_size: usize) -> *mut u8 {
    const C_REALLOC_ALIGN: usize = 16;
    if ptr.is_null() {
        // `yi_c_malloc` accounts the allocation (or failure) once; realloc of
        // NULL additionally bumps `realloc_count` on success, as in `lib.rs`.
        let p = unsafe { yi_c_malloc(new_size) };
        #[cfg(feature = "profile")]
        if !p.is_null() {
            crate::profile::note_realloc_null_success();
        }
        return p;
    }
    if new_size == 0 {
        unsafe { yi_c_free(ptr) };
        return null_mut();
    }
    let addr = ptr as usize;
    let tracked = fast_small_tracked();
    let tag = if tracked { os::seg_bitmap_tag(addr) } else { 0 };
    if tracked && tag == os::SEG_TAG_SMALL {
        if let Some((old_stride, _old_class_align, c)) = unsafe { classical::cabi_small_info(ptr) }
        {
            // Same-class fast path: returning `ptr` keeps whatever alignment
            // the block already has (>= the originally requested one), so it
            // is always at least max_align_t.
            if let Some(nc) = class::class_for_layout(new_size, C_REALLOC_ALIGN, BIG_MAX) {
                if nc == c
                    || (old_stride > 16 && new_size >= old_stride / 2 && new_size <= old_stride)
                {
                    // Same-class or one-octave shrink hysteresis: returning `ptr`
                    // in place preserves its (>= 16-byte) alignment and data.
                    #[cfg(feature = "profile")]
                    crate::profile::note_realloc_success(old_stride, new_size, C_REALLOC_ALIGN);
                    return ptr;
                }
            }
            // Small -> small realloc: use unprofiled `alloc_small`/`dealloc_small`
            // and emit ONE `note_realloc_success` (mirrors `global_realloc_for`).
            if tracked {
                if let Some(nc) = class::class_for_layout(new_size, C_REALLOC_ALIGN, BIG_MAX) {
                    let stride = class::class_size(nc);
                    let new_ptr = unsafe { classical::alloc_small(stride, nc) };
                    #[cfg(feature = "profile")]
                    if new_ptr.is_null() {
                        crate::profile::note_realloc_fail();
                    }
                    if new_ptr.is_null() {
                        return null_mut();
                    }
                    let copy = old_stride.min(new_size);
                    unsafe {
                        core::ptr::copy_nonoverlapping(ptr, new_ptr, copy);
                        classical::dealloc_small(ptr, old_stride, c);
                    }
                    #[cfg(feature = "profile")]
                    crate::profile::note_realloc_success(old_stride, new_size, C_REALLOC_ALIGN);
                    return new_ptr;
                }
            }
            // Small -> big realloc: `yi_c_malloc_aligned` records `note_alloc`
            // (or `note_alloc_fail`) once; on success record the unprofiled old
            // `dealloc_small` and bump `realloc_count` without a second alloc.
            let new_ptr = unsafe { yi_c_malloc_aligned(new_size, C_REALLOC_ALIGN) };
            if new_ptr.is_null() {
                return null_mut();
            }
            let copy = old_stride.min(new_size);
            unsafe {
                core::ptr::copy_nonoverlapping(ptr, new_ptr, copy);
                classical::dealloc_small(ptr, old_stride, c);
            }
            #[cfg(feature = "profile")]
            {
                crate::profile::note_dealloc(old_stride);
                crate::profile::note_realloc_null_success();
            }
            return new_ptr;
        }
    }
    let (old_large, old_size, old_align) = if tracked && tag == os::SEG_TAG_LARGE {
        if let Some((s, a)) = unsafe { os::large_seg_lookup_meta(addr) } {
            (true, s, a)
        } else if let Some((s, a)) = map_get(addr) {
            (false, s, a)
        } else {
            return null_mut();
        }
    } else if let Some((s, a)) = map_get(addr) {
        (false, s, a)
    } else {
        return null_mut();
    };
    // `old_layout` MUST keep `old_align`: it is the alignment the block was
    // truly allocated with, and `raw_dealloc(ptr, old_layout)` below dispatches
    // on it. A 32768-aligned block freed with align 16 would be misrouted into
    // the large pool instead of `munmap`.
    let Ok(old_layout) = Layout::from_size_align(old_size, old_align) else {
        return null_mut();
    };
    let new_small = tracked && matches!(route(new_size, C_REALLOC_ALIGN), Route::Classical);

    // 1) In-place resize at the exact same address: never fails metadata update.
    if !new_small && unsafe { crate::try_realloc_in_place(ptr, old_layout, new_size) }.is_some() {
        // Same block, same true alignment: `old_align` stays recorded.
        if old_large {
            unsafe { os::large_seg_set_meta(addr, new_size, old_align) };
        } else {
            let _ = map_update(addr, new_size, old_align);
        }
        #[cfg(feature = "profile")]
        crate::profile::note_realloc_success(old_size, new_size, old_align);
        return ptr;
    }

    // 2) Relocating path: allocate & register new block BEFORE freeing `ptr` so
    // any OOM preserves `ptr` intact as required by ISO C / POSIX `realloc`.
    // Inner alloc/dealloc record `note_alloc`/`note_dealloc` (or `note_alloc_fail`)
    // once each; bump `realloc_count` on success without a second transition.
    let new_ptr = unsafe { yi_c_malloc_aligned(new_size, C_REALLOC_ALIGN) };
    if new_ptr.is_null() {
        return null_mut();
    }
    let copy = old_size.min(new_size);
    unsafe {
        core::ptr::copy_nonoverlapping(ptr, new_ptr, copy);
        if old_large {
            let _ = os::large_seg_take_meta(addr);
        } else {
            let _ = map_remove(addr);
        }
        crate::raw_dealloc(ptr, old_layout);
    }
    #[cfg(feature = "profile")]
    crate::profile::note_realloc_null_success();
    new_ptr
}

/// C `reallocarray(ptr, nmemb, size)`.
///
/// # Safety
/// Same preconditions as [`yi_c_realloc`].
#[inline]
pub unsafe fn yi_c_reallocarray(ptr: *mut u8, nmemb: usize, size: usize) -> *mut u8 {
    let Some(total) = nmemb.checked_mul(size) else {
        return null_mut();
    };
    unsafe { yi_c_realloc(ptr, total) }
}

/// C `posix_memalign(memptr, alignment, size)`.
///
/// # Safety
/// `memptr` must be writable when valid and non-null.
#[inline]
pub unsafe fn yi_c_posix_memalign(
    memptr: *mut *mut u8,
    alignment: usize,
    size: usize,
) -> core::ffi::c_int {
    const EINVAL: core::ffi::c_int = 22;
    const ENOMEM: core::ffi::c_int = 12;
    if memptr.is_null() || !alignment.is_power_of_two() || alignment < core::mem::size_of::<usize>()
    {
        return EINVAL;
    }
    let p = unsafe { yi_c_malloc_aligned(size, alignment) };
    if p.is_null() {
        return ENOMEM;
    }
    unsafe { *memptr = p };
    0
}

/// C `aligned_alloc(alignment, size)` / `memalign(alignment, size)`.
///
/// # Safety
/// `alignment` must be a power of two; returned memory must go to [`yi_c_free`] or [`yi_c_realloc`].
#[inline]
pub unsafe fn yi_c_aligned_alloc(alignment: usize, size: usize) -> *mut u8 {
    if !alignment.is_power_of_two() {
        return null_mut();
    }
    unsafe { yi_c_malloc_aligned(size, alignment) }
}

/// C `valloc(size)`.
///
/// # Safety
/// Same preconditions as [`yi_c_malloc`].
#[inline]
pub unsafe fn yi_c_valloc(size: usize) -> *mut u8 {
    let page = crate::os::page_size();
    unsafe { yi_c_malloc_aligned(size, page) }
}

/// C `pvalloc(size)`.
///
/// # Safety
/// Same preconditions as [`yi_c_malloc`].
#[inline]
pub unsafe fn yi_c_pvalloc(size: usize) -> *mut u8 {
    let page = crate::os::page_size();
    debug_assert!(page.is_power_of_two() && page >= 4096);
    // Round up to a page multiple. `checked_add` (not `saturating_add`) so a
    // request near `usize::MAX` fails instead of wrapping to a *smaller*
    // rounded size, which would hand out a block tinier than requested.
    let Some(rounded) = size.max(1).checked_add(page - 1) else {
        return null_mut();
    };
    let rounded = rounded & !page.wrapping_sub(1);
    unsafe { yi_c_malloc_aligned(rounded, page) }
}

/// `malloc_trim(pad)` support: drain the allocator's warm pools.
///
/// Returns glibc's documented value: 1 when memory was actually released to the
/// OS, 0 otherwise. `pad` is ignored (this allocator has no single "top" heap
/// whose trailing free bytes could be kept).
///
/// Deliberately NOT provided: `mallinfo` / `mallinfo2` / `mallopt` /
/// `malloc_stats`. Their struct layout is ABI-visible and their semantics
/// (arena accounting, option tuning) cannot be honoured faithfully; faking them
/// would silently mislead callers, which is worse than letting libc's versions
/// answer or omitting them.
#[inline]
pub fn yi_c_malloc_trim(_pad: usize) -> core::ffi::c_int {
    if crate::purge() > 0 {
        1
    } else {
        0
    }
}

/// C23 sized free (`free_sized`) and C++14/17 sized `operator delete` helper.
///
/// SAFETY / CORRECTNESS: the caller's `size` is ONLY a fast filter and class
/// hint — NEVER used to index `bins` or compute `stride`. The true class and
/// stride are always read from `classical::cabi_small_info` (`PageHdr`), so a
/// `sizeof(Base)` vs `sizeof(Derived)` mismatch (or C23 `free_sized` with a
/// wrong size on a UB call) cannot push a block into a wrong size-class bin.
/// Interior-pointer validation inside `cabi_small_info` is kept in ALL builds.
///
/// Profile hooks mirror `yi_c_free`'s small path (`dealloc_small` is unprofiled
/// so `note_dealloc(stride)` is emitted exactly once).
///
/// # Safety
///
/// `ptr` must be null or a live pointer returned by this C ABI (`yi_c_malloc`,
/// `yi_c_calloc`, `yi_c_realloc`, `yi_c_aligned_alloc`, ...). `size`/`align`
/// are caller hints only and are never trusted for bin or stride selection, so
/// a mismatched hint (C23/C++ UB by the caller) cannot corrupt the allocator.
#[inline(always)]
pub unsafe fn yi_c_free_sized(ptr: *mut u8, size: usize, align: usize) {
    if ptr.is_null() {
        return;
    }
    if fast_small_tracked() && size <= BIG_MAX && align <= 16 {
        let addr = ptr as usize;
        if addr & 15 == 0 && os::seg_bitmap_tag(addr) == os::SEG_TAG_SMALL {
            if let Some((stride, _align, c_real)) = unsafe { classical::cabi_small_info(ptr) } {
                // Verify the caller's size hint at least lands in the same class
                // (or skip checking class hint entirely — `PageHdr` is ground truth).
                // We deliberately do NOT require `c_hint == c_real`: sized-delete
                // base-subobject calls can legitimately pass a different class.
                unsafe { classical::dealloc_small(ptr, stride, c_real) };
                #[cfg(feature = "profile")]
                crate::profile::note_dealloc(stride);
                return;
            }
        }
    }
    unsafe { yi_c_free(ptr) };
}

/// C23 `free_aligned_sized` / C++17 aligned sized `operator delete`.
///
/// # Safety
///
/// Same contract as [`yi_c_free_sized`]: `ptr` must be null or a live C-ABI
/// pointer, and `align`/`size` are caller hints (never trusted for routing).
#[inline(always)]
pub unsafe fn yi_c_free_aligned_sized(ptr: *mut u8, align: usize, size: usize) {
    unsafe { yi_c_free_sized(ptr, size, align) };
}
