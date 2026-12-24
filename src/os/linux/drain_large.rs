//! `drain_large` submodule.
#[allow(unused_imports)]
use super::*;

pub(super) fn drain_large_dirty_pages(max_warm: usize) -> usize {
    drain_large_dirty_pages_with_page(max_warm, page_size())
}

pub(super) fn drain_large_dirty_pages_with_page(max_warm: usize, kern_page: usize) -> usize {
    #[derive(Clone, Copy)]
    struct ClaimedSeg {
        seg_base: usize,
        prev_dirty: [u64; BITMAP_WORDS],
    }
    #[derive(Clone, Copy)]
    struct LargeRun {
        seg_idx: u8,
        start: u16,
        len: u16,
    }
    const EMPTY_SEG: ClaimedSeg = ClaimedSeg {
        seg_base: 0,
        prev_dirty: [0; BITMAP_WORDS],
    };
    const EMPTY_RUN: LargeRun = LargeRun {
        seg_idx: 0,
        start: 0,
        len: 0,
    };
    const BATCH_SEGS: usize = 8;
    const BATCH_RUNS: usize = 32;

    #[allow(clippy::too_many_arguments)]
    fn push_run(
        pool: &mut LargePool,
        seg_table_idx: usize,
        base: usize,
        run_start: usize,
        run_len: usize,
        csegs: &mut [ClaimedSeg; BATCH_SEGS],
        n_segs: &mut usize,
        seg_claimed_slot: &mut Option<usize>,
        runs: &mut [LargeRun; BATCH_RUNS],
        n_runs: &mut usize,
    ) -> bool {
        if *n_runs == BATCH_RUNS {
            return false;
        }
        let sidx = match *seg_claimed_slot {
            Some(s) => s,
            None => {
                if *n_segs == BATCH_SEGS {
                    return false;
                }
                let s = *n_segs;
                *n_segs += 1;
                csegs[s].seg_base = base;
                *seg_claimed_slot = Some(s);
                s
            }
        };
        let (was_full, fc) = {
            let seg = pool.segs.get_mut(seg_table_idx);
            let was_full = seg.free_count as usize == GRANULES_PER_SEG - LARGE_META_GRANULES;
            let mut cleared = 0usize;
            for idx in run_start..(run_start + run_len) {
                let w = idx >> 6;
                let m = 1u64 << (idx & 63);
                seg.free_bits[w] &= !m;
                if seg.dirty_bits[w] & m != 0 {
                    csegs[sidx].prev_dirty[w] |= m;
                    seg.dirty_bits[w] &= !m;
                    cleared += 1;
                }
            }
            seg.free_count -= run_len as u16;
            pool.warm_dirty -= cleared;
            (was_full, seg.free_count)
        };
        *pool.free_counts.get_mut(seg_table_idx) = fc;
        if *pool.max_runs.get(seg_table_idx) > fc {
            *pool.max_runs.get_mut(seg_table_idx) = fc;
        }
        if was_full {
            pool.empty_segs -= 1;
        }
        runs[*n_runs] = LargeRun {
            seg_idx: sidx as u8,
            start: run_start as u16,
            len: run_len as u16,
        };
        *n_runs += 1;
        true
    }

    let per_page = (kern_page / OS_PAGE).max(1);
    let mut total_freed = 0usize;
    let max_rounds = {
        let pool = lock(&LARGE_POOL);
        pool.segs.len.saturating_mul(4).max(16)
    };

    for _ in 0..max_rounds {
        let mut csegs = [EMPTY_SEG; BATCH_SEGS];
        let mut n_segs = 0usize;
        let mut runs = [EMPTY_RUN; BATCH_RUNS];
        let mut n_runs = 0usize;

        {
            let mut pool = lock(&LARGE_POOL);
            if pool.warm_dirty <= max_warm {
                break;
            }
            let len = pool.segs.len;
            'outer: for i in 0..len {
                if n_segs == BATCH_SEGS || n_runs == BATCH_RUNS || pool.warm_dirty <= max_warm {
                    break;
                }
                let base = pool.segs.get(i).base;
                let mut cur_start = 0usize;
                let mut cur_len = 0usize;
                let mut seg_claimed_slot: Option<usize> = None;
                let mut kstart = 0usize;
                while kstart < GRANULES_PER_SEG {
                    let kcount = per_page.min(GRANULES_PER_SEG - kstart);
                    let (all_free, any_dirty) = {
                        let seg = pool.segs.get(i);
                        let mut af = true;
                        let mut ad = false;
                        for idx in kstart..(kstart + kcount) {
                            if !bit_test(&seg.free_bits, idx) {
                                af = false;
                                break;
                            }
                            if bit_test(&seg.dirty_bits, idx) {
                                ad = true;
                            }
                        }
                        (af, ad)
                    };
                    if all_free && any_dirty {
                        if cur_len == 0 {
                            cur_start = kstart;
                        }
                        cur_len += kcount;
                    } else if cur_len != 0 {
                        if !push_run(
                            &mut pool,
                            i,
                            base,
                            cur_start,
                            cur_len,
                            &mut csegs,
                            &mut n_segs,
                            &mut seg_claimed_slot,
                            &mut runs,
                            &mut n_runs,
                        ) {
                            break 'outer;
                        }
                        cur_len = 0;
                        if pool.warm_dirty <= max_warm {
                            break 'outer;
                        }
                    }
                    kstart += kcount;
                }
                if cur_len != 0
                    && pool.warm_dirty > max_warm
                    && !push_run(
                        &mut pool,
                        i,
                        base,
                        cur_start,
                        cur_len,
                        &mut csegs,
                        &mut n_segs,
                        &mut seg_claimed_slot,
                        &mut runs,
                        &mut n_runs,
                    )
                {
                    break 'outer;
                }
            }
        }

        if n_runs == 0 {
            break;
        }

        let mut failed = [false; BATCH_RUNS];
        for r in 0..n_runs {
            let run = runs[r];
            let base = csegs[run.seg_idx as usize].seg_base;
            let ptr = base + (run.start as usize) * OS_PAGE;
            let len = (run.len as usize) * OS_PAGE;
            let end = (ptr + len) & !(kern_page - 1);
            let start = align_up(ptr, kern_page);
            let advised = advise_span((start, end));
            if advised != 0 {
                total_freed += advised;
            } else {
                failed[r] = true;
            }
        }

        let mut unmap_addrs = [0usize; BATCH_SEGS];
        let mut n_unmap = 0usize;
        {
            let mut pool = lock(&LARGE_POOL);
            for r in 0..n_runs {
                let run = runs[r];
                let sidx = run.seg_idx as usize;
                let base = csegs[sidx].seg_base;
                if let Some(i) = find_large_seg(&pool, base) {
                    let start = run.start as usize;
                    let len = run.len as usize;
                    let (now_full, fc) = {
                        let seg = pool.segs.get_mut(i);
                        set_bits(&mut seg.free_bits, start, len);
                        seg.free_count += len as u16;
                        (
                            seg.free_count as usize == GRANULES_PER_SEG - LARGE_META_GRANULES,
                            seg.free_count,
                        )
                    };
                    *pool.free_counts.get_mut(i) = fc;
                    *pool.max_runs.get_mut(i) = fc;
                    if now_full {
                        pool.empty_segs += 1;
                    }
                    if failed[r] {
                        let seg = pool.segs.get_mut(i);
                        let mut restored = 0usize;
                        for idx in start..(start + len) {
                            let w = idx >> 6;
                            let m = 1u64 << (idx & 63);
                            if csegs[sidx].prev_dirty[w] & m != 0 && (seg.dirty_bits[w] & m == 0) {
                                seg.dirty_bits[w] |= m;
                                restored += 1;
                            }
                        }
                        pool.warm_dirty += restored;
                    }
                }
            }
            let empty_keep = if max_warm == 0 {
                0
            } else {
                MAX_EMPTY_LARGE_SEGS
            };
            for claimed in csegs.iter().take(n_segs) {
                let base = claimed.seg_base;
                if let Some(i) = find_large_seg(&pool, base) {
                    if *pool.free_counts.get(i) as usize == GRANULES_PER_SEG - LARGE_META_GRANULES
                        && pool.empty_segs > empty_keep
                        && pool.segs.len > 1
                    {
                        let mut dirty = 0usize;
                        for &w in &pool.segs.get(i).dirty_bits {
                            dirty += w.count_ones() as usize;
                        }
                        pool.warm_dirty -= dirty;
                        pool.empty_segs -= 1;
                        pool.remove_seg(i);
                        if pool.avail_hint >= pool.segs.len {
                            pool.avail_hint = 0;
                        }
                        let _ = set_seg_bitmap(base, SEG_TAG_UNKNOWN);
                        unmap_addrs[n_unmap] = base;
                        n_unmap += 1;
                    }
                }
            }
        }
        for &addr in unmap_addrs.iter().take(n_unmap) {
            unsafe { raw_munmap(addr as *mut u8, SEG_SIZE) };
        }
    }

    if max_warm == 0 {
        drain_empty_large_segs(false);
    }
    total_freed
}

