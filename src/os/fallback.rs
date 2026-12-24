//! `std::alloc::System` fallback used on Miri, `--features system-backing`,
//! and targets without a native VM backend.

use crate::profiles::AllocPolicy;
use core::alloc::{GlobalAlloc, Layout};
use std::alloc::System;

pub(crate) const PAGE_SIZE: usize = 64 * 1024;

/// Kernel page size for C `valloc`/`pvalloc` rounding on the `System`-backed
/// path (non-Linux, Miri, or `--features system-backing`). Linux 16/64 KiB
/// kernels running with `system-backing` must still report the real
/// `AT_PAGESZ` so `valloc`/`pvalloc` honour the platform page alignment.
#[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
#[inline]
pub(crate) fn page_size() -> usize {
    #[cfg(all(target_os = "linux", any(target_env = "gnu", target_env = "musl")))]
    {
        const AT_PAGESZ: core::ffi::c_ulong = 6;
        extern "C" {
            fn getauxval(type_: core::ffi::c_ulong) -> core::ffi::c_ulong;
        }
        // SAFETY: `getauxval` reads loader state without allocating.
        let v = unsafe { getauxval(AT_PAGESZ) } as usize;
        if v.is_power_of_two() && (4096..=65536).contains(&v) {
            return v;
        }
    }
    4096
}

/// No warm OS pools on the `System`-backed path.
#[inline]
pub(crate) fn purge_warm_pools() -> usize {
    #[cfg(feature = "profile")]
    crate::profile::note_purge_warm_call();
    0
}

#[cfg(feature = "c-abi")]
pub(crate) const SEG_TAG_SMALL: u8 = 1;
#[cfg(feature = "c-abi")]
pub(crate) const SEG_TAG_LARGE: u8 = 2;

#[cfg(feature = "c-abi")]
#[inline(always)]
pub(crate) fn seg_bitmap_tag(_ptr: usize) -> u8 {
    0
}

#[cfg(feature = "c-abi")]
#[inline(always)]
pub(crate) unsafe fn large_seg_set_meta(_addr: usize, _req_size: usize, _align: usize) {}

#[cfg(feature = "c-abi")]
#[inline(always)]
pub(crate) unsafe fn large_seg_lookup_meta(_addr: usize) -> Option<(usize, usize)> {
    None
}

#[cfg(feature = "c-abi")]
#[inline(always)]
pub(crate) unsafe fn large_seg_usable_size(_addr: usize) -> Option<usize> {
    None
}

#[cfg(feature = "c-abi")]
#[inline(always)]
pub(crate) unsafe fn large_seg_take_meta(_addr: usize) -> Option<(usize, usize)> {
    None
}

#[allow(dead_code)]
#[inline(always)]
pub(crate) fn seg_bitmap_contains_small_page(_ptr: usize) -> bool {
    false
}

/// No `getrandom` on the `System`-backed path (non-Linux, Miri, or
/// `system-backing`); the hardening cookie falls back to address mixing.
#[cfg_attr(not(feature = "hardening"), allow(dead_code))]
#[inline(always)]
pub(crate) fn random_seed() -> Option<u64> {
    None
}

pub(crate) fn alloc_small_page_for<P: AllocPolicy>() -> *mut u8 {
    #[cfg(feature = "profile")]
    crate::profile::note_small_page_alloc();
    let Ok(layout) = Layout::from_size_align(PAGE_SIZE, PAGE_SIZE) else {
        return core::ptr::null_mut();
    };
    unsafe { System.alloc(layout) }
}

pub(crate) unsafe fn free_small_page_for<P: AllocPolicy>(ptr: *mut u8) {
    #[cfg(feature = "profile")]
    crate::profile::note_small_page_free();
    if let Ok(layout) = Layout::from_size_align(PAGE_SIZE, PAGE_SIZE) {
        unsafe { System.dealloc(ptr, layout) };
    }
}

pub(crate) unsafe fn big_alloc_for<P: AllocPolicy>(layout: Layout) -> *mut u8 {
    #[cfg(feature = "profile")]
    crate::profile::note_big_alloc();
    unsafe { System.alloc(layout) }
}

pub(crate) unsafe fn big_alloc_zeroed_for<P: AllocPolicy>(
    layout: Layout,
    _zero_len: usize,
) -> *mut u8 {
    #[cfg(feature = "profile")]
    crate::profile::note_big_alloc_zeroed();
    unsafe { System.alloc_zeroed(layout) }
}

pub(crate) unsafe fn big_dealloc_for<P: AllocPolicy>(ptr: *mut u8, layout: Layout) {
    #[cfg(feature = "profile")]
    crate::profile::note_big_dealloc();
    unsafe { System.dealloc(ptr, layout) };
}

pub(crate) unsafe fn big_realloc_for<P: AllocPolicy>(
    ptr: *mut u8,
    old_layout: Layout,
    new_layout: Layout,
    copy_len: usize,
) -> *mut u8 {
    if old_layout == new_layout {
        return ptr;
    }
    if old_layout.align() <= 16 && new_layout.align() <= 16 {
        let p = unsafe { System.realloc(ptr, old_layout, new_layout.size()) };
        if !p.is_null() {
            return p;
        }
    }
    let new_ptr = unsafe { System.alloc(new_layout) };
    if new_ptr.is_null() {
        return core::ptr::null_mut();
    }
    unsafe { core::ptr::copy_nonoverlapping(ptr, new_ptr, copy_len) };
    unsafe { System.dealloc(ptr, old_layout) };
    new_ptr
}

#[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
pub(crate) unsafe fn try_big_realloc_in_place_for<P: AllocPolicy>(
    _ptr: *mut u8,
    old_layout: Layout,
    new_layout: Layout,
) -> bool {
    old_layout == new_layout
}

#[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
pub(crate) unsafe fn atfork_prepare() {}
#[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
pub(crate) unsafe fn atfork_parent() {}
#[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
pub(crate) unsafe fn atfork_child() {}

#[allow(dead_code)]
pub(crate) const fn uses_direct_vm() -> bool {
    false
}

#[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
pub(crate) unsafe fn vm_alloc_raw(bytes: usize) -> *mut u8 {
    let Ok(l) = Layout::from_size_align(bytes.max(1), 16) else {
        return core::ptr::null_mut();
    };
    unsafe { System.alloc(l) }
}

#[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
pub(crate) unsafe fn vm_free_raw(ptr: *mut u8, bytes: usize) {
    if !ptr.is_null() && bytes != 0 {
        if let Ok(l) = Layout::from_size_align(bytes, 16) {
            unsafe { System.dealloc(ptr, l) };
        }
    }
}

/// No retained large-bin blocks on the `System`-backed path.
#[inline]
pub(crate) fn purge_large_bins_for<P: AllocPolicy>() -> usize {
    #[cfg(feature = "profile")]
    crate::profile::note_purge_large_bin_call();
    0
}
