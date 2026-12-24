//! `audit` submodule.
#[allow(unused_imports)]
use super::*;

/// Test-only structural audit of both segment tables.
///
/// The tables are the allocator's slowest-moving state and the part the
/// production pass rewrote (sorted order + `insert_at`/`remove`). These
/// checks assert the identities the rest of the code relies on but never
/// states in one place: sort order, alignment, dirty ⊆ free, the dirty
/// counters, and the `avail_hint` range.
#[cfg(test)]
pub(crate) fn check_pools() {
    {
        let pool = lock(&SMALL_POOL);
        let len = pool.segs.len;
        let mut prev_base = 0usize;
        let mut dirty_total = 0usize;
        for i in 0..len {
            let seg = pool.segs.get(i);
            assert_eq!(
                seg.base % SEG_SIZE,
                0,
                "small pool: segment base not 2 MiB-aligned"
            );
            assert_eq!(
                seg.free_mask & 1,
                0,
                "small pool: metadata slice 0 marked free"
            );
            assert_eq!(
                seg.dirty_mask & 1,
                0,
                "small pool: metadata slice 0 marked dirty"
            );
            assert_eq!(
                seg.free_mask & seg.dirty_mask,
                seg.dirty_mask,
                "small pool: dirty slice that is not free"
            );
            if i > 0 {
                assert!(
                    seg.base > prev_base,
                    "small pool: segment bases not strictly ascending"
                );
            }
            prev_base = seg.base;
            dirty_total += seg.dirty_mask.count_ones() as usize;
        }
        assert_eq!(
            dirty_total, pool.warm_dirty,
            "small pool: warm_dirty does not match the dirty bitmaps"
        );
        assert!(
            len == 0 || pool.avail_hint < len,
            "small pool: avail_hint out of range"
        );
    }
    {
        let pool = lock(&LARGE_POOL);
        let len = pool.segs.len;
        assert_eq!(
            pool.free_counts.len, len,
            "large pool: free_counts length mismatch"
        );
        assert_eq!(
            pool.max_runs.len, len,
            "large pool: max_runs length mismatch"
        );
        let mut prev_base = 0usize;
        let mut dirty_total = 0usize;
        let mut empty_total = 0usize;
        for i in 0..len {
            let seg = pool.segs.get(i);
            assert_eq!(
                seg.base % SEG_SIZE,
                0,
                "large pool: segment base not 2 MiB-aligned"
            );
            #[cfg(feature = "c-abi")]
            {
                assert_eq!(
                    seg.free_bits[0] & ((1u64 << LARGE_META_GRANULES) - 1),
                    0,
                    "large pool: metadata granule marked free"
                );
                assert_eq!(
                    seg.dirty_bits[0] & ((1u64 << LARGE_META_GRANULES) - 1),
                    0,
                    "large pool: metadata granule marked dirty"
                );
            }
            if i > 0 {
                assert!(
                    seg.base > prev_base,
                    "large pool: segment bases not strictly ascending"
                );
            }
            prev_base = seg.base;
            let mut free = 0usize;
            let mut dirty = 0usize;
            for w in 0..BITMAP_WORDS {
                assert_eq!(
                    seg.dirty_bits[w] & !seg.free_bits[w],
                    0,
                    "large pool: dirty granule that is not free"
                );
                free += seg.free_bits[w].count_ones() as usize;
                dirty += seg.dirty_bits[w].count_ones() as usize;
            }
            assert_eq!(
                free, seg.free_count as usize,
                "large pool: free_count does not match free_bits"
            );
            assert_eq!(
                *pool.free_counts.get(i),
                seg.free_count,
                "large pool: free_counts mirror does not match seg.free_count"
            );
            assert!(
                *pool.max_runs.get(i) <= seg.free_count,
                "large pool: max_runs hint exceeds seg.free_count"
            );
            assert!(
                free <= GRANULES_PER_SEG - LARGE_META_GRANULES,
                "large pool: free_count exceeds user granule capacity"
            );
            if free == GRANULES_PER_SEG - LARGE_META_GRANULES {
                empty_total += 1;
            }
            dirty_total += dirty;
        }
        assert_eq!(
            empty_total, pool.empty_segs,
            "large pool: empty_segs does not match full-free segment count"
        );
        assert_eq!(
            dirty_total, pool.warm_dirty,
            "large pool: warm_dirty does not match the dirty bitmaps"
        );
        assert!(
            len == 0 || pool.avail_hint < len,
            "large pool: avail_hint out of range"
        );
    }
    {
        // Hold every bin lock in ascending index order (the same order as
        // `atfork_prepare`) so the sum and the global counter are one
        // consistent snapshot.
        let bins: [ForkMutexGuard<'_, LargeBin>; LARGE_BINS] =
            std::array::from_fn(|idx| lock(&LARGE_BINS_ARR[idx].0));
        let mut sum = 0usize;
        for (idx, bin) in bins.iter().enumerate() {
            let bin_size = bin_canonical_size(idx);
            assert_eq!(
                large_bucket_index(bin_size),
                Some(idx),
                "large bins: canonical size does not round-trip to its bin"
            );
            let mut node = bin.head;
            let mut walked = 0usize;
            while node != 0 {
                assert_eq!(node % OS_PAGE, 0, "large bins: block not granule-aligned");
                walked += 1;
                assert!(
                    walked <= 100_000,
                    "large bins: bin cycle (or runaway list) at index {idx}"
                );
                // SAFETY: every bin node is a free block whose first word is
                // the intrusive `next` link; the cap above bounds the walk.
                node = unsafe { *(node as *const usize) };
            }
            assert_eq!(
                walked, bin.count,
                "large bins: count does not match the list length at index {idx}"
            );
            assert!(
                bin.count * bin_size <= LARGE_BIN_PER_BIN_BYTES,
                "large bins: per-bin bytes exceed the per-bin warm cap"
            );
            sum += bin.count * bin_size;
        }
        let total = LARGE_BIN_TOTAL_BYTES.load(Ordering::Acquire);
        assert!(
            total <= LARGE_BIN_MAX_BYTES,
            "large bins: total_bytes exceeds the warm cap"
        );
        assert_eq!(
            sum, total,
            "large bins: total_bytes does not match sum of bin counts"
        );
    }
}
