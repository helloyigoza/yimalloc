//! `map` submodule.
#[allow(unused_imports)]
use super::*;

pub(super) const MAP_SHARDS: usize = 64;

#[derive(Clone, Copy)]
pub(super) struct MapEntry {
    pub(super) key: usize, // 0 = empty, 1 = tombstone, else pointer addr
    pub(super) size: usize,
    pub(super) align: usize,
}

impl MapEntry {
    pub(super) const EMPTY: Self = Self {
        key: 0,
        size: 0,
        align: 0,
    };
}

pub(super) struct MapShard {
    pub(super) entries: *mut MapEntry,
    pub(super) cap: usize, // power of 2
    pub(super) len: usize,
    pub(super) tombs: usize,
}

unsafe impl Send for MapShard {}

#[repr(align(64))]
pub(super) struct PaddedShard(pub(super) ForkMutex<MapShard>);

#[allow(clippy::declare_interior_mutable_const)]
pub(super) const SHARD_INIT: PaddedShard = PaddedShard(ForkMutex::new(MapShard {
    entries: null_mut(),
    cap: 0,
    len: 0,
    tombs: 0,
}));

pub(super) static LARGE_MAP: [PaddedShard; MAP_SHARDS] = [SHARD_INIT; MAP_SHARDS];

// NOTE: the `>> 12` below is a pointer-mix constant (mixing away the
// page-aligned low bits of heap addresses), *not* a hardcoded page size.
#[inline]
pub(super) fn hash_ptr(ptr: usize) -> usize {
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
pub(super) fn shard_of(ptr: usize) -> usize {
    (hash_ptr(ptr) >> 8) & (MAP_SHARDS - 1)
}

pub(super) fn lock<T>(m: &ForkMutex<T>) -> ForkMutexGuard<'_, T> {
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

pub(super) unsafe fn alloc_entries(cap: usize) -> *mut MapEntry {
    let bytes = cap * core::mem::size_of::<MapEntry>();
    let p = unsafe { os::vm_alloc_raw(bytes) } as *mut MapEntry;
    if !p.is_null() {
        for i in 0..cap {
            unsafe { p.add(i).write(MapEntry::EMPTY) };
        }
    }
    p
}

pub(super) unsafe fn free_entries(ptr: *mut MapEntry, cap: usize) {
    if !ptr.is_null() && cap != 0 {
        unsafe { os::vm_free_raw(ptr as *mut u8, cap * core::mem::size_of::<MapEntry>()) };
    }
}

pub(super) fn shard_rehash(shard: &mut MapShard, new_cap: usize) -> bool {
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

pub(super) fn map_insert(ptr: usize, size: usize, align: usize) -> bool {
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

pub(super) fn map_remove(ptr: usize) -> Option<(usize, usize)> {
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

pub(super) fn map_get(ptr: usize) -> Option<(usize, usize)> {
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

pub(super) fn map_update(ptr: usize, size: usize, align: usize) -> bool {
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
pub(super) fn fast_small_tracked() -> bool {
    os::uses_direct_vm() && !crate::has_experiment()
}
