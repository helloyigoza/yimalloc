//! `tests_fault` submodule.
#[allow(unused_imports)]
use super::*;

#[cfg(test)]
pub(super) mod fault_injection_tests {
    use super::*;

    struct FaultGuard;
    impl Drop for FaultGuard {
        fn drop(&mut self) {
            TEST_FAIL_MMAP.store(false, Ordering::SeqCst);
            TEST_FAIL_MPROTECT.store(false, Ordering::SeqCst);
            TEST_FAIL_MADVISE.store(false, Ordering::SeqCst);
        }
    }

    #[test]
    fn oom_mmap_fault_leaves_pools_and_live_blocks_intact() {
        let _g = FaultGuard;
        // Anchor a live block in LargePool first, then drain/clean caches so
        // allocations below hit the mmap path.
        let live = large_pool_alloc(16, true, 16 * OS_PAGE);
        assert!(!live.is_null());
        unsafe { core::ptr::write_bytes(live, 0x55, 16 * OS_PAGE) };
        let _ = purge_huge_cache();
        drain_empty_large_segs(false);

        TEST_FAIL_MMAP.store(true, Ordering::SeqCst);
        let fail_huge = unsafe {
            alloc_standalone(Layout::from_size_align(10 * 1024 * 1024, OS_PAGE).unwrap())
        };
        assert!(fail_huge.is_null(), "standalone OOM must return null");
        // Request an entire segment minus metadata so existing partial seg cannot satisfy.
        let fail_large = large_pool_alloc(GRANULES_PER_SEG - LARGE_META_GRANULES, false, 0);
        assert!(fail_large.is_null(), "large pool OOM must return null");
        // Request via big_alloc for a >8M huge layout as well.
        let fail_big = unsafe { big_alloc(Layout::from_size_align(12 * 1024 * 1024, 16).unwrap()) };
        assert!(fail_big.is_null(), "big_alloc OOM must return null");

        TEST_FAIL_MMAP.store(false, Ordering::SeqCst);
        // Live allocation preserved intact; pool invariants intact; allocator recovers.
        for off in 0..(16 * OS_PAGE) {
            assert_eq!(unsafe { *live.add(off) }, 0x55);
        }
        large_pool_free(live, 16);
        check_pools();

        let ok = unsafe { crate::raw_alloc(Layout::from_size_align(128, 16).unwrap()) };
        assert!(
            !ok.is_null(),
            "allocator must recover after OOM fault clears"
        );
        unsafe { crate::raw_dealloc(ok, Layout::from_size_align(128, 16).unwrap()) };
    }

    #[test]
    fn madvise_failure_preserves_dirty_accounting_conservatively() {
        let _g = FaultGuard;
        let mut ptrs = Vec::new();
        let count = (MAX_WARM_LARGE_GRANULES / 16) + 12;
        for _ in 0..count {
            let p = large_pool_alloc(16, false, 0);
            assert!(!p.is_null());
            unsafe { core::ptr::write_bytes(p, 0xAA, 16 * OS_PAGE) };
            ptrs.push(p);
        }
        TEST_FAIL_MADVISE.store(true, Ordering::SeqCst);
        for p in ptrs {
            large_pool_free(p, 16);
        }
        let _ = drain_large_dirty_pages(0);
        TEST_FAIL_MADVISE.store(false, Ordering::SeqCst);

        // Failed madvise must never drop dirty_bits; check_pools verifies exact invariants,
        // and subsequent zeroed allocation must still hand back all zeros.
        check_pools();
        let z = large_pool_alloc(16, true, 16 * OS_PAGE);
        assert!(!z.is_null());
        for off in 0..(16 * OS_PAGE) {
            assert_eq!(unsafe { *z.add(off) }, 0, "stale non-zero byte at {off}");
        }
        large_pool_free(z, 16);
        let _ = drain_large_dirty_pages(0);
        check_pools();
    }

