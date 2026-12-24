//! `large_realloc` submodule.
#[allow(unused_imports)]
use super::*;

pub(super) fn large_pool_try_realloc_in_place_for<P: AllocPolicy>(
    ptr: *mut u8,
    old_g: usize,
    new_g: usize,
) -> bool {
    let addr = ptr as usize;
    let seg_base = addr & !(SEG_SIZE - 1);
    let start = (addr - seg_base) / OS_PAGE;
    let mut pool = lock(&LARGE_POOL);
    let Some(i) = find_large_seg(&pool, seg_base) else {
        return false;
    };
    if new_g <= old_g {
        let tail_start = start + new_g;
        let tail_len = old_g - new_g;
        if tail_len != 0 {
            if pool.warm_dirty + tail_len <= <P as AllocPolicy>::MAX_WARM_LARGE_GRANULES {
                let fc = {
                    let seg = pool.segs.get_mut(i);
                    set_bits(&mut seg.free_bits, tail_start, tail_len);
                    set_bits(&mut seg.dirty_bits, tail_start, tail_len);
                    seg.free_count += tail_len as u16;
                    seg.free_count
                };
                *pool.free_counts.get_mut(i) = fc;
                *pool.max_runs.get_mut(i) = fc;
                pool.warm_dirty += tail_len;
                pool.avail_hint = i;
                return true;
            }
            // Release tail above `MAX_WARM_LARGE_GRANULES`: keep tail bits
            // allocated across lock drop until `MADV_DONTNEED` completes.
            drop(pool);
            let tail_ptr = seg_base + tail_start * OS_PAGE;
            let span = madvise_span(tail_ptr, tail_len * OS_PAGE);
            // Failed advice => still resident and stale => warm-dirty.
            let clean = if advise_span(span) != 0 { span } else { (0, 0) };
            let (clean_start, clean_len) = advised_granules(seg_base, tail_start, tail_len, clean);
            let mut need_sweep = false;
            {
                let mut pool = lock(&LARGE_POOL);
                if let Some(j) = find_large_seg(&pool, seg_base) {
                    let (warm_delta, fc) = {
                        let seg = pool.segs.get_mut(j);
                        // Same accounting as `large_pool_free`: granules that were
                        // advised are clean, the rest became warm-dirty.
                        let warm_delta =
                            free_run(seg, tail_start, tail_len, clean_start, clean_len);
                        (warm_delta, seg.free_count)
                    };
                    *pool.free_counts.get_mut(j) = fc;
                    *pool.max_runs.get_mut(j) = fc;
                    pool.warm_dirty += warm_delta;
                    pool.avail_hint = j;
                    if warm_delta > 0
                        && pool.warm_dirty > <P as AllocPolicy>::MAX_WARM_LARGE_GRANULES
                    {
                        need_sweep = true;
                    }
                }
            }
            if need_sweep {
                let _ = drain_large_dirty_pages(<P as AllocPolicy>::MAX_WARM_LARGE_GRANULES);
            }
        }
        return true;
    }
    let grow = new_g - old_g;
    if start + new_g > GRANULES_PER_SEG {
        return false;
    }
    let seg = pool.segs.get(i);
    for idx in (start + old_g)..(start + new_g) {
        if !bit_test(&seg.free_bits, idx) {
            return false;
        }
    }
    let LargePool {
        segs,
        free_counts,
        max_runs,
        warm_dirty,
        avail_hint,
        ..
    } = &mut *pool;
    // `claim_run` updates `warm_dirty` itself (one decrement per reclaimed
    // dirty granule); its `had_dirty` result only drives zeroing in
    // `large_pool_alloc`. A growing `realloc` leaves the new tail
    // uninitialised, which is within `realloc`'s contract, so the flag is
    // intentionally unused here.
    let _ = claim_run(segs.get_mut(i), start + old_g, grow, warm_dirty);
    let fc = segs.get(i).free_count;
    *free_counts.get_mut(i) = fc;
    if *max_runs.get(i) > fc {
        *max_runs.get_mut(i) = fc;
    }
    *avail_hint = i;
    true
}

// --------------------------------------------------- standalone mmap (with hardening guard pages)

#[inline]
pub(super) fn uses_large_pool(layout: Layout) -> bool {
    // `LARGE_POOL_MAX` / `OS_PAGE` are the pool's *logical* 4 KiB granule
    // contract (granule count and block alignment), not a kernel page size.
    !cfg!(feature = "hardening") && layout.size() <= LARGE_POOL_MAX && layout.align() <= OS_PAGE
}

pub(super) unsafe fn standalone_mmap(layout: Layout) -> *mut u8 {
    let page = page_size();
    let req = align_up(layout.size().max(1), page);
    let align = layout.align().max(page);
    #[cfg(feature = "hardening")]
    {
        let cached = guarded_large_cache::pop(req, align);
        if !cached.is_null() {
            return cached;
        }
        let total = match req.checked_add(align).and_then(|v| v.checked_add(page)) {
            Some(t) => t,
            None => return null_mut(),
        };
        let base = unsafe { raw_mmap(total) };
        if base.is_null() {
            return null_mut();
        }
        let addr = base as usize;
        let user = align_up(addr + page, align);
        let guard_pre = user - page;
        let pre_trim = guard_pre - addr;
        let end = user + req + page;
        let post_trim = (addr + total) - end;
        if pre_trim != 0 {
            unsafe { raw_munmap(base, pre_trim) };
        }
        if post_trim != 0 {
            unsafe { raw_munmap(end as *mut u8, post_trim) };
        }
        if !unsafe { raw_mprotect(guard_pre as *mut u8, page, PROT_NONE) }
            || !unsafe { raw_mprotect((user + req) as *mut u8, page, PROT_NONE) }
        {
            unsafe { raw_munmap(guard_pre as *mut u8, page + req + page) };
            return null_mut();
        }
        user as *mut u8
    }
    #[cfg(not(feature = "hardening"))]
    {
        unsafe { raw_mmap_aligned(req, align) }
    }
}

pub(super) unsafe fn standalone_munmap(ptr: *mut u8, layout: Layout) {
    let page = page_size();
    let req = align_up(layout.size().max(1), page);
    #[cfg(feature = "hardening")]
    {
        let addr = ptr as usize;
        let guard_pre = addr - page;
        if guarded_large_cache::push(addr, req, page) {
            return;
        }
        unsafe { raw_munmap(guard_pre as *mut u8, page + req + page) };
    }
    #[cfg(not(feature = "hardening"))]
    {
        unsafe { raw_munmap(ptr, req) };
    }
}
