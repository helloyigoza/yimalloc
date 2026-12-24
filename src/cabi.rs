//! C-ABI entrypoints (`yi_c_*`) backed by `yimalloc`.
//!
//! Small allocations (`<= BIG_MAX`) keep zero per-object header overhead:
//! on Linux OS-VM builds, `os::seg_bitmap_contains_small_page` checks in O(1)
//! whether a freed pointer lies inside a `SmallSegmentPool` 2 MiB segment and
//! reads the owning page's immutable `PageHdr` (`class`, `stride`) directly.
//! Large allocations (or fallback builds where pages come from `System` or
//! experimental routes) track `(ptr, size, align)` in a 64-shard `AllocMap`
//! backed by `os::vm_alloc_raw` to avoid `libc` recursion under `LD_PRELOAD`.

use crate::{
    class, classical, os, route,
    sync::{ForkMutex, ForkMutexGuard},
    Route, BIG_MAX,
};
use core::alloc::{GlobalAlloc, Layout};
use core::ptr::null_mut;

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
struct PaddedShard(ForkMutex<MapShard>);

#[allow(clippy::declare_interior_mutable_const)]
const SHARD_INIT: PaddedShard = PaddedShard(ForkMutex::new(MapShard {
    entries: null_mut(),
    cap: 0,
    len: 0,
    tombs: 0,
}));

static LARGE_MAP: [PaddedShard; MAP_SHARDS] = [SHARD_INIT; MAP_SHARDS];

// NOTE: the `>> 12` below is a pointer-mix constant (mixing away the
// page-aligned low bits of heap addresses), *not* a hardcoded page size.
#[inline]
fn hash_ptr(ptr: usize) -> usize {
    #[cfg(target_pointer_width = "64")]
    {
        let mut x = ptr ^ (ptr >> 12);
        x = x.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        x ^ (x >> 32)
    }
    #[cfg(not(target_pointer_width = "64"))]
    {
        let mut x = ptr ^ (ptr >> 12);
        x = x.wrapping_mul(0x9E37_79B9);
        x ^ (x >> 16)
    }
}

#[inline]
fn shard_of(ptr: usize) -> usize {
    (hash_ptr(ptr) >> 8) & (MAP_SHARDS - 1)
}

fn lock<T>(m: &ForkMutex<T>) -> ForkMutexGuard<'_, T> {
    m.lock()
}

/// Lock all internal allocator locks in strict global order before `fork()`.
///
/// # Safety
/// Called exclusively from the process `pthread_atfork` prepare handler.
#[doc(hidden)]
pub unsafe fn atfork_prepare() {
    for shard in &LARGE_MAP {
        unsafe { shard.0.lock_raw() };
    }
    unsafe { classical::atfork_prepare() };
    unsafe { os::atfork_prepare() };
}

/// Release all internal allocator locks in the parent process after `fork()`.
///
/// # Safety
/// Paired with [`atfork_prepare`].
#[doc(hidden)]
pub unsafe fn atfork_parent() {
    unsafe { os::atfork_parent() };
    unsafe { classical::atfork_parent() };
    for shard in LARGE_MAP.iter().rev() {
        unsafe { shard.0.unlock_raw() };
    }
}

/// Reset all internal allocator locks in the child process after `fork()`.
///
/// # Safety
/// Called exclusively from the single-threaded child after `fork()`.
#[doc(hidden)]
pub unsafe fn atfork_child() {
    unsafe { os::atfork_child() };
    unsafe { classical::atfork_child() };
    for shard in LARGE_MAP.iter().rev() {
        unsafe { shard.0.unlock_fork_child() };
    }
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
    // Taking a `LARGE_MAP` shard lock requires the pthread_atfork handlers to
    // exist (static `.a` links can drop the constructor object).
    crate::fork_support::maybe_install();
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
    crate::fork_support::maybe_install();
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
            if shard.cap >= 256 && shard.len * 8 < shard.cap {
                if shard.len == 0 {
                    unsafe { free_entries(shard.entries, shard.cap) };
                    shard.entries = null_mut();
                    shard.cap = 0;
                    shard.tombs = 0;
                } else {
                    let target = (shard.len * 4).next_power_of_two().max(64);
                    if target < shard.cap {
                        let _ = shard_rehash(&mut shard, target);
                    }
                }
            }
            return Some(out);
        }
        idx = (idx + 1) & mask;
    }
}

