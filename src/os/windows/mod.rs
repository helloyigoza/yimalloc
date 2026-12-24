//! Windows native VM backend (`VirtualAlloc` / `VirtualFree` / `VirtualProtect`).
//!
//! Submodules keep the Win32 boundary, segment tables, small-page pool, and
//! large/huge paths separate. The parent `os` module re-exports this `imp`
//! surface so `classical` and `cabi` stay backend-agnostic.

mod bitmap;
mod large;
mod small;
mod table;
mod vm;

use crate::profiles::AllocPolicy;
use core::alloc::Layout;
use core::ptr::null_mut;

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const PAGE_SIZE: usize = vm::PAGE_SIZE;

#[cfg(feature = "c-abi")]
pub(crate) const SEG_TAG_SMALL: u8 = bitmap::SEG_TAG_SMALL;
#[cfg(feature = "c-abi")]
pub(crate) const SEG_TAG_LARGE: u8 = bitmap::SEG_TAG_LARGE;

pub(crate) fn page_size() -> usize {
    vm::page_size()
}

pub(crate) fn purge_warm_pools() -> usize {
    #[cfg(feature = "profile")]
    crate::profile::note_purge_warm_call();
    large::purge_huge_cache() + small::purge_warm_small()
}

#[cfg(feature = "c-abi")]
#[inline(always)]
pub(crate) fn seg_bitmap_tag(ptr: usize) -> u8 {
    bitmap::tag(ptr)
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
pub(crate) fn seg_bitmap_contains_small_page(ptr: usize) -> bool {
    bitmap::contains_small_page(ptr)
}

#[cfg_attr(not(feature = "hardening-light"), allow(dead_code))]
#[inline(always)]
pub(crate) fn random_seed() -> Option<u64> {
    vm::random_seed()
}

pub(crate) fn alloc_small_page_for<P: AllocPolicy>() -> *mut u8 {
    small::alloc_small_page_for::<P>()
}

pub(crate) unsafe fn free_small_page_for<P: AllocPolicy>(ptr: *mut u8) {
    unsafe { small::free_small_page_for::<P>(ptr) }
}

pub(crate) unsafe fn big_alloc_for<P: AllocPolicy>(layout: Layout) -> *mut u8 {
    unsafe { large::big_alloc_for::<P>(layout) }
}

pub(crate) unsafe fn big_alloc_zeroed_for<P: AllocPolicy>(
    layout: Layout,
    zero_len: usize,
) -> *mut u8 {
    unsafe { large::big_alloc_zeroed_for::<P>(layout, zero_len) }
}

pub(crate) unsafe fn big_dealloc_for<P: AllocPolicy>(ptr: *mut u8, layout: Layout) {
    unsafe { large::big_dealloc_for::<P>(ptr, layout) }
}

pub(crate) unsafe fn big_realloc_for<P: AllocPolicy>(
    ptr: *mut u8,
    old_layout: Layout,
    new_layout: Layout,
    copy_len: usize,
) -> *mut u8 {
    unsafe { large::big_realloc_for::<P>(ptr, old_layout, new_layout, copy_len) }
}

#[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
pub(crate) unsafe fn try_big_realloc_in_place_for<P: AllocPolicy>(
    ptr: *mut u8,
    old_layout: Layout,
    new_layout: Layout,
) -> bool {
    unsafe { large::try_big_realloc_in_place_for::<P>(ptr, old_layout, new_layout) }
}

#[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
pub(crate) unsafe fn atfork_prepare() {}

#[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
pub(crate) unsafe fn atfork_parent() {}

#[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
pub(crate) unsafe fn atfork_child() {}

#[allow(dead_code)]
pub(crate) const fn uses_direct_vm() -> bool {
    true
}

#[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
pub(crate) unsafe fn vm_alloc_raw(bytes: usize) -> *mut u8 {
    let len = vm::align_up(bytes.max(1), vm::page_size());
    unsafe { vm::reserve_commit(len) }
}

#[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
pub(crate) unsafe fn vm_free_raw(ptr: *mut u8, bytes: usize) {
    let _ = bytes;
    if !ptr.is_null() {
        unsafe { vm::release(ptr) };
    }
}

#[inline]
pub(crate) fn purge_large_bins_for<P: AllocPolicy>() -> usize {
    large::purge_large_bins_for::<P>()
}

#[cfg(test)]
#[allow(dead_code)]
pub(crate) const fn canonical_large_size(size: usize) -> usize {
    large::canonical_large_size(size)
}

#[cfg(test)]
#[allow(dead_code)]
pub(crate) const fn bin_canonical_size(idx: usize) -> usize {
    large::bin_canonical_size(idx)
}

#[cfg(test)]
#[allow(dead_code)]
pub(crate) fn large_bucket_index(size: usize) -> Option<usize> {
    large::large_bucket_index(size)
}

#[cfg(test)]
#[allow(dead_code)]
pub(crate) const LARGE_BINS: usize = vm::LARGE_BINS;

#[cfg(test)]
pub(crate) fn check_pools() {
    small::check_small_pool();
    large::check_large_bins();
}

#[cfg(test)]
#[allow(dead_code)]
unsafe fn big_alloc(layout: Layout) -> *mut u8 {
    unsafe { big_alloc_for::<crate::Yimalloc>(layout) }
}

#[cfg(test)]
#[allow(dead_code)]
unsafe fn big_dealloc(ptr: *mut u8, layout: Layout) {
    unsafe { big_dealloc_for::<crate::Yimalloc>(ptr, layout) }
}

#[allow(dead_code)]
fn _keep_null() -> *mut u8 {
    null_mut()
}