    /// Regression: the cold path in `large_pool_free` used to add
    /// `warm_delta` to `seg.dirty_bits` and then subtract a `dirty_count`
    /// that included it from `pool.warm_dirty` without ever adding it. A
    /// fragmented segment that becomes full while `empty_segs` is at its
    /// cap and `madvise` fails underflowed/corrupted `warm_dirty`.
    #[test]
    fn warm_dirty_cold_unmap_branch_stays_exact_on_madvise_failure() {
        let _g = FaultGuard;
        const G: usize = 16;
        let full = GRANULES_PER_SEG - LARGE_META_GRANULES;
        let per_seg = full / G;

        // 1) Pre-populate partial segments first (allocating after the
        //    empty segments below would consume their free space).
        let partial_segs = 6usize;
        let mut blocks = Vec::new();
        for _ in 0..(partial_segs * per_seg) {
            let p = large_pool_alloc(G, false, 0);
            assert!(!p.is_null());
            unsafe { core::ptr::write_bytes(p, 0xA5, G * OS_PAGE) };
            blocks.push(p);
        }

        // 2) Create MAX_EMPTY_LARGE_SEGS full-free segments retained as
        //    hysteresis.
        let mut full_blocks = Vec::new();
        for _ in 0..MAX_EMPTY_LARGE_SEGS {
            let p = large_pool_alloc(full, false, 0);
            assert!(!p.is_null());
            unsafe { core::ptr::write_bytes(p, 0x5A, 4096) };
            full_blocks.push(p);
        }
        for p in full_blocks {
            large_pool_free(p, full);
        }
        {
            let pool = lock(&LARGE_POOL);
            assert_eq!(pool.empty_segs, MAX_EMPTY_LARGE_SEGS);
        }

        // 3) Free all but the last block of each partial segment with
        //    madvise failing so their dirty granules stay resident and
        //    `warm_dirty` climbs above the cap without being drained.
        TEST_FAIL_MADVISE.store(true, Ordering::SeqCst);
        let mut leftovers = Vec::new();
        for seg in 0..partial_segs {
            let base_idx = seg * per_seg;
            // Keep the last allocation of each group live as the segment's
            // final live block.
            for i in 0..(per_seg - 1) {
                let p = blocks[base_idx + i];
                large_pool_free(p, G);
            }
            leftovers.push(blocks[base_idx + per_seg - 1]);
        }
        {
            let pool = lock(&LARGE_POOL);
            assert!(
                pool.warm_dirty > MAX_WARM_LARGE_GRANULES,
                "setup did not exceed warm-dirty cap: {}",
                pool.warm_dirty
            );
        }
        check_pools();

        // 4) Free the leftover block of one partial segment: this is the
        //    full-free cold path with warm_dirty + granules > cap and
        //    madvise failing (so warm_delta == granules). The buggy code
        //    subtracted the newly dirtied granules from warm_dirty.
        let target = leftovers.pop().unwrap();
        large_pool_free(target, G);
        check_pools();

        // Cleanup with madvise working again.
        TEST_FAIL_MADVISE.store(false, Ordering::SeqCst);
        for p in leftovers {
            large_pool_free(p, G);
        }
        let _ = drain_large_dirty_pages(0);
        let _ = drain_empty_large_segs(false);
        check_pools();
    }

    /// Fragmented dirty runs within one segment exercise multiple
    /// `push_run` calls for the same segment in a single drain batch.
    #[test]
    fn fragmented_dirty_runs_drain_preserves_invariants() {
        let _g = FaultGuard;
        const G: usize = 16;
        let full = GRANULES_PER_SEG - LARGE_META_GRANULES;
        let per_seg = full / G;
        let segs = 28usize; // >= half of ~28 segments exceeds the 24 MiB cap
        let mut blocks = Vec::new();
        for _ in 0..(segs * per_seg) {
            let p = large_pool_alloc(G, false, 0);
            assert!(!p.is_null());
            unsafe { core::ptr::write_bytes(p, 0x77, G * OS_PAGE) };
            blocks.push(p);
        }
        TEST_FAIL_MADVISE.store(true, Ordering::SeqCst);
        for (i, &p) in blocks.iter().enumerate() {
            if i % 2 == 0 {
                large_pool_free(p, G);
            }
        }
        {
            let pool = lock(&LARGE_POOL);
            assert!(pool.warm_dirty > MAX_WARM_LARGE_GRANULES);
        }
        check_pools();
        let _ = drain_large_dirty_pages(MAX_WARM_LARGE_GRANULES);
        check_pools();
        TEST_FAIL_MADVISE.store(false, Ordering::SeqCst);
        for (i, &p) in blocks.iter().enumerate() {
            if i % 2 == 1 {
                large_pool_free(p, G);
            }
        }
        let _ = drain_large_dirty_pages(0);
        let _ = drain_empty_large_segs(false);
        check_pools();
    }

    /// OOM purge must reclaim retained large-bin blocks and empty segments
    /// from both OS pools.
    #[cfg(not(feature = "hardening"))]
    #[test]
    fn oom_purge_drains_large_bins_and_empty_segments() {
        let _g = FaultGuard;
        let layout = Layout::from_size_align(64 * 1024, 16).unwrap();
        // Populate LARGE_BINS_ARR.
        let mut ptrs = Vec::new();
        for _ in 0..12 {
            let p = unsafe { big_alloc(layout) };
            assert!(!p.is_null());
            ptrs.push(p);
        }
        for p in ptrs {
            unsafe { big_dealloc(p, layout) };
        }
        assert!(LARGE_BIN_TOTAL_BYTES.load(Ordering::Acquire) > 0);
        let freed = purge_cached_va_on_oom();
        assert!(freed);
        assert_eq!(LARGE_BIN_TOTAL_BYTES.load(Ordering::Acquire), 0);
        check_pools();
    }

    #[cfg(feature = "hardening")]
    #[test]
    fn hardening_mprotect_failure_unmaps_cleanly_and_returns_null() {
        let _g = FaultGuard;
        TEST_FAIL_MPROTECT.store(true, Ordering::SeqCst);
        let p = unsafe { standalone_mmap(Layout::from_size_align(64 * 1024, 16).unwrap()) };
        assert!(
            p.is_null(),
            "mprotect failure must abort allocation cleanly"
        );
        TEST_FAIL_MPROTECT.store(false, Ordering::SeqCst);
    }
}
