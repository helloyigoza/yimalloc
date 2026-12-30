//! `huge` submodule.
#[allow(unused_imports)]
use super::*;

pub(super) fn pop_huge(mapped: usize) -> *mut u8 {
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

pub(super) fn push_huge<P: AllocPolicy>(ptr: *mut u8, mapped: usize) -> bool {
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

pub(in super::super) fn maybe_decay_huge_cache<P: AllocPolicy>() {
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

pub(in super::super) fn purge_huge_cache() -> usize {
    let mut victims = [Mapping::EMPTY; HUGE_CACHE_SLOTS];
    let mut bytes = 0usize;
    let n;
    {
        let mut cache = HUGE_CACHE.lock();
        for (victim, slot) in victims.iter_mut().zip(cache.slots.iter()).take(cache.len) {
            *victim = slot.mapping;
            bytes += slot.mapped;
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

pub(in super::super) fn purge_large_bins_for<P: AllocPolicy>() -> usize {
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

pub(in super::super) unsafe fn big_alloc_for<P: AllocPolicy>(layout: Layout) -> *mut u8 {
    #[cfg(feature = "profile")]
    crate::profile::note_big_alloc();
    if uses_large_pool(layout) {
        if let Some(bin_idx) = large_bucket_index(layout.size()) {
            let hit = pop_bin(bin_idx);
            if !hit.is_null() {
                #[cfg(feature = "profile")]
                crate::profile::note_large_bin_hit();
                return hit;
            }
            #[cfg(feature = "profile")]
            crate::profile::note_large_bin_miss();
            // Always back pooled allocations at the bin's canonical size so a
            // smaller block can never be popped for a larger request in the same bin.
            let canonical_size = bin_canonical_size(bin_idx);
            let Ok(mapped_layout) = Layout::from_size_align(canonical_size, layout.align()) else {
                return null_mut();
            };
            let p = unsafe { map_standalone(mapped_layout) };
            if !p.is_null() {
                return p;
            }
            if purge_cached_va_on_oom() {
                return unsafe { map_standalone(mapped_layout) };
            }
            return null_mut();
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

pub(in super::super) unsafe fn big_alloc_zeroed_for<P: AllocPolicy>(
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

pub(in super::super) unsafe fn big_dealloc_for<P: AllocPolicy>(ptr: *mut u8, layout: Layout) {
    if ptr.is_null() {
        return;
    }
    #[cfg(feature = "profile")]
    crate::profile::note_big_dealloc();
    if uses_large_pool(layout) {
        if let Some(bin_idx) = large_bucket_index(layout.size()) {
            if try_push_bin::<P>(ptr, bin_idx) {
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

pub(in super::super) unsafe fn big_realloc_for<P: AllocPolicy>(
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

pub(in super::super) unsafe fn try_big_realloc_in_place_for<P: AllocPolicy>(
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

pub(in super::super) fn purge_cached_va_on_oom() -> bool {
    let bins = purge_large_bins_for::<crate::Yimalloc>();
    let huge = purge_huge_cache();
    let small =
        super::super::small::purge_warm_small() + super::super::small::purge_empty_small_segments();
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
pub(in super::super) fn check_large_bins() {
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
