//! `alloc` submodule.
#[allow(unused_imports)]
use super::*;

/// Allocate `size` bytes aligned to `align` (`align` power of two >= 1).
///
/// # Safety
/// Standard C-ABI allocation entrypoint; the returned pointer must eventually be
/// freed via [`yi_c_free`] or reallocated via [`yi_c_realloc`].
#[inline(always)]
pub unsafe fn yi_c_malloc_aligned(size: usize, align: usize) -> *mut u8 {
    let norm = size.max(1);
    let align = align.max(1);
    let Ok(layout) = Layout::from_size_align(norm, align) else {
        #[cfg(feature = "profile")]
        crate::profile::note_alloc_fail();
        return null_mut();
    };
    if fast_small_tracked() {
        if let Some(c) = class::class_for_layout(norm, align, BIG_MAX) {
            let stride = class::class_size(c);
            let p = unsafe { classical::alloc_small(stride, c) };
            #[cfg(feature = "profile")]
            if p.is_null() {
                crate::profile::note_alloc_fail();
            } else {
                crate::profile::note_alloc(norm, align);
            }
            return p;
        }
    }
    // Big / fallback path delegates to `crate::raw_alloc`, which records
    // `note_alloc` or `note_alloc_fail` exactly once.
    let p = unsafe { crate::raw_alloc(layout) };
    if p.is_null() {
        return null_mut();
    }
    if !fast_small_tracked() {
        if !map_insert(p as usize, norm, align) {
            unsafe { crate::raw_dealloc(p, layout) };
            return null_mut();
        }
    } else {
        match os::seg_bitmap_tag(p as usize) {
            os::SEG_TAG_LARGE => unsafe {
                os::large_seg_set_meta(p as usize, norm, align);
            },
            os::SEG_TAG_SMALL => {}
            _ => {
                if !map_insert(p as usize, norm, align) {
                    unsafe { crate::raw_dealloc(p, layout) };
                    return null_mut();
                }
            }
        }
    }
    p
}

/// C `malloc(size)`.
///
/// # Safety
/// Equivalent to C `malloc`: caller owns the returned non-null buffer up to
/// `size` bytes until passed to [`yi_c_free`] or [`yi_c_realloc`].
#[inline(always)]
pub unsafe fn yi_c_malloc(size: usize) -> *mut u8 {
    let norm = size.max(1);
    // Fixed 16-byte alignment: bypass Layout validation / align rounding on
    // the common C malloc path.
    if fast_small_tracked() && norm <= BIG_MAX {
        let c = class::class_index(norm);
        let stride = class::class_size(c);
        let p = unsafe { classical::alloc_small(stride, c) };
        #[cfg(feature = "profile")]
        if p.is_null() {
            crate::profile::note_alloc_fail();
        } else {
            crate::profile::note_alloc(norm, 16);
        }
        return p;
    }
    unsafe { yi_c_malloc_aligned(size, 16) }
}

/// C `calloc(nmemb, size)`.
///
/// # Safety
/// Equivalent to C `calloc`.
#[inline]
pub unsafe fn yi_c_calloc(nmemb: usize, size: usize) -> *mut u8 {
    let Some(total) = nmemb.checked_mul(size) else {
        #[cfg(feature = "profile")]
        crate::profile::note_alloc_fail();
        return null_mut();
    };
    let norm = total.max(1);
    let Ok(layout) = Layout::from_size_align(norm, 16) else {
        #[cfg(feature = "profile")]
        crate::profile::note_alloc_fail();
        return null_mut();
    };
    if fast_small_tracked() {
        if let Some(c) = class::class_for_layout(norm, 16, BIG_MAX) {
            let stride = class::class_size(c);
            let p = unsafe { classical::alloc_small(stride, c) };
            if !p.is_null() {
                // SAFETY: caller owns `stride >= norm` bytes from `alloc_small`.
                unsafe { core::ptr::write_bytes(p, 0, norm) };
            }
            #[cfg(feature = "profile")]
            crate::profile::note_alloc_zeroed(norm, 16, !p.is_null());
            return p;
        }
    }
    // Big / fallback path delegates to `GlobalAlloc::alloc_zeroed`, which
    // records `note_alloc_zeroed` (or `note_alloc_fail`) exactly once.
    let p = unsafe { crate::Yimalloc.alloc_zeroed(layout) };
    if p.is_null() {
        return null_mut();
    }
    if !fast_small_tracked() {
        if !map_insert(p as usize, norm, 16) {
            unsafe { crate::raw_dealloc(p, layout) };
            return null_mut();
        }
    } else {
        match os::seg_bitmap_tag(p as usize) {
            os::SEG_TAG_LARGE => unsafe {
                os::large_seg_set_meta(p as usize, norm, 16);
            },
            os::SEG_TAG_SMALL => {}
            _ => {
                if !map_insert(p as usize, norm, 16) {
                    unsafe { crate::raw_dealloc(p, layout) };
                    return null_mut();
                }
            }
        }
    }
    p
}

/// C `free(ptr)`.
///
/// # Safety
/// `ptr` must be null or a live pointer previously returned by this C ABI.
#[inline(always)]
pub unsafe fn yi_c_free(ptr: *mut u8) {
    if ptr.is_null() {
        return;
    }
    let addr = ptr as usize;
    if fast_small_tracked() {
        match os::seg_bitmap_tag(addr) {
            os::SEG_TAG_SMALL => {
                if let Some((stride, _align, c)) = unsafe { classical::cabi_small_info(ptr) } {
                    unsafe { classical::dealloc_small(ptr, stride, c) };
                    #[cfg(feature = "profile")]
                    crate::profile::note_dealloc(stride);
                    return;
                }
            }
            os::SEG_TAG_LARGE => {
                if let Some((size, align)) = unsafe { os::large_seg_take_meta(addr) } {
                    if let Ok(layout) = Layout::from_size_align(size, align) {
                        unsafe { crate::raw_dealloc(ptr, layout) };
                    }
                    return;
                }
            }
            _ => {}
        }
    }
    if let Some((size, align)) = map_remove(addr) {
        if let Ok(layout) = Layout::from_size_align(size, align) {
            unsafe { crate::raw_dealloc(ptr, layout) };
        }
    }
}
