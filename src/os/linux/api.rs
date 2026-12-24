//! `api` submodule.
#[allow(unused_imports)]
use super::*;

#[inline]
pub(super) fn maybe_decay_huge_cache<P: AllocPolicy>() {
    #[cfg(not(feature = "hardening"))]
    huge_extents::maybe_decay::<P>();
}

pub(super) unsafe fn alloc_standalone(layout: Layout) -> *mut u8 {
    let p = unsafe { standalone_mmap(layout) };
    if !p.is_null() {
        return p;
    }
    if purge_cached_va_on_oom() {
        return unsafe { standalone_mmap(layout) };
    }
    null_mut()
}

pub(crate) unsafe fn big_alloc_for<P: AllocPolicy>(layout: Layout) -> *mut u8 {
    #[cfg(feature = "profile")]
    crate::profile::note_big_alloc();
    debug_assert!(
        !(uses_large_pool(layout) && layout.size() > 16384)
            || layout.size() == canonical_large_size(layout.size()),
        "non-canonical large layout"
    );
    if uses_large_pool(layout) {
        if let Some(bin_idx) = large_bucket_index(layout.size()) {
            let mut bin = lock(&LARGE_BINS_ARR[bin_idx].0);
            let head = bin.head;
            if head != 0 {
                let next = unsafe { *(head as *const usize) };
                bin.head = next;
                bin.count -= 1;
                LARGE_BIN_TOTAL_BYTES.fetch_sub(layout.size(), Ordering::Release);
                #[cfg(feature = "profile")]
                crate::profile::note_large_bin_hit();
                return head as *mut u8;
            }
            #[cfg(feature = "profile")]
            crate::profile::note_large_bin_miss();
        }
        let granules = align_up(layout.size(), OS_PAGE) / OS_PAGE;
        return large_pool_alloc(granules, false, 0);
    }
    maybe_decay_huge_cache::<P>();
    #[cfg(not(feature = "hardening"))]
    if huge_extents::uses_huge_cache(layout) {
        let mapped = align_up(layout.size().max(1), page_size());
        let hit = huge_extents::pop::<P>(mapped, layout.align(), false, 0);
        if !hit.is_null() {
            return hit;
        }
    }
    unsafe { alloc_standalone(layout) }
}

pub(crate) unsafe fn big_alloc_zeroed_for<P: AllocPolicy>(
    layout: Layout,
    zero_len: usize,
) -> *mut u8 {
    #[cfg(feature = "profile")]
    crate::profile::note_big_alloc_zeroed();
    debug_assert!(
        !(uses_large_pool(layout) && layout.size() > 16384)
            || layout.size() == canonical_large_size(layout.size()),
        "non-canonical large layout"
    );
    let zlen = zero_len.min(layout.size());
    if uses_large_pool(layout) {
        if let Some(bin_idx) = large_bucket_index(layout.size()) {
            let mut bin = lock(&LARGE_BINS_ARR[bin_idx].0);
            let head = bin.head;
            if head != 0 {
                let next = unsafe { *(head as *const usize) };
                bin.head = next;
                bin.count -= 1;
                LARGE_BIN_TOTAL_BYTES.fetch_sub(layout.size(), Ordering::Release);
                drop(bin);
                if zlen != 0 {
                    unsafe { core::ptr::write_bytes(head as *mut u8, 0, zlen) };
                }
                #[cfg(feature = "profile")]
                crate::profile::note_large_bin_hit();
                return head as *mut u8;
            }
            #[cfg(feature = "profile")]
            crate::profile::note_large_bin_miss();
        }
        let granules = align_up(layout.size(), OS_PAGE) / OS_PAGE;
        return large_pool_alloc(granules, true, zlen);
    }
    maybe_decay_huge_cache::<P>();
    #[cfg(not(feature = "hardening"))]
    if huge_extents::uses_huge_cache(layout) {
        let mapped = align_up(layout.size().max(1), page_size());
        let hit = huge_extents::pop::<P>(mapped, layout.align(), true, zlen);
        if !hit.is_null() {
            return hit;
        }
    }
    #[cfg(feature = "hardening")]
    {
        let p = unsafe { alloc_standalone(layout) };
        if !p.is_null() && zlen != 0 {
            unsafe { core::ptr::write_bytes(p, 0, zlen) };
        }
        p
    }
    #[cfg(not(feature = "hardening"))]
    unsafe {
        alloc_standalone(layout)
    }
}

pub(crate) unsafe fn big_dealloc_for<P: AllocPolicy>(ptr: *mut u8, layout: Layout) {
    if ptr.is_null() {
        return;
    }
    #[cfg(feature = "profile")]
    crate::profile::note_big_dealloc();
    debug_assert!(
        !(uses_large_pool(layout) && layout.size() > 16384)
            || layout.size() == canonical_large_size(layout.size()),
        "non-canonical large layout"
    );
    if uses_large_pool(layout) {
        if let Some(bin_idx) = large_bucket_index(layout.size()) {
            if LARGE_BIN_TOTAL_BYTES.load(Ordering::Relaxed) + layout.size()
                <= <P as AllocPolicy>::LARGE_BIN_MAX_BYTES
            {
                let mut bin = lock(&LARGE_BINS_ARR[bin_idx].0);
                if (bin.count + 1) * layout.size() <= <P as AllocPolicy>::LARGE_BIN_PER_BIN_BYTES
                    && try_reserve_bin_bytes::<P>(layout.size())
                {
                    let head = bin.head;
                    unsafe { *(ptr as *mut usize) = head };
                    bin.head = ptr as usize;
                    bin.count += 1;
                    return;
                }
            }
        }
        let granules = align_up(layout.size(), OS_PAGE) / OS_PAGE;
        large_pool_free_for::<P>(ptr, granules);
    } else {
        maybe_decay_huge_cache::<P>();
        #[cfg(not(feature = "hardening"))]
        if huge_extents::uses_huge_cache(layout) {
            let mapped = align_up(layout.size().max(1), page_size());
            huge_extents::push::<P>(ptr, mapped);
            return;
        }
        unsafe { standalone_munmap(ptr, layout) };
    }
}

