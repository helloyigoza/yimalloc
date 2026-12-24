//! Large bins, huge cache, and standalone Windows mappings.

use super::table::Table;
use super::vm::{
    self, align_up, Mapping, HUGE_CACHE_MAX_SIZE, HUGE_CACHE_SLOTS, LARGE_BINS, LARGE_POOL_MAX,
    OS_PAGE,
};
use crate::profiles::AllocPolicy;
use crate::sync::ForkMutex;
use core::alloc::Layout;
use core::ptr::null_mut;
use core::sync::atomic::{AtomicUsize, Ordering};

#[derive(Clone, Copy)]
struct Standalone {
    user: usize,
    mapping: Mapping,
}

struct StandaloneTable {
    entries: Table<Standalone>,
}

static STANDALONE: ForkMutex<StandaloneTable> = ForkMutex::new(StandaloneTable {
    entries: Table::new(),
});

#[derive(Clone, Copy)]
struct Bin {
    head: usize,
    count: usize,
}

struct BinSlot(ForkMutex<Bin>);

#[allow(clippy::declare_interior_mutable_const)]
const BIN_INIT: BinSlot = BinSlot(ForkMutex::new(Bin { head: 0, count: 0 }));
static LARGE_BINS_ARR: [BinSlot; LARGE_BINS] = [BIN_INIT; LARGE_BINS];
static LARGE_BIN_TOTAL_BYTES: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone, Copy)]
struct HugeSlot {
    user: usize,
    mapping: Mapping,
    mapped: usize,
    stamp_ms: u64,
}

struct HugeCache {
    slots: [HugeSlot; HUGE_CACHE_SLOTS],
    len: usize,
    total_bytes: usize,
}

static HUGE_CACHE: ForkMutex<HugeCache> = ForkMutex::new(HugeCache {
    slots: [HugeSlot {
        user: 0,
        mapping: Mapping::EMPTY,
        mapped: 0,
        stamp_ms: 0,
    }; HUGE_CACHE_SLOTS],
    len: 0,
    total_bytes: 0,
});

#[cfg_attr(not(test), allow(dead_code))]
pub(super) const fn canonical_large_size(size: usize) -> usize {
    if size > 16384 && size <= 1024 * 1024 {
        let bits = usize::BITS - 1 - (size - 1).leading_zeros();
        let step = 1usize << (bits - 1);
        (size + step - 1) & !(step - 1)
    } else {
        size
    }
}

pub(super) const fn bin_canonical_size(idx: usize) -> usize {
    let b = 14 + idx / 2;
    let half = 1usize << (b - 1);
    if idx % 2 == 0 {
        3 * half
    } else {
        4 * half
    }
}

pub(super) fn large_bucket_index(size: usize) -> Option<usize> {
    if size <= 16384 || size > LARGE_POOL_MAX {
        return None;
    }
    let bits = (usize::BITS - 1 - (size - 1).leading_zeros()) as usize;
    let half = 1usize << (bits - 1);
    let sub = usize::from(size > (half * 3));
    let idx = (bits - 14) * 2 + sub;
    if idx < LARGE_BINS {
        Some(idx)
    } else {
        None
    }
}

fn uses_large_pool(layout: Layout) -> bool {
    !cfg!(feature = "hardening") && layout.size() <= LARGE_POOL_MAX && layout.align() <= OS_PAGE
}

fn uses_huge_cache(layout: Layout) -> bool {
    !cfg!(feature = "hardening")
        && layout.size() > LARGE_POOL_MAX
        && layout.size() <= HUGE_CACHE_MAX_SIZE
        && layout.align() <= vm::page_size()
}

fn remember_standalone(user: *mut u8, mapping: Mapping) -> bool {
    let mut table = STANDALONE.lock();
    table.entries.push(Standalone {
        user: user as usize,
        mapping,
    })
}

fn take_standalone(user: *mut u8) -> Option<Mapping> {
    let mut table = STANDALONE.lock();
    for i in 0..table.entries.len() {
        if table.entries.get(i).user == user as usize {
            return table.entries.swap_remove(i).map(|e| e.mapping);
        }
    }
    None
}

