//! C-ABI entrypoints (`yi_c_*`) backed by `yimalloc`.
//!
//! Small allocations (`<= BIG_MAX`) keep zero per-object header overhead:
//! on Linux OS-VM builds, [`os::seg_bitmap_contains_small_page`] checks in O(1)
//! whether a freed pointer lies inside a `SmallSegmentPool` 2 MiB segment and
//! reads the owning page's immutable `PageHdr` (`class`, `stride`) directly.
//! Large allocations (or fallback builds where pages come from `System` or
//! experimental routes) track `(ptr, size, align)` in a 64-shard `AllocMap`
//! backed by `os::vm_alloc_raw` to avoid `libc` recursion under `LD_PRELOAD`.

use crate::{class, classical, os, route, Route, BIG_MAX};
use core::alloc::{GlobalAlloc, Layout};
use core::ptr::null_mut;
use std::sync::{Mutex, MutexGuard, PoisonError};

const MAP_SHARDS: usize = 64;

#[derive(Clone, Copy)]
struct MapEntry {
    key: usize, // 0 = empty, 1 = tombstone, else pointer addr
    size: usize,
    align: usize,
}

impl MapEntry {
    const EMPTY: Self = Self {
        key: 0,
        size: 0,
        align: 0,
    };
}

struct MapShard {
    entries: *mut MapEntry,
    cap: usize, // power of 2
    len: usize,
    tombs: usize,
}

unsafe impl Send for MapShard {}

#[repr(align(64))]
struct PaddedShard(Mutex<MapShard>);

#[allow(clippy::declare_interior_mutable_const)]
const SHARD_INIT: PaddedShard = PaddedShard(Mutex::new(MapShard {
    entries: null_mut(),
    cap: 0,
    len: 0,
    tombs: 0,
}));

static LARGE_MAP: [PaddedShard; MAP_SHARDS] = [SHARD_INIT; MAP_SHARDS];

#[inline]
fn hash_ptr(ptr: usize) -> usize {
    let mut x = ptr ^ (ptr >> 12);
    x = x.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    x ^ (x >> 32)
}

#[inline]
fn shard_of(ptr: usize) -> usize {
    (hash_ptr(ptr) >> 8) & (MAP_SHARDS - 1)
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

unsafe fn alloc_entries(cap: usize) -> *mut MapEntry {
    let bytes = cap * core::mem::size_of::<MapEntry>();
    let p = unsafe { os::vm_alloc_raw(bytes) } as *mut MapEntry;
    if !p.is_null() {
        for i in 0..cap {
            unsafe { p.add(i).write(MapEntry::EMPTY) };
        }
    }
    p
}

unsafe fn free_entries(ptr: *mut MapEntry, cap: usize) {
    if !ptr.is_null() && cap != 0 {
        unsafe { os::vm_free_raw(ptr as *mut u8, cap * core::mem::size_of::<MapEntry>()) };
    }
}

fn shard_rehash(shard: &mut MapShard, new_cap: usize) -> bool {
    let new_entries = unsafe { alloc_entries(new_cap) };
    if new_entries.is_null() {
        return false;
    }
    let mask = new_cap - 1;
    for i in 0..shard.cap {
        let e = unsafe { *shard.entries.add(i) };
        if e.key > 1 {
            let mut idx = hash_ptr(e.key) & mask;
            loop {
                let slot = unsafe { &mut *new_entries.add(idx) };
                if slot.key == 0 {
                    *slot = e;
                    break;
                }
                idx = (idx + 1) & mask;
            }
        }
    }
    unsafe { free_entries(shard.entries, shard.cap) };
    shard.entries = new_entries;
    shard.cap = new_cap;
    shard.tombs = 0;
    true
}

fn map_insert(ptr: usize, size: usize, align: usize) -> bool {
    let mut shard = lock(&LARGE_MAP[shard_of(ptr)].0);
    if shard.cap == 0 {
        if !shard_rehash(&mut shard, 64) {
            return false;
        }
    } else if (shard.len + shard.tombs + 1) * 10 >= shard.cap * 7 {
        let new_cap = if shard.len * 2 >= shard.cap {
            shard.cap * 2
        } else {
            shard.cap
        };
        if !shard_rehash(&mut shard, new_cap) {
            return false;
        }
    }
    let mask = shard.cap - 1;
    let mut idx = hash_ptr(ptr) & mask;
    let mut first_tomb = None;
    loop {
        let slot = unsafe { &mut *shard.entries.add(idx) };
        if slot.key == 0 {
            let target = if let Some(t) = first_tomb {
                shard.tombs -= 1;
                unsafe { &mut *shard.entries.add(t) }
            } else {
                slot
            };
            *target = MapEntry {
                key: ptr,
                size,
                align,
            };
            shard.len += 1;
            return true;
        }
        if slot.key == 1 && first_tomb.is_none() {
            first_tomb = Some(idx);
        } else if slot.key == ptr {
            slot.size = size;
            slot.align = align;
            return true;
        }
        idx = (idx + 1) & mask;
    }
}

fn map_remove(ptr: usize) -> Option<(usize, usize)> {
    let mut shard = lock(&LARGE_MAP[shard_of(ptr)].0);
    if shard.cap == 0 || shard.len == 0 {
        return None;
    }
    let mask = shard.cap - 1;
    let mut idx = hash_ptr(ptr) & mask;
    loop {
        let slot = unsafe { &mut *shard.entries.add(idx) };
        if slot.key == 0 {
            return None;
        }
        if slot.key == ptr {
            let out = (slot.size, slot.align);
            slot.key = 1; // tombstone
            shard.len -= 1;
            shard.tombs += 1;
            return Some(out);
        }
        idx = (idx + 1) & mask;
    }
}

fn map_get(ptr: usize) -> Option<(usize, usize)> {
    let shard = lock(&LARGE_MAP[shard_of(ptr)].0);
    if shard.cap == 0 || shard.len == 0 {
        return None;
    }
    let mask = shard.cap - 1;
    let mut idx = hash_ptr(ptr) & mask;
    loop {
        let slot = unsafe { &*shard.entries.add(idx) };
        if slot.key == 0 {
            return None;
        }
        if slot.key == ptr {
            return Some((slot.size, slot.align));
        }
        idx = (idx + 1) & mask;
    }
}

#[inline(always)]
fn fast_small_tracked() -> bool {
    os::uses_direct_vm() && !crate::has_experiment()
}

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
        return null_mut();
    };
    let p = unsafe { crate::raw_alloc(layout) };
    if p.is_null() {
        return null_mut();
    }
    let needs_map = !fast_small_tracked()
        || !matches!(route(norm, align), Route::Classical);
    if needs_map && !map_insert(p as usize, norm, align) {
        unsafe { crate::raw_dealloc(p, layout) };
        return null_mut();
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
    unsafe { yi_c_malloc_aligned(size, 16) }
}