pub(crate) unsafe fn big_realloc_for<P: AllocPolicy>(
    ptr: *mut u8,
    old_layout: Layout,
    new_layout: Layout,
    copy_len: usize,
) -> *mut u8 {
    let old_pool = uses_large_pool(old_layout);
    let new_pool = uses_large_pool(new_layout);
    if old_pool && new_pool {
        let old_g = align_up(old_layout.size(), OS_PAGE) / OS_PAGE;
        let new_g = align_up(new_layout.size(), OS_PAGE) / OS_PAGE;
        if large_pool_try_realloc_in_place_for::<P>(ptr, old_g, new_g) {
            return ptr;
        }
    } else if !old_pool
        && !new_pool
        && !cfg!(feature = "hardening")
        // mremap preserves kernel-page alignment, so any request whose
        // alignment is <= the runtime page size keeps its guarantee after
        // a move. Using the hardcoded 4 KiB granule would wrongly disable
        // the optimization on 16/64 KiB-page kernels.
        && old_layout.align() <= page_size()
        && new_layout.align() <= page_size()
    {
        let old_mapped = align_up(old_layout.size().max(1), page_size());
        let new_mapped = align_up(new_layout.size().max(1), page_size());
        if old_mapped == new_mapped {
            return ptr;
        }
        let p = unsafe { raw_mremap(ptr, old_mapped, new_mapped, true) };
        if !p.is_null() {
            return p;
        }
    }
    let new_ptr = unsafe { big_alloc_for::<P>(new_layout) };
    if new_ptr.is_null() {
        return null_mut();
    }
    unsafe { core::ptr::copy_nonoverlapping(ptr, new_ptr, copy_len) };
    unsafe { big_dealloc_for::<P>(ptr, old_layout) };
    new_ptr
}

/// Resize `ptr` strictly at the same address (never moving `ptr`).
#[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
pub(crate) unsafe fn try_big_realloc_in_place_for<P: AllocPolicy>(
    ptr: *mut u8,
    old_layout: Layout,
    new_layout: Layout,
) -> bool {
    let old_pool = uses_large_pool(old_layout);
    let new_pool = uses_large_pool(new_layout);
    if old_pool && new_pool {
        let old_g = align_up(old_layout.size(), OS_PAGE) / OS_PAGE;
        let new_g = align_up(new_layout.size(), OS_PAGE) / OS_PAGE;
        return large_pool_try_realloc_in_place_for::<P>(ptr, old_g, new_g);
    }
    if !old_pool
        && !new_pool
        && !cfg!(feature = "hardening")
        && old_layout.align() <= page_size()
        && new_layout.align() <= page_size()
    {
        let old_mapped = align_up(old_layout.size().max(1), page_size());
        let new_mapped = align_up(new_layout.size().max(1), page_size());
        if old_mapped == new_mapped {
            return true;
        }
        let p = unsafe { raw_mremap(ptr, old_mapped, new_mapped, false) };
        return p == ptr;
    }
    false
}

#[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
pub(crate) unsafe fn atfork_prepare() {
    unsafe {
        SMALL_POOL.lock_raw();
        for b in &LARGE_BINS_ARR {
            b.0.lock_raw();
        }
        LARGE_POOL.lock_raw();
        #[cfg(not(feature = "hardening"))]
        HUGE_CACHE.lock_raw();
        #[cfg(feature = "hardening")]
        guarded_large_cache::CACHE.lock_raw();
        #[cfg(feature = "c-abi")]
        SEG_BITMAP_INIT_LOCK.lock_raw();
    }
}

#[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
pub(crate) unsafe fn atfork_parent() {
    unsafe {
        #[cfg(feature = "c-abi")]
        SEG_BITMAP_INIT_LOCK.unlock_raw();
        #[cfg(feature = "hardening")]
        guarded_large_cache::CACHE.unlock_raw();
        #[cfg(not(feature = "hardening"))]
        HUGE_CACHE.unlock_raw();
        LARGE_POOL.unlock_raw();
        for b in LARGE_BINS_ARR.iter().rev() {
            b.0.unlock_raw();
        }
        SMALL_POOL.unlock_raw();
    }
}

#[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
pub(crate) unsafe fn atfork_child() {
    unsafe {
        #[cfg(feature = "c-abi")]
        SEG_BITMAP_INIT_LOCK.unlock_fork_child();
        #[cfg(feature = "hardening")]
        guarded_large_cache::CACHE.unlock_fork_child();
        #[cfg(not(feature = "hardening"))]
        HUGE_CACHE.unlock_fork_child();
        LARGE_POOL.unlock_fork_child();
        for b in LARGE_BINS_ARR.iter().rev() {
            b.0.unlock_fork_child();
        }
        SMALL_POOL.unlock_fork_child();
    }
}