fn try_shrink_standalone(ptr: *mut u8, old_layout: Layout, new_layout: Layout) -> bool {
    if cfg!(feature = "hardening") {
        return false;
    }
    if old_layout.align() != new_layout.align() {
        return false;
    }
    let page = vm::page_size();
    let old_mapped = align_up(old_layout.size().max(1), page);
    let new_mapped = align_up(new_layout.size().max(1), page);
    if new_mapped > old_mapped {
        return false;
    }
    if new_mapped == old_mapped {
        return true;
    }
    let mut table = STANDALONE.lock();
    for i in 0..table.entries.len() {
        if table.entries.get(i).user == ptr as usize {
            let mapping = table.entries.get(i).mapping;
            if new_mapped > mapping.user_len {
                return false;
            }
            let tail = (ptr as usize + new_mapped) as *mut u8;
            let tail_len = old_mapped - new_mapped;
            if tail_len != 0 && !unsafe { vm::decommit(tail, tail_len) } {
                return false;
            }
            table.entries.get_mut(i).mapping.user_len = new_mapped;
            return true;
        }
    }
    false
}

unsafe fn map_standalone(layout: Layout) -> *mut u8 {
    let page = vm::page_size();
    let req = align_up(layout.size().max(1), page);
    let align = layout.align().max(page);
    #[cfg(feature = "hardening")]
    {
        let total = match req.checked_add(align).and_then(|v| v.checked_add(page * 2)) {
            Some(t) => t,
            None => return null_mut(),
        };
        let mapping = unsafe { vm::map_aligned(total, page) };
        if mapping.is_null() {
            return null_mut();
        }
        let addr = mapping.user as usize;
        let user = align_up(addr + page, align);
        let guard_pre = user - page;
        let guard_post = user + req;
        if guard_post + page > addr + mapping.user_len {
            unsafe { mapping.release() };
            return null_mut();
        }
        if !unsafe { vm::protect_none(guard_pre as *mut u8, page) }
            || !unsafe { vm::protect_none(guard_post as *mut u8, page) }
        {
            unsafe { mapping.release() };
            return null_mut();
        }
        if !remember_standalone(user as *mut u8, mapping) {
            unsafe { mapping.release() };
            return null_mut();
        }
        user as *mut u8
    }
    #[cfg(not(feature = "hardening"))]
    {
        let mapping = unsafe { vm::map_aligned(req, align) };
        if mapping.is_null() {
            return null_mut();
        }
        if !remember_standalone(mapping.user, mapping) {
            unsafe { mapping.release() };
            return null_mut();
        }
        mapping.user
    }
}

unsafe fn unmap_standalone(ptr: *mut u8) {
    if let Some(mapping) = take_standalone(ptr) {
        unsafe { mapping.release() };
    }
}

fn pop_bin(bin_idx: usize, size: usize) -> *mut u8 {
    let mut bin = LARGE_BINS_ARR[bin_idx].0.lock();
    let head = bin.head;
    if head == 0 {
        return null_mut();
    }
    let next = unsafe { *(head as *const usize) };
    bin.head = next;
    bin.count -= 1;
    LARGE_BIN_TOTAL_BYTES.fetch_sub(size, Ordering::Release);
    head as *mut u8
}

fn try_push_bin<P: AllocPolicy>(ptr: *mut u8, size: usize, bin_idx: usize) -> bool {
    if LARGE_BIN_TOTAL_BYTES.load(Ordering::Relaxed) + size
        > <P as AllocPolicy>::LARGE_BIN_MAX_BYTES
    {
        return false;
    }
    let mut bin = LARGE_BINS_ARR[bin_idx].0.lock();
    if (bin.count + 1) * size > <P as AllocPolicy>::LARGE_BIN_PER_BIN_BYTES {
        return false;
    }
    unsafe { *(ptr as *mut usize) = bin.head };
    bin.head = ptr as usize;
    bin.count += 1;
    LARGE_BIN_TOTAL_BYTES.fetch_add(size, Ordering::Release);
    true
}

fn pop_huge(mapped: usize) -> *mut u8 {
    let mut cache = HUGE_CACHE.lock();
    for i in 0..cache.len {
        if cache.slots[i].mapped == mapped {
            let slot = cache.slots[i];
            cache.len -= 1;
            cache.slots[i] = cache.slots[cache.len];
            cache.total_bytes = cache.total_bytes.saturating_sub(slot.mapped);
            if !remember_standalone(slot.user as *mut u8, slot.mapping) {
                unsafe { slot.mapping.release() };
                return null_mut();
            }
            return slot.user as *mut u8;
        }
    }
    null_mut()
}

