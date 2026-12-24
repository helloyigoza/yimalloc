//! `tests_huge` submodule.
#[allow(unused_imports)]
use super::*;

#[cfg(all(test, not(feature = "hardening")))]
pub(super) mod huge_decay_tests {
    use super::*;

    #[test]
    fn huge_cache_decays_on_large_only_workload() {
        let _ = purge_huge_cache();
        let cached_layout = Layout::from_size_align(3 * 1024 * 1024, 16).unwrap();
        let uncached_layout = Layout::from_size_align(10 * 1024 * 1024, 16).unwrap();
        let mut ptrs = Vec::new();
        for _ in 0..4 {
            let p = unsafe { big_alloc_for::<crate::Yimalloc>(cached_layout) };
            assert!(!p.is_null());
            ptrs.push(p);
        }
        for p in ptrs.drain(..) {
            unsafe { big_dealloc_for::<crate::Yimalloc>(p, cached_layout) };
        }
        assert!(
            huge_extents::cached_len() > 0,
            "HugeCache must retain cached extents before decay"
        );
        std::thread::sleep(std::time::Duration::from_millis(260));
        // Pure large-only traffic on >8 MiB extents (never enter HugeCache).
        for _ in 0..80 {
            let p = unsafe { big_alloc_for::<crate::Yimalloc>(uncached_layout) };
            assert!(!p.is_null());
            unsafe { big_dealloc_for::<crate::Yimalloc>(p, uncached_layout) };
        }
        assert_eq!(
            huge_extents::cached_len(),
            0,
            "stale HugeCache entries were not decayed by large-only traffic"
        );
        let _ = purge_huge_cache();
    }
}

#[cfg(all(test, not(feature = "hardening")))]
pub(super) mod purge_bin_tests {
    use super::*;

    /// `purge_large_bins` must drain every bin, report the exact byte
    /// total, and leave both caches self-consistent (bins empty, and
    /// `warm_dirty` still equal to the dirty bitmaps as `check_pools`
    /// asserts) so the following `purge_warm_pools` can finish the job.
    // Hardening routes large blocks to standalone mmap/munmap, so the
    // global large-bin cache is never populated (same reason the
    // System-backed path skips this test).
    #[test]
    fn purge_large_bins_drains_and_accounts() {
        let layout = Layout::from_size_align(64 * 1024, 16).unwrap();
        let baseline = LARGE_BIN_TOTAL_BYTES.load(Ordering::Acquire);
        let mut ptrs = Vec::new();
        for _ in 0..8 {
            let p = unsafe { big_alloc(layout) };
            assert!(!p.is_null(), "large alloc failed");
            ptrs.push(p);
        }
        for p in ptrs {
            unsafe { big_dealloc(p, layout) };
        }
        let before = LARGE_BIN_TOTAL_BYTES.load(Ordering::Acquire);
        assert!(
            before >= baseline + 8 * layout.size(),
            "bins did not retain the freed blocks: before={before} baseline={baseline}"
        );

        let released = purge_large_bins();
        assert_eq!(
            released, before,
            "purge_large_bins must report all bin bytes"
        );
        assert_eq!(
            LARGE_BIN_TOTAL_BYTES.load(Ordering::Acquire),
            0,
            "total_bytes not zeroed"
        );
        for (idx, slot) in LARGE_BINS_ARR.iter().enumerate() {
            let b = lock(&slot.0);
            assert!(
                b.head == 0 && b.count == 0,
                "bin {idx} still holds blocks after purge"
            );
        }
        // Also validates the `warm_dirty` bookkeeping inherited from
        // `large_pool_free` (big-dealloc fed the bins, so the pool saw
        // only the blocks that overflowed the warm bin cache).
        check_pools();
    }
}

#[cfg(test)]
pub(super) mod page_64k_tests {
    use super::*;

    /// Simulate a 64 KiB kernel page size (`per_page = 16` granules) when
    /// freeing blocks smaller than one kernel page (`16 KiB` = 4 granules).
    /// Coalescing adjacent free granules across whole 64 KiB pages must
    /// drop `warm_dirty` back below `MAX_WARM_LARGE_GRANULES`.
    #[test]
    fn large_pool_64k_subpage_warm_dirty_stays_bounded() {
        let mut ptrs = Vec::new();
        // Allocate > MAX_WARM_LARGE_GRANULES worth of 16 KiB (`4` granule) blocks.
        let n_blocks = (MAX_WARM_LARGE_GRANULES / 4) + 32;
        for _ in 0..n_blocks {
            let p = large_pool_alloc(4, false, 0);
            assert!(!p.is_null());
            unsafe { core::ptr::write_bytes(p, 0xA5, 4 * OS_PAGE) };
            ptrs.push(p);
        }
        for &p in &ptrs {
            let addr = p as usize;
            let seg_base = addr & !(SEG_SIZE - 1);
            let start = (addr - seg_base) / OS_PAGE;
            let mut pool = lock(&LARGE_POOL);
            if let Some(i) = find_large_seg(&pool, seg_base) {
                let was_full =
                    *pool.free_counts.get(i) as usize == GRANULES_PER_SEG - LARGE_META_GRANULES;
                let fc = {
                    let seg = pool.segs.get_mut(i);
                    set_bits(&mut seg.free_bits, start, 4);
                    set_bits(&mut seg.dirty_bits, start, 4);
                    seg.free_count += 4;
                    seg.free_count
                };
                *pool.free_counts.get_mut(i) = fc;
                *pool.max_runs.get_mut(i) = fc;
                if !was_full && fc as usize == GRANULES_PER_SEG - LARGE_META_GRANULES {
                    pool.empty_segs += 1;
                }
                pool.warm_dirty += 4;
            }
        }
        let before = lock(&LARGE_POOL).warm_dirty;
        assert!(before > MAX_WARM_LARGE_GRANULES);
        let freed = drain_large_dirty_pages_with_page(MAX_WARM_LARGE_GRANULES, 64 * 1024);
        assert!(freed > 0, "simulated 64K sweep must coalesce & advise");
        let after = lock(&LARGE_POOL).warm_dirty;
        assert!(
            after <= MAX_WARM_LARGE_GRANULES,
            "warm_dirty after 64K coalesced sweep ({after}) still exceeds cap ({MAX_WARM_LARGE_GRANULES})"
        );
        check_pools();
        let _ = drain_large_dirty_pages_with_page(0, 64 * 1024);
        check_pools();
    }
}