pub(super) fn drain_empty_large_segs(allow_zero: bool) -> bool {
    const FULL: usize = GRANULES_PER_SEG - LARGE_META_GRANULES;
    let min_keep_segs = usize::from(!allow_zero);
    let mut unmapped_any = false;
    loop {
        let mut unmap_addrs = [0usize; 16];
        let mut n_unmap = 0usize;
        {
            let mut pool = lock(&LARGE_POOL);
            if pool.empty_segs == 0 || pool.segs.len <= min_keep_segs {
                break;
            }
            let mut i = pool.segs.len;
            while i > 0 && pool.segs.len > min_keep_segs && n_unmap < unmap_addrs.len() {
                i -= 1;
                if *pool.free_counts.get(i) as usize == FULL {
                    let base = pool.segs.get(i).base;
                    let mut dirty = 0usize;
                    for &w in &pool.segs.get(i).dirty_bits {
                        dirty += w.count_ones() as usize;
                    }
                    pool.warm_dirty -= dirty;
                    pool.empty_segs -= 1;
                    pool.remove_seg(i);
                    if pool.avail_hint >= pool.segs.len {
                        pool.avail_hint = 0;
                    }
                    let _ = set_seg_bitmap(base, SEG_TAG_UNKNOWN);
                    unmap_addrs[n_unmap] = base;
                    n_unmap += 1;
                }
            }
        }
        if n_unmap == 0 {
            break;
        }
        unmapped_any = true;
        for &base in &unmap_addrs[..n_unmap] {
            unsafe { raw_munmap(base as *mut u8, SEG_SIZE) };
        }
    }
    unmapped_any
}