fn push_huge<P: AllocPolicy>(ptr: *mut u8, mapped: usize) -> bool {
    let Some(mapping) = take_standalone(ptr) else {
        return false;
    };
    let mut cache = HUGE_CACHE.lock();
    if cache.len >= HUGE_CACHE_SLOTS
        || cache.total_bytes + mapped > <P as AllocPolicy>::HUGE_CACHE_MAX_BYTES
    {
        drop(cache);
        unsafe { mapping.release() };
        return true;
    }
    let i = cache.len;
    cache.slots[i] = HugeSlot {
        user: ptr as usize,
        mapping,
        mapped,
        stamp_ms: vm::monotonic_millis(),
    };
    cache.len += 1;
    cache.total_bytes += mapped;
    true
}

pub(super) fn maybe_decay_huge_cache<P: AllocPolicy>() {
    #[cfg(feature = "hardening")]
    {
        let _ = core::marker::PhantomData::<P>;
        return;
    }
    #[cfg(not(feature = "hardening"))]
    {
        let now = vm::monotonic_millis();
        let decay = <P as AllocPolicy>::HUGE_DECAY_NS / 1_000_000;
        let mut victims = [Mapping::EMPTY; HUGE_CACHE_SLOTS];
        let mut n = 0usize;
        {
            let mut cache = HUGE_CACHE.lock();
            let mut i = 0usize;
            while i < cache.len {
                if now.saturating_sub(cache.slots[i].stamp_ms) >= decay.max(1) {
                    victims[n] = cache.slots[i].mapping;
                    n += 1;
                    cache.total_bytes = cache.total_bytes.saturating_sub(cache.slots[i].mapped);
                    cache.len -= 1;
                    cache.slots[i] = cache.slots[cache.len];
                } else {
                    i += 1;
                }
            }
        }
        for mapping in victims.iter().take(n) {
            unsafe { mapping.release() };
        }
    }
}

pub(super) fn purge_huge_cache() -> usize {
    let mut victims = [Mapping::EMPTY; HUGE_CACHE_SLOTS];
    let mut bytes = 0usize;
    let n;
    {
        let mut cache = HUGE_CACHE.lock();
        for i in 0..cache.len {
            victims[i] = cache.slots[i].mapping;
            bytes += cache.slots[i].mapped;
        }
        n = cache.len;
        cache.len = 0;
        cache.total_bytes = 0;
    }
    for mapping in victims.iter().take(n) {
        unsafe { mapping.release() };
    }
    bytes
}

pub(super) fn purge_large_bins_for<P: AllocPolicy>() -> usize {
    #[cfg(feature = "profile")]
    crate::profile::note_purge_large_bin_call();
    let _ = core::marker::PhantomData::<P>;
    let mut freed = 0usize;
    for (idx, slot) in LARGE_BINS_ARR.iter().enumerate() {
        let size = bin_canonical_size(idx);
        loop {
            let ptr = {
                let mut bin = slot.0.lock();
                let head = bin.head;
                if head == 0 {
                    break;
                }
                let next = unsafe { *(head as *const usize) };
                bin.head = next;
                bin.count -= 1;
                LARGE_BIN_TOTAL_BYTES.fetch_sub(size, Ordering::Release);
                head as *mut u8
            };
            unsafe { unmap_standalone(ptr) };
            freed += size;
        }
    }
    freed
}

pub(super) unsafe fn big_alloc_for<P: AllocPolicy>(layout: Layout) -> *mut u8 {
    #[cfg(feature = "profile")]
    crate::profile::note_big_alloc();
    if uses_large_pool(layout) {
        if let Some(bin_idx) = large_bucket_index(layout.size()) {
            let hit = pop_bin(bin_idx, layout.size());
            if !hit.is_null() {
                #[cfg(feature = "profile")]
                crate::profile::note_large_bin_hit();
                return hit;
            }
            #[cfg(feature = "profile")]
            crate::profile::note_large_bin_miss();
        }
        let p = unsafe { map_standalone(layout) };
        if !p.is_null() {
            return p;
        }
        if purge_cached_va_on_oom() {
            return unsafe { map_standalone(layout) };
        }
        return null_mut();
    }
    maybe_decay_huge_cache::<P>();
    if uses_huge_cache(layout) {
        let mapped = align_up(layout.size().max(1), vm::page_size());
        let hit = pop_huge(mapped);
        if !hit.is_null() {
            return hit;
        }
    }
    let p = unsafe { map_standalone(layout) };
    if !p.is_null() {
        return p;
    }
    if purge_cached_va_on_oom() {
        return unsafe { map_standalone(layout) };
    }
    null_mut()
}