/// C `calloc(nmemb, size)`.
///
/// # Safety
/// Equivalent to C `calloc`.
#[inline]
pub unsafe fn yi_c_calloc(nmemb: usize, size: usize) -> *mut u8 {
    let Some(total) = nmemb.checked_mul(size) else {
        return null_mut();
    };
    let norm = total.max(1);
    let Ok(layout) = Layout::from_size_align(norm, 16) else {
        return null_mut();
    };
    let p = unsafe { crate::Yimalloc.alloc_zeroed(layout) };
    if p.is_null() {
        return null_mut();
    }
    let needs_map = !fast_small_tracked()
        || class::class_for_layout(norm, 16, BIG_MAX).is_none();
    if needs_map && !map_insert(p as usize, norm, 16) {
        unsafe { crate::raw_dealloc(p, layout) };
        return null_mut();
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
    if fast_small_tracked() && os::seg_bitmap_contains_small_page(addr) {
        if let Some((size, _align, c)) = unsafe { classical::cabi_small_info(ptr) } {
            unsafe { classical::dealloc_small(ptr, size, c) };
            return;
        }
    }
    if let Some((size, align)) = map_remove(addr) {
        if let Ok(layout) = Layout::from_size_align(size, align) {
            unsafe { crate::raw_dealloc(ptr, layout) };
        }
    }
}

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
    if fast_small_tracked() && os::seg_bitmap_contains_small_page(addr) {
        if let Some((size, _, _)) = unsafe { classical::cabi_small_info(ptr) } {
            return size;
        }
    }
    if let Some((size, align)) = map_get(addr) {
        if let Some(c) = class::class_for_layout(size, align, BIG_MAX) {
            return class::class_size(c);
        }
        return size;
    }
    0
}

/// C `realloc(ptr, new_size)`.
///
/// # Safety
/// `ptr` must be null or a live pointer previously returned by this C ABI.
#[inline]
pub unsafe fn yi_c_realloc(ptr: *mut u8, new_size: usize) -> *mut u8 {
    if ptr.is_null() {
        return unsafe { yi_c_malloc(new_size) };
    }
    if new_size == 0 {
        unsafe { yi_c_free(ptr) };
        return null_mut();
    }
    let addr = ptr as usize;
    if fast_small_tracked() && os::seg_bitmap_contains_small_page(addr) {
        if let Some((old_stride, old_align, c)) = unsafe { classical::cabi_small_info(ptr) } {
            if let Some(nc) = class::class_for_layout(new_size, old_align, BIG_MAX) {
                if nc == c {
                    crate::stats::note_realloc(old_stride, new_size);
                    return ptr;
                }
            }
            let new_ptr = unsafe { yi_c_malloc_aligned(new_size, old_align) };
            if new_ptr.is_null() {
                return null_mut();
            }
            let copy = old_stride.min(new_size);
            unsafe {
                core::ptr::copy_nonoverlapping(ptr, new_ptr, copy);
                classical::dealloc_small(ptr, old_stride, c);
            }
            return new_ptr;
        }
    }
    let Some((old_size, old_align)) = map_remove(addr) else {
        return null_mut();
    };
    let Ok(old_layout) = Layout::from_size_align(old_size, old_align) else {
        return null_mut();
    };
    let new_ptr = unsafe { crate::Yimalloc.realloc(ptr, old_layout, new_size) };
    if new_ptr.is_null() {
        let _ = map_insert(addr, old_size, old_align);
        return null_mut();
    }
    let needs_map = !fast_small_tracked()
        || !matches!(route(new_size, old_align), Route::Classical);
    if needs_map && !map_insert(new_ptr as usize, new_size, old_align) {
        if let Ok(nl) = Layout::from_size_align(new_size, old_align) {
            unsafe { crate::raw_dealloc(new_ptr, nl) };
        }
        return null_mut();
    }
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
    if memptr.is_null()
        || !alignment.is_power_of_two()
        || alignment < core::mem::size_of::<usize>()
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
    unsafe { yi_c_malloc_aligned(size, 4096) }
}

/// C `pvalloc(size)`.
///
/// # Safety
/// Same preconditions as [`yi_c_malloc`].
#[inline]
pub unsafe fn yi_c_pvalloc(size: usize) -> *mut u8 {
    let rounded = (size.max(1).saturating_add(4095)) & !4095;
    unsafe { yi_c_malloc_aligned(rounded, 4096) }
}