fn map_get(ptr: usize) -> Option<(usize, usize)> {
    crate::fork_support::maybe_install();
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

fn map_update(ptr: usize, size: usize, align: usize) -> bool {
    crate::fork_support::maybe_install();
    let shard = lock(&LARGE_MAP[shard_of(ptr)].0);
    if shard.cap == 0 || shard.len == 0 {
        return false;
    }
    let mask = shard.cap - 1;
    let mut idx = hash_ptr(ptr) & mask;
    loop {
        let slot = unsafe { &mut *shard.entries.add(idx) };
        if slot.key == 0 {
            return false;
        }
        if slot.key == ptr {
            slot.size = size;
            slot.align = align;
            return true;
        }
        idx = (idx + 1) & mask;
    }
}

pub(crate) fn purge_shards() -> usize {
    let mut freed = 0usize;
    for slot in &LARGE_MAP {
        let mut shard = lock(&slot.0);
        if shard.cap == 0 {
            continue;
        }
        if shard.len == 0 {
            let old_bytes = shard.cap * core::mem::size_of::<MapEntry>();
            unsafe { free_entries(shard.entries, shard.cap) };
            shard.entries = null_mut();
            shard.cap = 0;
            shard.tombs = 0;
            freed += old_bytes;
        } else if shard.cap >= 256 && shard.len * 8 < shard.cap {
            let old_cap = shard.cap;
            let target = (shard.len * 4).next_power_of_two().max(64);
            if target < old_cap && shard_rehash(&mut shard, target) {
                freed += (old_cap - target) * core::mem::size_of::<MapEntry>();
            }
        }
    }
    freed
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_map_shards_shrink_on_remove_and_purge() {
        let keys: Vec<usize> = (1usize..)
            .map(|i| i << 4)
            .filter(|&k| shard_of(k) == 0)
            .take(512)
            .collect();
        for &k in &keys {
            assert!(map_insert(k, 4096, 16));
        }
        let peak_cap = {
            let shard = lock(&LARGE_MAP[0].0);
            shard.cap
        };
        assert!(peak_cap >= 512, "expected shard growth, got {peak_cap}");
        for &k in &keys[..500] {
            assert_eq!(map_remove(k), Some((4096, 16)));
        }
        let shrunk_cap = {
            let shard = lock(&LARGE_MAP[0].0);
            shard.cap
        };
        assert!(
            shrunk_cap < peak_cap,
            "expected shard shrink below {peak_cap}, got {shrunk_cap}"
        );
        for &k in &keys[500..] {
            assert_eq!(map_remove(k), Some((4096, 16)));
        }
        let _ = purge_shards();
        let final_cap = {
            let shard = lock(&LARGE_MAP[0].0);
            shard.cap
        };
        assert_eq!(final_cap, 0, "empty shard should be freed after purge");
    }

    #[test]
    fn shard_rehash_oom_leaves_shard_intact() {
        let k = (1usize..)
            .map(|i| i << 4)
            .find(|&k| shard_of(k) == 1)
            .unwrap();
        assert!(map_insert(k, 8192, 64));
        {
            let mut shard = lock(&LARGE_MAP[1].0);
            let old_cap = shard.cap;
            let old_entries = shard.entries;
            // Overflow / absurd rehash size must return false without clobbering shard.
            assert!(!shard_rehash(&mut shard, 1usize << 58));
            assert_eq!(shard.cap, old_cap);
            assert_eq!(shard.entries, old_entries);
        }
        assert_eq!(map_remove(k), Some((8192, 64)));
        let _ = purge_shards();
    }
}