pub(super) unsafe fn big_alloc_zeroed_for<P: AllocPolicy>(
    layout: Layout,
    zero_len: usize,
) -> *mut u8 {
    #[cfg(feature = "profile")]
    crate::profile::note_big_alloc_zeroed();
    let p = unsafe { big_alloc_for::<P>(layout) };
    if !p.is_null() {
        let zlen = zero_len.min(layout.size());
        if zlen != 0 {
            unsafe { core::ptr::write_bytes(p, 0, zlen) };
        }
    }
    p
}

pub(super) unsafe fn big_dealloc_for<P: AllocPolicy>(ptr: *mut u8, layout: Layout) {
    if ptr.is_null() {
        return;
    }
    #[cfg(feature = "profile")]
    crate::profile::note_big_dealloc();
    if uses_large_pool(layout) {
        if let Some(bin_idx) = large_bucket_index(layout.size()) {
            if try_push_bin::<P>(ptr, layout.size(), bin_idx) {
                return;
            }
        }
        unsafe { unmap_standalone(ptr) };
        return;
    }
    maybe_decay_huge_cache::<P>();
    if uses_huge_cache(layout) {
        let mapped = align_up(layout.size().max(1), vm::page_size());
        if push_huge::<P>(ptr, mapped) {
            return;
        }
    }
    unsafe { unmap_standalone(ptr) };
}

pub(super) unsafe fn big_realloc_for<P: AllocPolicy>(
    ptr: *mut u8,
    old_layout: Layout,
    new_layout: Layout,
    copy_len: usize,
) -> *mut u8 {
    if old_layout.size() == new_layout.size() && old_layout.align() == new_layout.align() {
        return ptr;
    }
    if try_shrink_standalone(ptr, old_layout, new_layout) {
        return ptr;
    }
    let new_ptr = unsafe { big_alloc_for::<P>(new_layout) };
    if new_ptr.is_null() {
        return null_mut();
    }
    unsafe { core::ptr::copy_nonoverlapping(ptr, new_ptr, copy_len) };
    unsafe { big_dealloc_for::<P>(ptr, old_layout) };
    new_ptr
}

pub(super) unsafe fn try_big_realloc_in_place_for<P: AllocPolicy>(
    ptr: *mut u8,
    old_layout: Layout,
    new_layout: Layout,
) -> bool {
    let _ = core::marker::PhantomData::<P>;
    if old_layout.size() == new_layout.size() && old_layout.align() == new_layout.align() {
        return true;
    }
    try_shrink_standalone(ptr, old_layout, new_layout)
}

pub(super) fn purge_cached_va_on_oom() -> bool {
    let bins = purge_large_bins_for::<crate::Yimalloc>();
    let huge = purge_huge_cache();
    let small = super::small::purge_warm_small() + super::small::purge_empty_small_segments();
    bins + huge + small > 0
}

#[allow(dead_code)]
pub(super) fn unlock_raw() {
    unsafe {
        STANDALONE.unlock_raw();
        HUGE_CACHE.unlock_raw();
        for slot in LARGE_BINS_ARR.iter().rev() {
            slot.0.unlock_raw();
        }
    }
}

#[allow(dead_code)]
pub(super) fn unlock_fork_child() {
    unsafe {
        STANDALONE.unlock_fork_child();
        HUGE_CACHE.unlock_fork_child();
        for slot in LARGE_BINS_ARR.iter().rev() {
            slot.0.unlock_fork_child();
        }
    }
}

#[cfg(test)]
pub(super) fn check_large_bins() {
    for (idx, slot) in LARGE_BINS_ARR.iter().enumerate() {
        let bin = slot.0.lock();
        let mut n = 0usize;
        let mut node = bin.head;
        while node != 0 {
            n += 1;
            assert!(n <= bin.count + 1, "large bin {idx} cycle or count drift");
            node = unsafe { *(node as *const usize) };
        }
        assert_eq!(n, bin.count, "large bin {idx} count mismatch");
    }
}
