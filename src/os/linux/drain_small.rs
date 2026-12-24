//! `drain_small` submodule.
#[allow(unused_imports)]
use super::*;

pub(super) fn drain_small_dirty_pages() -> usize {
    #[derive(Clone, Copy)]
    struct SmallRun {
        seg_base: usize,
        mask: u32,
        start_slice: u8,
        len_slices: u8,
    }
    const EMPTY_RUN: SmallRun = SmallRun {
        seg_base: 0,
        mask: 0,
        start_slice: 0,
        len_slices: 0,
    };
    const BATCH_RUNS: usize = 64;

    let mut total_freed = 0usize;
    let max_rounds = {
        let pool = lock(&SMALL_POOL);
        pool.segs.len.saturating_mul(4).max(16)
    };
    for _ in 0..max_rounds {
        let mut runs = [EMPTY_RUN; BATCH_RUNS];
        let mut n_runs = 0usize;
        {
            let mut pool = lock(&SMALL_POOL);
            if pool.warm_dirty == 0 {
                break;
            }
            let SmallPool {
                segs, warm_dirty, ..
            } = &mut *pool;
            let len = segs.len;
            'seg_loop: for i in 0..len {
                let seg = segs.get_mut(i);
                let mut todo = seg.free_mask & seg.dirty_mask;
                if todo == 0 {
                    continue;
                }
                let base = seg.base;
                while todo != 0 {
                    if n_runs == BATCH_RUNS {
                        break 'seg_loop;
                    }
                    let start = todo.trailing_zeros() as usize;
                    let shifted = todo >> start;
                    let count = (!shifted).trailing_zeros() as usize;
                    let mask = if count == 32 {
                        u32::MAX
                    } else {
                        ((1u32 << count) - 1) << start
                    };
                    // Claim slices across lock drop so concurrent allocations cannot
                    // reuse a slice while `MADV_DONTNEED` is in flight.
                    seg.free_mask &= !mask;
                    seg.dirty_mask &= !mask;
                    *warm_dirty -= count;
                    runs[n_runs] = SmallRun {
                        seg_base: base,
                        mask,
                        start_slice: start as u8,
                        len_slices: count as u8,
                    };
                    n_runs += 1;
                    todo &= !mask;
                }
            }
        }
        if n_runs == 0 {
            break;
        }
        let mut failed = [false; BATCH_RUNS];
        for r in 0..n_runs {
            let run = runs[r];
            let ptr = run.seg_base + (run.start_slice as usize) * PAGE_SIZE;
            let bytes = (run.len_slices as usize) * PAGE_SIZE;
            let advised = madvise_safe(ptr, bytes);
            if advised != 0 {
                total_freed += advised;
            } else {
                failed[r] = true;
            }
        }
        let mut unmap_addrs = [0usize; BATCH_RUNS];
        let mut n_unmap = 0usize;
        {
            let mut pool = lock(&SMALL_POOL);
            for r in 0..n_runs {
                let run = runs[r];
                if let Some(idx) = find_small_seg(&pool, run.seg_base) {
                    {
                        let seg = pool.segs.get_mut(idx);
                        seg.free_mask |= run.mask;
                        if failed[r] {
                            seg.dirty_mask |= run.mask;
                            pool.warm_dirty += run.len_slices as usize;
                        }
                    }
                    if pool.segs.get(idx).free_mask == SMALL_USER_MASK && pool.segs.len > 1 {
                        let dirty = pool.segs.get(idx).dirty_mask.count_ones() as usize;
                        pool.warm_dirty -= dirty;
                        pool.segs.remove(idx);
                        if pool.avail_hint >= pool.segs.len {
                            pool.avail_hint = 0;
                        }
                        let _ = set_seg_bitmap(run.seg_base, SEG_TAG_UNKNOWN);
                        unmap_addrs[n_unmap] = run.seg_base;
                        n_unmap += 1;
                    }
                }
            }
        }
        for &addr in unmap_addrs.iter().take(n_unmap) {
            unsafe { raw_munmap(addr as *mut u8, SEG_SIZE) };
        }
    }
    total_freed
}