/// Unmap fully empty small segments (all 32 user slices free). Under OOM
/// (`allow_zero = true`) the last retained segment is released too.
pub(super) fn drain_empty_small_segs(allow_zero: bool) -> bool {
    let min_keep = usize::from(!allow_zero);
    let mut unmapped_any = false;
    loop {
        let mut unmap_addrs = [0usize; 16];
        let mut n_unmap = 0usize;
        {
            let mut pool = lock(&SMALL_POOL);
            if pool.segs.len <= min_keep {
                break;
            }
            let mut i = 0usize;
            while i < pool.segs.len && pool.segs.len > min_keep && n_unmap < unmap_addrs.len() {
                if pool.segs.get(i).free_mask == SMALL_USER_MASK {
                    let seg = pool.segs.get(i);
                    let base = seg.base;
                    let dirty = seg.dirty_mask.count_ones() as usize;
                    pool.warm_dirty -= dirty;
                    pool.segs.remove(i);
                    if pool.avail_hint >= pool.segs.len {
                        pool.avail_hint = 0;
                    }
                    let _ = set_seg_bitmap(base, SEG_TAG_UNKNOWN);
                    unmap_addrs[n_unmap] = base;
                    n_unmap += 1;
                } else {
                    i += 1;
                }
            }
        }
        if n_unmap == 0 {
            break;
        }
        unmapped_any = true;
        for &base in &unmap_addrs[..n_unmap] {
            unsafe { raw_munmap(base as *mut u8, SEG_SIZE) };
        }
    }
    unmapped_any
}
